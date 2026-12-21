//! `client serve` publishes its port on the tailnet by `tailscale serve`; darkmux adds no listener off loopback. Why: #3560.
//! Only darkmux's own entry (a record on disk AND shown exactly as published) is ever changed; off never publishes.

use crate::client_wire::ClientRemote;
use darkmux_fleet::overlay::{self, AtPort, PublishedRecord, ServeEntry};
use darkmux_types::config::ClientsRemote;
use std::path::PathBuf;
use std::time::Duration;

/// Production finds them here; tests hand in a fake tool.
#[derive(Debug, Clone)]
pub struct Rig {
    pub bin: String,
    pub records: PathBuf,
    pub timeout: Duration,
    pub publish_timeout: Duration,
    pub pid: u32,
}

impl Rig {
    pub fn production() -> Self {
        let root = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root;
        Rig {
            bin: overlay::tool_path(),
            records: root.join(overlay::PUBLISHED_DIR),
            timeout: overlay::CALL_TIMEOUT,
            publish_timeout: overlay::PUBLISH_TIMEOUT,
            pid: std::process::id(),
        }
    }

    fn record(&self, port: u16) -> PathBuf {
        overlay::record_path(&self.records, port)
    }
}

/// The entry to remove on shutdown is only one this process published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub wire: ClientRemote,
    pub serving: Option<ServeEntry>,
    pub owned: Option<ServeEntry>,
    pub log: Vec<String>,
}

const LOG: &str = "darkmux client serve:";

const NOT_ACCESS: &str = "a device pairs through it only with an approval on this Mac, and is then answered with its \
                          token, as the tailnet user and from the device it paired as";

pub fn start(remote: ClientsRemote, port: u16, rig: &Rig) -> Started {
    match remote {
        ClientsRemote::Off => start_off(port, rig),
        ClientsRemote::Tailscale => start_tailnet(port, rig),
    }
}

/// Off never publishes; a left record gets a name read, a status read, and one exact removal. Why: #3560.
fn start_off(port: u16, rig: &Rig) -> Started {
    let log = match overlay::read_record(&rig.record(port)) {
        Some(rec) => reap_while_off(&rec, rig),
        None => Vec::new(),
    };
    Started { wire: ClientRemote::off(), serving: None, owned: None, log }
}

/// Nothing is removed unless both reads answer.
fn reap_while_off(rec: &PublishedRecord, rig: &Rig) -> Vec<String> {
    let cannot = |what: &str, e: String| {
        vec![format!(
            "{LOG} clients.remote is off; could not read {what} ({e}), so the tailnet entry an earlier client serve left \
             ({}) stays, with its record, for the next start",
            rec.entry.url()
        )]
    };
    let current = match overlay::current_name(&rig.bin, rig.timeout) {
        Ok(name) => name,
        Err(e) => return cannot("this machine's tailnet name", e),
    };
    let status = match overlay::serve_status(&rig.bin, rig.timeout) {
        Ok(s) => s,
        Err(e) => return cannot("the tailnet's serve entries", format!("{e:#}")),
    };
    let mut log = Vec::new();
    if let Reaped::Blocked(reason) = reap(rec, &status, &current, rig, &mut log) {
        log.push(format!("{LOG} clients.remote is off, and {reason}"));
    }
    log
}

/// `reason` names the fix.
fn unavailable(reason: String, mut log: Vec<String>) -> Started {
    log.push(format!("{LOG} clients.remote is tailscale, but {reason}; serving this machine only"));
    Started { wire: ClientRemote::unavailable(reason), serving: None, owned: None, log }
}

fn start_tailnet(port: u16, rig: &Rig) -> Started {
    let net = overlay::local_network(&rig.bin, rig.timeout);
    if let Some(u) = net.unusable() {
        return unavailable(format!("{} ({})", u.reason, u.fix), Vec::new());
    }
    let entry = ServeEntry::for_port(net.dns_name.as_deref().unwrap_or_default(), port);
    let mut log = Vec::new();
    let status = match serve_status_after_reap(port, &entry.host, rig, &mut log) {
        Ok(s) => s,
        Err(reason) => return unavailable(reason, log),
    };
    match overlay::at_port(&status, &entry) {
        Ok(AtPort::Free) => publish_owned(entry, rig, log),
        Ok(AtPort::Exactly) => {
            log.push(format!(
                "{LOG} on the tailnet at {} through an identical entry darkmux did not publish; it is left in place on \
                 shutdown ({NOT_ACCESS})",
                entry.url()
            ));
            Started { wire: ClientRemote::available(entry.url()), serving: Some(entry), owned: None, log }
        }
        Ok(AtPort::Other) => unavailable(
            format!(
                "port {port} on {} is already served by another tailnet entry, which darkmux leaves alone (remove it, \
                 or run `darkmux client serve --port <another>`)",
                entry.host
            ),
            log,
        ),
        Err(e) => unavailable(format!("{e:#}"), log),
    }
}

/// `Err` when it cannot be read, or the left entry is under an earlier name (`host` is the current one).
fn serve_status_after_reap(port: u16, host: &str, rig: &Rig, log: &mut Vec<String>) -> Result<Vec<u8>, String> {
    let status = overlay::serve_status(&rig.bin, rig.timeout).map_err(|e| format!("{e:#}"))?;
    let Some(rec) = overlay::read_record(&rig.record(port)) else { return Ok(status) };
    match reap(&rec, &status, host, rig, log) {
        Reaped::Blocked(reason) => Err(reason),
        Reaped::Removed => overlay::serve_status(&rig.bin, rig.timeout).map_err(|e| format!("{e:#}")),
        Reaped::Untouched => Ok(status),
    }
}

enum Reaped {
    Removed,
    Untouched,
    /// It cannot be removed: the reason, naming the remedies.
    Blocked(String),
}

/// Removed when shown exactly; the record kept when unreadable, when the removal fails, or under another name.
fn reap(rec: &PublishedRecord, status: &[u8], current: &str, rig: &Rig, log: &mut Vec<String>) -> Reaped {
    let path = rig.record(rec.entry.port);
    let url = rec.entry.url();
    match overlay::at_port(status, &rec.entry) {
        Ok(AtPort::Exactly) if current != rec.entry.host => Reaped::Blocked(overlay::renamed_reason(&rec.entry, current)),
        Ok(AtPort::Exactly) => match overlay::remove(&rig.bin, &rec.entry, rig.timeout) {
            Ok(()) => {
                log.push(format!("{LOG} removed the tailnet entry a stopped client serve left ({url})"));
                let _ = std::fs::remove_file(&path);
                Reaped::Removed
            }
            Err(e) => {
                log.push(format!(
                    "{LOG} could not remove the tailnet entry a stopped client serve left ({url}): {e:#}; `{}` removes it",
                    rec.entry.remove_command()
                ));
                Reaped::Untouched
            }
        },
        Ok(AtPort::Other) => {
            log.push(format!("{LOG} the tailnet entry a stopped client serve published ({url}) has changed since; left in place"));
            let _ = std::fs::remove_file(&path);
            Reaped::Untouched
        }
        Ok(AtPort::Free) => {
            let _ = std::fs::remove_file(&path);
            Reaped::Untouched
        }
        Err(e) => {
            log.push(format!("{LOG} could not read the tailnet's serve entries ({e:#}); `{}` removes ({url})", rec.entry.remove_command()));
            Reaped::Untouched
        }
    }
}

/// The record goes first, so a kill between publish and record never leaves an entry with no record.
fn publish_owned(entry: ServeEntry, rig: &Rig, log: Vec<String>) -> Started {
    let path = rig.record(entry.port);
    let rec = PublishedRecord { entry: entry.clone(), pid: rig.pid };
    if let Err(e) = overlay::write_record(&path, &rec) {
        return unavailable(format!("darkmux could not keep its record of the entry ({e:#}), so it publishes none"), log);
    }
    if let Err(e) = overlay::publish(&rig.bin, &entry, rig.publish_timeout) {
        let mut log = log;
        log.extend(undo(&entry, rig));
        return unavailable(format!("{e:#}"), log);
    }
    let shown = overlay::serve_status(&rig.bin, rig.timeout).ok().and_then(|s| overlay::at_port(&s, &entry).ok());
    if shown != Some(AtPort::Exactly) {
        let mut log = log;
        log.extend(undo(&entry, rig));
        return unavailable(
            format!(
                "`{} serve` did not show the entry as darkmux publishes it after publishing (this Tailscale may read \
                 `{}` differently)",
                overlay::TOOL,
                entry.publish_args().join(" ")
            ),
            log,
        );
    }
    let mut log = log;
    log.push(format!("{LOG} on the tailnet at {} (tailscale serve; {NOT_ACCESS})", entry.url()));
    Started { wire: ClientRemote::available(entry.url()), serving: Some(entry.clone()), owned: Some(entry), log }
}

/// A publish cut off by its bound may still have landed, so an unreadable tailnet keeps the record.
fn undo(entry: &ServeEntry, rig: &Rig) -> Vec<String> {
    match overlay::serve_status(&rig.bin, rig.timeout).ok().map(|s| overlay::at_port(&s, entry)) {
        Some(Ok(AtPort::Exactly)) => stop(entry, rig),
        Some(Ok(AtPort::Other)) => {
            let _ = std::fs::remove_file(rig.record(entry.port));
            vec![format!(
                "{LOG} `{} serve` stored something other than darkmux's entry at {}; left in place, since darkmux cannot \
                 tell it from an entry of the operator's. `{}` removes it",
                overlay::TOOL,
                entry.url(),
                entry.remove_command()
            )]
        }
        Some(Ok(AtPort::Free)) => {
            let _ = std::fs::remove_file(rig.record(entry.port));
            Vec::new()
        }
        _ => Vec::new(),
    }
}

/// Its record is deleted unless the removal failed (then the next start retries).
pub fn stop(entry: &ServeEntry, rig: &Rig) -> Vec<String> {
    let path = rig.record(entry.port);
    let status = match overlay::serve_status(&rig.bin, rig.timeout) {
        Ok(s) => s,
        Err(e) => {
            return vec![format!(
                "{LOG} could not read the tailnet's serve entries ({e:#}); the next client serve removes its entry, or `{}` does",
                entry.remove_command()
            )]
        }
    };
    let line = match overlay::at_port(&status, entry) {
        Ok(AtPort::Exactly) => match overlay::remove(&rig.bin, entry, rig.timeout) {
            Ok(()) => format!("{LOG} removed its tailnet entry ({})", entry.url()),
            Err(e) => {
                return vec![format!(
                    "{LOG} could not remove its tailnet entry ({e:#}); the next client serve removes it, or `{}` does",
                    entry.remove_command()
                )]
            }
        },
        Ok(AtPort::Free) => format!("{LOG} its tailnet entry was already gone"),
        Ok(AtPort::Other) => format!("{LOG} its tailnet entry ({}) changed since it was published; left in place", entry.url()),
        Err(e) => return vec![format!("{LOG} could not read the tailnet's serve entries ({e:#}); `{}` removes its entry", entry.remove_command())],
    };
    let _ = std::fs::remove_file(&path);
    vec![line]
}

#[cfg(test)]
#[path = "client_remote_tests.rs"]
mod tests;
