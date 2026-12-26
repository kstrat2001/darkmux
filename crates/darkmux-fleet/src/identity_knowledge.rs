//! Which machine goes by which name, from its own resolution, live presence and flow history: #2924.
//! Pure: callers gather the live inputs.

/// Without presence, a peer that is merely off and a name nothing ever used look the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresenceState {
    #[default]
    NotConfigured,
    Unreadable,
    Read,
}

#[derive(Debug, Clone, Default)]
pub struct FleetIdentityKnowledge {
    /// The name each hardware uid goes by now: this machine's own, else live presence, else history's latest.
    pub current_name_by_uid: std::collections::BTreeMap<String, String>,
    /// A set, never the last writer: machines collect throwaway names and can once have shared one, so a name
    /// traces to a machine only when it maps to exactly one uid.
    pub uids_by_name: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    /// Set even when the hardware uid could not be read.
    pub local_name: Option<String>,
    pub presence: PresenceState,
    /// A history-only trace to it is weak: throwaway session names collect here.
    pub local_uid: Option<String>,
    /// Their current name came from this machine or a presence beat, not from history.
    pub live_uids: std::collections::BTreeSet<String>,
    /// From the `DARKMUX_MACHINE_ID` env tier: a per-shell override, not evidence of the machine's name.
    pub local_name_from_env: bool,
    /// `Some(n)` when older flow files exist beyond the last `n` read.
    pub history_truncated_to: Option<usize>,
}

impl FleetIdentityKnowledge {
    pub fn is_current_name(&self, name: &str) -> bool {
        self.local_name.as_deref() == Some(name) || self.current_name_by_uid.values().any(|n| n == name)
    }
}

pub struct LiveIdentity {
    /// As `(uid, display_name)`.
    pub beats: Vec<(String, String)>,
    pub local_uid: Option<String>,
    pub local_name: Option<String>,
    pub local_name_from_env: bool,
    pub presence: PresenceState,
}

/// Files, not days. Bounds doctor's cost as history grows; an older rename is a note, not a warning: #2924.
pub const ROSTER_HISTORY_FILES: usize = 120;

/// True when live knowledge cannot settle an entry; history can change the verdict only for those.
pub fn roster_needs_history(roster: &crate::FleetRoster, live: &FleetIdentityKnowledge) -> bool {
    roster.machines.values().any(|m| match &m.machine_uid {
        Some(uid) => !live.current_name_by_uid.contains_key(uid),
        None => !live.is_current_name(&m.id),
    })
}

/// Read by key: a full parse took about 4 s on a 305 MB store (#2916). A `{` before the match could mean a
/// nested object, so that shape gets the real parse.
pub fn record_identity(line: &str) -> Option<(String, Option<String>)> {
    fn flat_field<'a>(line: &'a str, key: &str) -> Option<Option<&'a str>> {
        let pat = format!("\"{key}\":\"");
        let Some(at) = line.find(&pat) else {
            return if line.contains(&format!("\"{key}\"")) { None } else { Some(None) };
        };
        if line.get(1..at).is_some_and(|pre| pre.contains('{')) {
            return None;
        }
        let rest = &line[at + pat.len()..];
        let end = rest.find('"')?;
        let v = &rest[..end];
        if v.contains('\\') {
            return None;
        }
        Some(Some(v))
    }
    let fast = flat_field(line, "machine_id").zip(flat_field(line, "machine_uid"));
    let (id, uid) = match fast {
        Some((id, uid)) => (id.map(str::to_string), uid.map(str::to_string)),
        None => {
            #[derive(serde::Deserialize)]
            struct Ids {
                machine_id: Option<String>,
                machine_uid: Option<String>,
            }
            let ids: Ids = serde_json::from_str(line).ok()?;
            (ids.machine_id, ids.machine_uid)
        }
    };
    let id = id.filter(|n| !n.is_empty())?;
    Some((id, uid.filter(|u| !u.is_empty())))
}

/// Files are read in date order, so the last name a uid wrote is its current one by history; live sources win.
pub fn gather_identity_knowledge(
    flows_dir: Option<&std::path::Path>,
    live: &LiveIdentity,
) -> FleetIdentityKnowledge {
    let mut known = FleetIdentityKnowledge::default();
    let mut files: Vec<std::path::PathBuf> = flows_dir
        .and_then(|d| std::fs::read_dir(d).ok())
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let skip = files.len().saturating_sub(ROSTER_HISTORY_FILES);
    if skip > 0 {
        known.history_truncated_to = Some(ROSTER_HISTORY_FILES);
    }
    for path in files.into_iter().skip(skip) {
        let _ = darkmux_flow::reader::for_each_utf8_line(&path, |line| {
            // A record without a uid names no machine, and is never matched by name.
            if let Some((name, Some(uid))) = record_identity(line) {
                known.uids_by_name.entry(name.clone()).or_default().insert(uid.clone());
                known.current_name_by_uid.insert(uid, name);
            }
            std::ops::ControlFlow::Continue(())
        });
    }
    // An env override is a per-shell name, not this machine's name for the fleet: #2924.
    let local_overlay = if live.local_name_from_env {
        None
    } else {
        live.local_uid.as_deref().zip(live.local_name.as_deref())
    };
    let overlays = live
        .beats
        .iter()
        .map(|(u, n)| (u.as_str(), n.as_str()))
        .chain(local_overlay);
    for (uid, name) in overlays {
        known.uids_by_name.entry(name.to_string()).or_default().insert(uid.to_string());
        known.current_name_by_uid.insert(uid.to_string(), name.to_string());
        known.live_uids.insert(uid.to_string());
    }
    known.local_name = live.local_name.clone();
    known.local_name_from_env = live.local_name_from_env;
    known.local_uid = live.local_uid.clone();
    known.presence = live.presence;
    known
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3988.
    #[test]
    fn a_machine_recorded_after_an_undecodable_line_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let body = b"{\"machine_id\":\"a\",\"machine_uid\":\"u1\"}\n\xff\xfe\n{\"machine_id\":\"b\",\"machine_uid\":\"u2\"}\n";
        std::fs::write(dir.path().join("2026-12-26.jsonl"), body).unwrap();
        let live = LiveIdentity { beats: vec![], local_uid: None, local_name: None, local_name_from_env: true, presence: PresenceState::default() };
        let known = gather_identity_knowledge(Some(dir.path()), &live);
        assert_eq!(known.uids_by_name.keys().collect::<Vec<_>>(), ["a", "b"]);
    }
}
