//! Presence edges: durable open and close records for playback, from ephemeral heartbeats (#647).
//! The live entity emits its open edge; a peer's reconciler records the close, once fleet-wide (`SET NX`).

use crate::presence::{read_live, PresenceBeat};
use crate::session_presence::{read_live_sessions, SessionBeat};
use crate::{
    bound_redis_response, open_redis_connection_bounded, FlowRecord, REDIS_CONNECT_TIMEOUT,
};
use std::collections::{HashMap, HashSet};

const EDGE_CLAIM_PREFIX: &str = "darkmux:edge-claim:";

/// Why 60 s, and the known flap-within-window gap (a second offline edge is suppressed): #647.
const EDGE_CLAIM_TTL_SECS: u64 = 60;

/// Between the 5 s beat and the 15 s TTL, so a disappearance is seen within one TTL window.
pub const RECONCILE_INTERVAL_SECS: u64 = 7;

/// A Redis error returns `false`: better a missed edge than a duplicate or a crash.
pub fn claim_edge(client: &redis::Client, kind: &str, id: &str) -> bool {
    let key = format!("{EDGE_CLAIM_PREFIX}{kind}:{id}");
    let mut conn = match open_redis_connection_bounded(client, REDIS_CONNECT_TIMEOUT) {
        Ok(c) => c,
        Err(_) => return false,
    };
    // Why bounded: the dispatch teardown pre-claims here (#2227).
    bound_redis_response(&conn);
    // `+OK` when set, `nil` when the key existed.
    let res: redis::RedisResult<Option<String>> = redis::cmd("SET")
        .arg(&key)
        .arg("1")
        .arg("NX")
        .arg("EX")
        .arg(EDGE_CLAIM_TTL_SECS)
        .query(&mut conn);
    matches!(res, Ok(Some(_)))
}

/// Why release a won claim whose record write failed: #902.
pub fn release_edge_claim(client: &redis::Client, kind: &str, id: &str) {
    let key = format!("{EDGE_CLAIM_PREFIX}{kind}:{id}");
    if let Ok(mut conn) = open_redis_connection_bounded(client, REDIS_CONNECT_TIMEOUT) {
        // Why bounded: #2227.
        bound_redis_response(&conn);
        let _: redis::RedisResult<()> = redis::cmd("DEL").arg(&key).query(&mut conn);
    }
}

fn disappeared_machines<'a>(
    last: &'a HashMap<String, PresenceBeat>,
    now_uids: &HashSet<String>,
) -> Vec<&'a PresenceBeat> {
    last.iter()
        .filter(|(uid, _)| !now_uids.contains(*uid))
        .map(|(_, beat)| beat)
        .collect()
}

/// Why: #1362 (a transient beat gap would otherwise read offline forever).
fn reappeared_machines<'a>(
    last_uids: &HashSet<String>,
    now: &'a HashMap<String, PresenceBeat>,
) -> Vec<&'a PresenceBeat> {
    now.iter()
        .filter(|(uid, _)| !last_uids.contains(*uid))
        .map(|(_, beat)| beat)
        .collect()
}

/// The subject machine is stamped explicitly, so the write-time auto-stamp never names the observer.
fn build_machine_edge_record(action: crate::FlowAction, machine_uid: &str, display_name: &str) -> FlowRecord {
    FlowRecord {
        ts: crate::ts_utc_now(),
        level: crate::Level::Info,
        category: crate::Category::Machinery,
        tier: crate::Tier::Darkmux,
        stage: crate::Stage::Dispatch,
        action,
        handle: display_name.to_string(),
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(crate::FlowSource::PresenceReconciler),
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: Some(display_name.to_string()),
        machine_uid: Some(machine_uid.to_string()),
        prev_hash: None,
        hash: None,
        payload: None,
    }
}

fn disappeared_sessions<'a>(
    last: &'a HashMap<String, SessionBeat>,
    now_sids: &HashSet<String>,
) -> Vec<&'a SessionBeat> {
    last.iter()
        .filter(|(sid, _)| !now_sids.contains(*sid))
        .map(|(_, beat)| beat)
        .collect()
}

/// Only a steady-state tick emits: never the first, nor a recovery tick (#902).
fn should_emit_edges(first_tick: bool, recovered_this_tick: bool) -> bool {
    !first_tick && !recovered_this_tick
}

/// The close for an abandoned session only; a teardown that ran pre-claims it (#647, #2344).
fn build_session_end_record(beat: &SessionBeat) -> FlowRecord {
    let handle = beat.role.clone().unwrap_or_else(|| beat.session_id.clone());
    let base = match darkmux_types::session_id::SessionId::parse(&beat.session_id) {
        Ok(session) => FlowRecord::for_session(
            &session,
            crate::Level::Info,
            crate::Category::Machinery,
            crate::Stage::Dispatch,
            crate::FlowAction::SessionEnd,
            handle,
        ),
        Err(_) => FlowRecord {
            ts: crate::ts_utc_now(),
            level: crate::Level::Info,
            category: crate::Category::Machinery,
            tier: crate::Tier::Darkmux,
            stage: crate::Stage::Dispatch,
            action: crate::FlowAction::SessionEnd,
            handle,
            phase_id: None,
            session_id: Some(beat.session_id.clone()),
            execution_id: None,
            source: None,
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: None,
            machine_uid: None,
            prev_hash: None,
            hash: None,
            payload: None,
        },
    };
    FlowRecord {
        source: Some(crate::FlowSource::PresenceReconciler),
        model: beat.model.clone(),
        machine_id: Some(beat.display_name.clone()),
        machine_uid: beat.machine_uid.clone(),
        ..base
    }
}

/// Gated on a hardware uid: #640.
pub fn emit_machine_online_edge() {
    let Some(uid) = darkmux_hardware::machine_uid() else {
        return;
    };
    let display_name = crate::resolve_machine_id().unwrap_or_else(|| "unknown".to_string());
    let _ = crate::record(build_machine_edge_record(crate::FlowAction::MachineOnline, uid, &display_name));
}

/// The first tick only baselines; later, each vanished id is a close edge, claimed once (#647).
pub fn spawn_reconciler_thread() -> Option<std::thread::JoinHandle<()>> {
    // Why: #661.
    let url = crate::redis_url()?;

    let spawned = std::thread::Builder::new()
        .name("darkmux-presence-reconciler".to_string())
        .spawn(move || {
            let client = match redis::Client::open(url.expose_for_probe()) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!(
                        "{}",
                        darkmux_types::style::warn(&format!(
                            "presence-reconciler: could not open Redis client ({e}); disabled"
                        ))
                    );
                    return;
                }
            };
            eprintln!(
                "presence-reconciler: started — recording machine + session \
                 lifecycle edges (every {RECONCILE_INTERVAL_SECS}s)"
            );
            let mut last_machines: HashMap<String, PresenceBeat> = HashMap::new();
            let mut last_sessions: HashMap<String, SessionBeat> = HashMap::new();
            let mut first_tick = true;
            // Logs once per fail and recover transition: a stalled edge recorder must be visible, never spam.
            let mut healthy = true;
            loop {
                match read_live(&client) {
                    Ok(beats) => {
                        // Why a recovery tick rebaselines and emits nothing: #902.
                        let recovered_this_tick = !healthy;
                        if recovered_this_tick {
                            eprintln!("{}", darkmux_types::style::success("presence-reconciler: read_live recovered — rebaselining, edges resume next tick"));
                            healthy = true;
                        }
                        let now_machines: HashMap<String, PresenceBeat> = beats
                            .into_iter()
                            .map(|b| (b.machine_uid.clone(), b))
                            .collect();
                        let session_read = read_live_sessions(&client);
                        if should_emit_edges(first_tick, recovered_this_tick) {
                            // Machine offline edges.
                            let now_uids: HashSet<String> =
                                now_machines.keys().cloned().collect();
                            for gone in disappeared_machines(&last_machines, &now_uids) {
                                if claim_edge(&client, "machine-offline", &gone.machine_uid) {
                                    // Why release on a failed write: #902.
                                    if crate::record(build_machine_edge_record(
                                        crate::FlowAction::MachineOffline,
                                        &gone.machine_uid,
                                        &gone.display_name,
                                    ))
                                    .is_err()
                                    {
                                        release_edge_claim(
                                            &client,
                                            "machine-offline",
                                            &gone.machine_uid,
                                        );
                                    }
                                }
                            }
                            // Why: #1362. A distinct claim namespace, so it never collides with an offline claim.
                            let last_uids: HashSet<String> =
                                last_machines.keys().cloned().collect();
                            for back in reappeared_machines(&last_uids, &now_machines) {
                                if claim_edge(&client, "machine-online", &back.machine_uid)
                                    && crate::record(build_machine_edge_record(
                                        crate::FlowAction::MachineOnline,
                                        &back.machine_uid,
                                        &back.display_name,
                                    ))
                                    .is_err()
                                {
                                    release_edge_claim(&client, "machine-online", &back.machine_uid);
                                }
                            }
                            // Session end edges (only when the session read
                            // succeeded — a blip must not read as a disappearance).
                            if let Ok(ref sbeats) = session_read {
                                let now_sids: HashSet<String> =
                                    sbeats.iter().map(|b| b.session_id.clone()).collect();
                                for gone in disappeared_sessions(&last_sessions, &now_sids) {
                                    // Why skip a session with no hardware uid: #640.
                                    if gone.machine_uid.is_none() {
                                        continue;
                                    }
                                    // A session whose teardown ran pre-claimed this, so only an abandoned one wins (#2344).
                                    if claim_edge(&client, "session-end", &gone.session_id) {
                                        // Why release on a failed write: #902.
                                        if crate::record(build_session_end_record(gone)).is_err()
                                        {
                                            release_edge_claim(
                                                &client,
                                                "session-end",
                                                &gone.session_id,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        last_machines = now_machines;
                        // Keep the last session baseline on a session-read error
                        // (no false disappearances); refresh it on success.
                        if let Ok(sbeats) = session_read {
                            last_sessions = sbeats
                                .into_iter()
                                .map(|b| (b.session_id.clone(), b))
                                .collect();
                        }
                        first_tick = false;
                    }
                    Err(e) => {
                        // Keeps the last baseline and retries, but surfaces the transition.
                        if healthy {
                            eprintln!(
                                "{}",
                                darkmux_types::style::warn(&format!(
                                    "presence-reconciler: read_live failing (close-edges \
                                     paused, retrying every {RECONCILE_INTERVAL_SECS}s): {e}"
                                ))
                            );
                            healthy = false;
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(RECONCILE_INTERVAL_SECS));
            }
        });

    match spawned {
        Ok(handle) => Some(handle),
        Err(e) => {
            eprintln!("{}", darkmux_types::style::warn(&format!("presence-reconciler: could not spawn thread ({e}); disabled")));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #2227.
    #[test]
    fn edge_claim_against_silent_peer_returns_within_bounded_time() {
        let port = crate::spawn_silent_redis_peer(4);
        // Neither subject returns an inspectable error, so pin the phase first
        // — a wall-clock bound alone passes on a CONNECT failure too.
        crate::assert_silent_peer_reaches_command_phase(port);
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str()).unwrap();

        let start = std::time::Instant::now();
        let won = claim_edge(&client, "selftest-2227", "id-1");
        let claim_elapsed = start.elapsed();
        assert!(
            !won,
            "a claim whose SET never gets an answer must not report a WIN — \
             emitting an edge on an unconfirmed claim is the duplicate the \
             claim exists to prevent"
        );
        assert!(
            claim_elapsed < std::time::Duration::from_secs(3),
            "claim_edge took {claim_elapsed:?}; expected bounded by \
             REDIS_RESPONSE_TIMEOUT (1s) + connect. Unbounded before #2227."
        );

        let start = std::time::Instant::now();
        release_edge_claim(&client, "selftest-2227", "id-1");
        let release_elapsed = start.elapsed();
        assert!(
            release_elapsed < std::time::Duration::from_secs(3),
            "release_edge_claim took {release_elapsed:?}; expected bounded by \
             REDIS_RESPONSE_TIMEOUT (1s) + connect. Unbounded before #2227."
        );
    }

    fn beat(uid: &str, name: &str) -> PresenceBeat {
        PresenceBeat {
            machine_uid: uid.to_string(),
            display_name: name.to_string(),
            schema_version: "1.11.0".to_string(),
            beat_ts_ms: 1,
            specs: None,
            darkmux_version: None,
            fleet_mode: None,
        }
    }

    #[test]
    fn should_emit_edges_truth_table() {
        // Why: #902.
        assert!(should_emit_edges(false, false), "steady state → emit");
        assert!(!should_emit_edges(true, false), "first tick → no emit");
        assert!(!should_emit_edges(false, true), "recovery tick → no emit");
        assert!(!should_emit_edges(true, true), "first+recovery → no emit");
    }

    #[test]
    fn disappeared_is_last_minus_now() {
        let mut last = HashMap::new();
        last.insert("A".to_string(), beat("A", "studio"));
        last.insert("B".to_string(), beat("B", "laptop"));
        last.insert("C".to_string(), beat("C", "mini"));
        // Only A is still present.
        let now: HashSet<String> = ["A".to_string()].into_iter().collect();
        let mut gone: Vec<String> = disappeared_machines(&last, &now)
            .iter()
            .map(|b| b.machine_uid.clone())
            .collect();
        gone.sort();
        assert_eq!(gone, vec!["B".to_string(), "C".to_string()]);
    }

    #[test]
    fn no_disappearance_when_all_present() {
        let mut last = HashMap::new();
        last.insert("A".to_string(), beat("A", "studio"));
        let now: HashSet<String> = ["A".to_string()].into_iter().collect();
        assert!(disappeared_machines(&last, &now).is_empty());
    }

    #[test]
    fn appearance_is_not_a_disappearance() {
        // last is empty, now has a new machine → nothing disappeared (the
        // online edge is self-emitted by that machine, not reconciler-emitted).
        let last = HashMap::new();
        let now: HashSet<String> = ["NEW".to_string()].into_iter().collect();
        assert!(disappeared_machines(&last, &now).is_empty());
    }

    #[test]
    fn reappeared_is_now_minus_last() {
        // Why: #1362.
        let last_uids: HashSet<String> = ["B".to_string()].into_iter().collect();
        let mut now = HashMap::new();
        now.insert("A".to_string(), beat("A", "studio"));
        now.insert("B".to_string(), beat("B", "laptop"));
        let mut back: Vec<String> = reappeared_machines(&last_uids, &now)
            .iter()
            .map(|b| b.machine_uid.clone())
            .collect();
        back.sort();
        assert_eq!(back, vec!["A".to_string()]);
    }

    #[test]
    fn reappeared_is_empty_when_nothing_new() {
        let last_uids: HashSet<String> = ["A".to_string()].into_iter().collect();
        let mut now = HashMap::new();
        now.insert("A".to_string(), beat("A", "studio"));
        assert!(reappeared_machines(&last_uids, &now).is_empty());
    }

    fn sbeat(sid: &str, role: &str) -> SessionBeat {
        SessionBeat {
            session_id: sid.to_string(),
            machine_uid: Some("UID-1".to_string()),
            display_name: "laptop".to_string(),
            role: Some(role.to_string()),
            model: Some("qwen3.6-35b".to_string()),
            mission_id: None,
            beat_ts_ms: 1,
        }
    }

    #[test]
    fn disappeared_sessions_is_last_minus_now() {
        let mut last = HashMap::new();
        last.insert("S1".to_string(), sbeat("S1", "coder"));
        last.insert("S2".to_string(), sbeat("S2", "reviewer"));
        let now: HashSet<String> = ["S1".to_string()].into_iter().collect();
        let gone: Vec<String> = disappeared_sessions(&last, &now)
            .iter()
            .map(|b| b.session_id.clone())
            .collect();
        assert_eq!(gone, vec!["S2".to_string()]);
    }

    #[test]
    fn session_end_edge_carries_subject_session_and_machine() {
        // Attributed to the session's own machine, with its id and role.
        let rec = build_session_end_record(&sbeat("crew-dispatch-coder-1-internal", "coder"));
        assert_eq!(rec.action, crate::FlowAction::SessionEnd);
        assert_eq!(rec.session_id.as_deref(), Some("crew-dispatch-coder-1-internal"));
        assert_eq!(rec.machine_uid.as_deref(), Some("UID-1"));
        assert_eq!(rec.machine_id.as_deref(), Some("laptop"));
        assert_eq!(rec.handle, "coder");
        assert_eq!(rec.source, Some(crate::FlowSource::PresenceReconciler));
    }

    #[test]
    fn session_end_edge_names_the_mission_its_session_names() {
        let run = darkmux_types::session_id::RunId::mission("review-1").unwrap();
        let session = darkmux_types::session_id::SessionId::task(run, "probe");
        let rec = build_session_end_record(&sbeat(&session.wire(), "coder"));
        assert_eq!(rec.session_id, Some(session.wire()));
        assert_eq!(rec.mission_id.as_deref(), Some("review-1"));
        assert_eq!(rec.machine_uid.as_deref(), Some("UID-1"));
        assert_eq!(rec.machine_id.as_deref(), Some("laptop"));
        assert_eq!(rec.handle, "coder");
        assert_eq!(rec.source, Some(crate::FlowSource::PresenceReconciler));

        let legacy = build_session_end_record(&sbeat("crew-dispatch-coder-1-internal", "coder"));
        assert_eq!(legacy.session_id.as_deref(), Some("crew-dispatch-coder-1-internal"));
        assert_eq!(legacy.mission_id, None);
    }

    #[test]
    fn offline_edge_subject_is_the_disappeared_machine() {
        // The disappeared peer's uid, never the observer's.
        let rec = build_machine_edge_record(crate::FlowAction::MachineOffline, "PEER-UID", "studio");
        assert_eq!(rec.machine_uid.as_deref(), Some("PEER-UID"));
        assert_eq!(rec.machine_id.as_deref(), Some("studio"));
        assert_eq!(rec.action, crate::FlowAction::MachineOffline);
        assert_eq!(rec.source, Some(crate::FlowSource::PresenceReconciler));
        assert!(matches!(rec.category, crate::Category::Machinery));
    }

    /// Needs a live Redis: `cargo test -p darkmux-flow claim_edge_is -- --ignored`
    /// with `DARKMUX_REDIS_URL` set.
    #[test]
    #[ignore]
    fn claim_edge_is_exclusive_against_live_redis() {
        let Some(url) = std::env::var("DARKMUX_REDIS_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
        else {
            eprintln!("DARKMUX_REDIS_URL unset — skipping live claim test");
            return;
        };
        let client = redis::Client::open(url.as_str()).expect("open redis client");
        let id = format!("reconciler-selftest-{}", std::process::id());
        let first = claim_edge(&client, "selftest", &id);
        let second = claim_edge(&client, "selftest", &id);
        // Clean up before asserting so a failure can't leak the claim key.
        let mut conn =
            open_redis_connection_bounded(&client, REDIS_CONNECT_TIMEOUT).unwrap();
        let _: redis::Value = redis::cmd("DEL")
            .arg(format!("{EDGE_CLAIM_PREFIX}selftest:{id}"))
            .query(&mut conn)
            .unwrap();
        assert!(first, "first claim should win");
        assert!(!second, "second claim should lose (key already set)");
    }
}
