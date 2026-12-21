//! Session liveness: a short-TTL Redis key per running dispatch, so running is a positive signal (#638).
//! Written by the dispatch process, read by the daemon's `/fleet/dispatches/live`; not flow records.

use crate::{bound_redis_response, open_redis_connection_bounded, REDIS_CONNECT_TIMEOUT};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use darkmux_types::session_id::SessionId;
use std::sync::Arc;

/// Distinct from machine presence's prefix, so neither `SCAN` matches the other's keys.
const SESSION_KEY_PREFIX: &str = "darkmux:session-presence:";

pub const DEFAULT_BEAT_INTERVAL_SECS: u64 = 5;

pub const DEFAULT_TTL_SECS: u64 = 15;

/// What a running dispatch publishes each heartbeat. The load-bearing field
/// is `session_id` (the live-set membership the viewer gates "running" on);
/// the rest is best-effort enrichment for grouping/labelling the live
/// indicator, omitted from the wire when empty.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct SessionBeat {
    /// The dispatch's session id — the key suffix and the join key against
    /// this session's flow records. Globally unique per dispatch.
    pub session_id: String,
    /// Stable hardware identity of the machine running the dispatch
    /// (`darkmux_hardware::machine_uid`), best-effort. Lets a reader group
    /// the live session under the right machine card. `None` off-Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub machine_uid: Option<String>,
    /// Mutable machine label (`resolve_machine_id`). Display-only.
    pub display_name: String,
    /// The dispatched role id (e.g. `coder`), best-effort enrichment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub role: Option<String>,
    /// The model the dispatch is running, best-effort enrichment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub model: Option<String>,
    /// The mission this execution belongs to, when it runs under one. A
    /// mission's own run-grain session never beats, so its run page counts
    /// as live while any beat names its mission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub mission_id: Option<String>,
    /// Unix-ms at beat-write time. Diagnostic / "last beat" only — liveness
    /// is governed by Redis key existence (TTL), not by clock comparison.
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub beat_ts_ms: u64,
}

pub fn session_key(session_id: &str) -> String {
    format!("{SESSION_KEY_PREFIX}{session_id}")
}

/// Errors propagate for the emitter to swallow; a Redis blip never crashes the dispatch.
pub fn write_session_beat(client: &redis::Client, beat: &SessionBeat, ttl_secs: u64) -> Result<()> {
    write_session_beat_within(client, beat, ttl_secs, crate::REDIS_RESPONSE_TIMEOUT)
}

/// Why the first beat waits only as long as a connect: #3125.
fn write_session_beat_within(
    client: &redis::Client,
    beat: &SessionBeat,
    ttl_secs: u64,
    response_bound: std::time::Duration,
) -> Result<()> {
    let payload = serde_json::to_string(beat).context("serializing session beat")?;
    let mut conn = open_redis_connection_bounded(client, REDIS_CONNECT_TIMEOUT)
        .context("getting Redis connection for session-beat write")?;
    // Why bounded: the teardown's join waits on this write (#2227).
    let _ = conn.set_read_timeout(Some(response_bound));
    let _ = conn.set_write_timeout(Some(response_bound));
    let _: redis::Value = redis::cmd("SET")
        .arg(session_key(&beat.session_id))
        .arg(payload)
        .arg("EX")
        .arg(ttl_secs)
        .query(&mut conn)
        .context("SET session beat")?;
    Ok(())
}

/// Malformed payloads are skipped; a cursor `SCAN`, never `KEYS`.
pub fn read_live_sessions(client: &redis::Client) -> Result<Vec<SessionBeat>> {
    let mut conn = open_redis_connection_bounded(client, REDIS_CONNECT_TIMEOUT)
        .context("getting Redis connection for session-presence read")?;
    // Why each `SCAN`/`MGET` is bounded: #2227.
    bound_redis_response(&conn);
    read_live_sessions_on(&mut conn)
}

/// [`read_live_sessions`] on a connection the caller holds (#3432).
pub fn read_live_sessions_on(conn: &mut redis::Connection) -> Result<Vec<SessionBeat>> {
    let values = crate::presence::scan_and_mget(conn, &format!("{SESSION_KEY_PREFIX}*"), "session-presence")?;
    Ok(values.iter().flatten().filter_map(|json| serde_json::from_str::<SessionBeat>(json).ok()).collect())
}

/// DELetes its key on `stop` or on `Drop` (#2344); the TTL covers only the host process dying.
pub struct SessionEmitter {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    client: redis::Client,
    session_id: String,
    /// So a `stop` (always followed by `Drop`) never pays for the teardown twice.
    beat_removed: bool,
    /// (#3125) The first beat was written, synchronously, before this
    /// emitter was handed back: see [`SessionEmitter::beats`].
    first_beat_written: bool,
}

impl SessionEmitter {
    /// Why: #3125. `false` when the first write failed, so a beat that never existed never reads as stopped.
    pub fn beats(&self) -> bool {
        self.first_beat_written
    }

    /// A Redis blip on the final DEL leaves the key to its TTL.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.remove_presence_key();
    }

    /// Shared by `stop` and `Drop` (#2344); each read is bounded (#2227). A byte-dribbling peer can still hold it,
    /// ahead of the bookend guard's terminal: a known, deferred gap (#2344 review, CONSIDER 5).
    fn remove_presence_key(&mut self) {
        if self.beat_removed {
            return;
        }
        self.beat_removed = true;
        // Why pre-claim before the DEL: the terminal record is the close edge (#647, #2344).
        let _ = crate::presence_reconciler::claim_edge(
            &self.client,
            "session-end",
            &self.session_id,
        );
        if let Ok(mut conn) = open_redis_connection_bounded(&self.client, REDIS_CONNECT_TIMEOUT) {
            // Why bounded: #2227.
            bound_redis_response(&conn);
            let _: std::result::Result<redis::Value, _> = redis::cmd("DEL")
                .arg(session_key(&self.session_id))
                .query(&mut conn);
        }
    }
}

impl Drop for SessionEmitter {
    fn drop(&mut self) {
        // Why `Drop` removes the key too: #2344.
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.remove_presence_key();
    }
}

pub fn beats(emitter: Option<&SessionEmitter>) -> bool {
    emitter.is_some_and(SessionEmitter::beats)
}

/// Self-disables with no Redis URL; the viewer then shows terminal status only.
pub fn spawn_session_emitter(
    session: &SessionId,
    role: Option<String>,
    model: Option<String>,
) -> Option<SessionEmitter> {
    // Why: #661.
    let url = crate::redis_url()?;
    let client = redis::Client::open(url.expose_for_probe()).ok()?;
    spawn_with_client(client, session, role, model)
}

/// Why split out: #2227 (a test reaches the teardown through a fake peer, with no process-wide env).
fn spawn_with_client(
    client: redis::Client,
    session: &SessionId,
    role: Option<String>,
    model: Option<String>,
) -> Option<SessionEmitter> {
    let session_id = session.wire();
    let mission_id = session.mission_id().map(str::to_string);
    let machine_uid = darkmux_hardware::machine_uid().map(str::to_string);
    let display_name = crate::resolve_machine_id().unwrap_or_else(|| "unknown".to_string());

    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread_client = client.clone();
    let beat_session_id = session_id.clone();
    // Why written before the start record, bounded by the connect timeout: #3125.
    let first_beat = SessionBeat {
        session_id: session_id.clone(),
        machine_uid: machine_uid.clone(),
        display_name: display_name.clone(),
        role: role.clone(),
        model: model.clone(),
        mission_id: mission_id.clone(),
        beat_ts_ms: crate::presence::now_ms(),
    };
    let first_beat_written = write_session_beat_within(&client, &first_beat, DEFAULT_TTL_SECS, REDIS_CONNECT_TIMEOUT).is_ok();

    let handle = std::thread::Builder::new()
        .name("darkmux-session-presence".to_string())
        .spawn(move || {
            // The first beat was written before this thread started (#3125).
            loop {
                for _ in 0..(DEFAULT_BEAT_INTERVAL_SECS * 4) {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let beat = SessionBeat {
                    session_id: beat_session_id.clone(),
                    machine_uid: machine_uid.clone(),
                    display_name: display_name.clone(),
                    role: role.clone(),
                    model: model.clone(),
                    mission_id: mission_id.clone(),
                    beat_ts_ms: crate::presence::now_ms(),
                };
                // Best-effort: the next beat re-establishes a lapsed key.
                let _ = write_session_beat(&thread_client, &beat, DEFAULT_TTL_SECS);
            }
        })
        .ok()?;

    Some(SessionEmitter {
        stop,
        handle: Some(handle),
        client,
        session_id,
        beat_removed: false,
        first_beat_written,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session(nonce: &str) -> SessionId {
        SessionId::adhoc(darkmux_types::session_id::RunId::standalone("presence-test").unwrap(), "coder", nonce)
    }

    /// A RESP fake Redis that stores `SET`/`GET`/`DEL` (`NX` honored), with no expiry clock: #2344.
    /// Why not a redis-server: CI's build job has none.
    mod fake_redis {
        use std::collections::HashMap;
        use std::io::{BufRead, BufReader, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};

        pub struct FakeRedis {
            port: u16,
            store: Arc<Mutex<HashMap<String, String>>>,
            /// Why call counts, not state: #2344 (review, MUST FIX 3).
            calls: Arc<Mutex<Vec<(String, String)>>>,
        }

        impl FakeRedis {
            pub fn spawn() -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
                let port = listener.local_addr().unwrap().port();
                let store: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
                let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
                let accept_store = Arc::clone(&store);
                let accept_calls = Arc::clone(&calls);
                std::thread::spawn(move || {
                    for stream in listener.incoming() {
                        let Ok(stream) = stream else { continue };
                        let conn_store = Arc::clone(&accept_store);
                        let conn_calls = Arc::clone(&accept_calls);
                        std::thread::spawn(move || handle_conn(stream, conn_store, conn_calls));
                    }
                });
                Self { port, store, calls }
            }

            pub fn url(&self) -> String {
                format!("redis://127.0.0.1:{}", self.port)
            }

            pub fn contains(&self, key: &str) -> bool {
                self.store.lock().unwrap().contains_key(key)
            }

            pub fn call_count(&self, cmd: &str, key: &str) -> usize {
                self.calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(c, k)| c.eq_ignore_ascii_case(cmd) && k == key)
                    .count()
            }
        }

        fn handle_conn(
            stream: TcpStream,
            store: Arc<Mutex<HashMap<String, String>>>,
            calls: Arc<Mutex<Vec<(String, String)>>>,
        ) {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut writer = stream;
            loop {
                let Some(args) = read_command(&mut reader) else { return };
                if args.is_empty() {
                    continue;
                }
                let cmd = args[0].to_ascii_uppercase();
                // Why every SET and DEL is logged by key: #2344 (review, MUST FIX 3).
                if cmd == "SET" || cmd == "DEL" {
                    if let Some(key) = args.get(1) {
                        calls.lock().unwrap().push((cmd.clone(), key.clone()));
                    }
                }
                let reply = match cmd.as_str() {
                    "CLIENT" | "HELLO" => "+OK\r\n".to_string(),
                    "PING" => "+PONG\r\n".to_string(),
                    "SET" => {
                        let key = args.get(1).cloned().unwrap_or_default();
                        let value = args.get(2).cloned().unwrap_or_default();
                        let nx = args[3..].iter().any(|a| a.eq_ignore_ascii_case("NX"));
                        let mut store = store.lock().unwrap();
                        if nx && store.contains_key(&key) {
                            "$-1\r\n".to_string()
                        } else {
                            store.insert(key, value);
                            "+OK\r\n".to_string()
                        }
                    }
                    "GET" => {
                        let key = args.get(1).cloned().unwrap_or_default();
                        match store.lock().unwrap().get(&key) {
                            Some(v) => format!("${}\r\n{}\r\n", v.len(), v),
                            None => "$-1\r\n".to_string(),
                        }
                    }
                    "DEL" => {
                        let mut removed = 0i64;
                        let mut store = store.lock().unwrap();
                        for key in &args[1..] {
                            if store.remove(key).is_some() {
                                removed += 1;
                            }
                        }
                        format!(":{removed}\r\n")
                    }
                    _ => "-ERR unsupported by the (#2344) fake_redis test peer\r\n".to_string(),
                };
                if writer.write_all(reply.as_bytes()).is_err() {
                    return;
                }
            }
        }

        fn read_command(reader: &mut impl BufRead) -> Option<Vec<String>> {
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.trim_end();
            let n: usize = line.strip_prefix('*')?.parse().ok()?;
            let mut args = Vec::with_capacity(n);
            for _ in 0..n {
                let mut len_line = String::new();
                reader.read_line(&mut len_line).ok()?;
                let len: usize = len_line.trim_end().strip_prefix('$')?.parse().ok()?;
                let mut buf = vec![0u8; len + 2]; // payload + trailing \r\n
                reader.read_exact(&mut buf).ok()?;
                args.push(String::from_utf8_lossy(&buf[..len]).into_owned());
            }
            Some(args)
        }
    }

    /// Panics naming `what`, so a negative assertion never passes vacuously.
    fn wait_until(mut cond: impl FnMut() -> bool, what: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !cond() {
            if std::time::Instant::now() > deadline {
                panic!("timed out waiting for {what}");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Mirrors `presence_reconciler`'s claim key, which is private to it (#2344 review, MUST FIX 2).
    fn edge_claim_key(sid: &str) -> String {
        format!("darkmux:edge-claim:session-end:{sid}")
    }

    /// Why: #3125.
    #[test]
    fn an_emitter_promises_a_beat_only_once_its_first_beat_landed() {
        let fake = fake_redis::FakeRedis::spawn();
        let sid = test_session("sid-3125-promise");
        let emitter = spawn_with_client(redis::Client::open(fake.url().as_str()).unwrap(), &sid, None, None).expect("spawn emitter");
        assert!(fake.contains(&session_key(&sid.wire())), "the first beat is written before the emitter is handed back");
        assert!(beats(Some(&emitter)), "a beat that landed is promised");
        emitter.stop();

        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = refused.local_addr().unwrap().port();
        drop(refused);
        let dead = spawn_with_client(redis::Client::open(format!("redis://127.0.0.1:{port}").as_str()).unwrap(), &test_session("sid-3125-refused"), None, None)
            .expect("an emitter still spawns: the beat is best-effort");
        assert!(!beats(Some(&dead)), "a beat that never landed is not promised");
        assert!(!beats(None), "no emitter, no promise");
    }

    /// Why: #3125.
    #[test]
    fn the_first_beat_against_a_silent_hub_gives_up_within_the_connect_bound() {
        // Budget: the phase guard, the first beat, and the teardown's SET NX and DEL.
        let port = crate::spawn_silent_redis_peer(6);
        crate::assert_silent_peer_reaches_command_phase(port);
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str()).unwrap();
        let start = std::time::Instant::now();
        let emitter = spawn_with_client(client, &test_session("sid-3125-silent-first-beat"), None, None).expect("spawn emitter");
        let elapsed = start.elapsed();
        assert!(!emitter.beats(), "an unanswered first beat promises nothing");
        let ceiling = REDIS_CONNECT_TIMEOUT + std::time::Duration::from_millis(250);
        assert!(
            elapsed < ceiling,
            "the first beat took {elapsed:?} against a silent hub; it must give up within {ceiling:?} \
             (REDIS_CONNECT_TIMEOUT plus a local connect), not the 1 s response bound"
        );
        drop(emitter); // bounded teardown, outside the measured window
    }

    #[test]
    fn stop_deletes_the_presence_key_immediately() {
        let fake = fake_redis::FakeRedis::spawn();
        let client = redis::Client::open(fake.url().as_str()).expect("open fake client");
        let sid = test_session("sid-2344-stop");
        let key = session_key(&sid.wire());
        let claim_key = edge_claim_key(&sid.wire());

        let emitter = spawn_with_client(client, &sid, Some("coder".into()), None)
            .expect("spawn emitter");
        wait_until(|| fake.contains(&key), "the first beat to land");

        emitter.stop();

        assert!(
            !fake.contains(&key),
            "stop() must remove the presence key immediately, not leave it for a TTL that \
             this fake peer doesn't even implement"
        );
        assert!(
            fake.contains(&claim_key),
            "stop() must pre-claim the reconciler's session-end edge BEFORE removing the \
             presence key, so the reconciler loses the claim and skips its own redundant \
             session.end when it later observes the key gone (MUST FIX 2)"
        );
        assert_eq!(
            fake.call_count("DEL", &key),
            1,
            "remove_presence_key must run exactly once per stop() — the beat_removed guard \
             exists because stop(mut self) always triggers its own Drop when self goes out \
             of scope, and without the guard the DEL (and the claim SET) would fire twice \
             (MUST FIX 3)"
        );
    }

    #[test]
    fn two_launches_of_one_task_beat_under_two_keys() {
        let fake = fake_redis::FakeRedis::spawn();
        let run = |m: &str| darkmux_types::session_id::RunId::mission(m).unwrap();
        let (a, b) = (SessionId::task(run("m-a"), "probe"), SessionId::task(run("m-b"), "probe"));
        let open = || redis::Client::open(fake.url().as_str()).expect("open fake client");
        let ea = spawn_with_client(open(), &a, None, None).expect("spawn emitter");
        let eb = spawn_with_client(open(), &b, None, None).expect("spawn emitter");
        let (ka, kb) = (session_key("m-a.task.probe"), session_key("m-b.task.probe"));
        wait_until(|| fake.contains(&ka) && fake.contains(&kb), "both launches' beats");
        ea.stop();
        assert!(!fake.contains(&ka), "A's stop removes A's key");
        assert!(fake.contains(&kb), "and never B's");
        eb.stop();
    }

    /// Why: #2344.
    #[test]
    fn drop_without_stop_removes_the_presence_key() {
        let fake = fake_redis::FakeRedis::spawn();
        let client = redis::Client::open(fake.url().as_str()).expect("open fake client");
        let sid = test_session("sid-2344-early-return");
        let key = session_key(&sid.wire());
        let claim_key = edge_claim_key(&sid.wire());
        {
            let _emitter = spawn_with_client(client, &sid, Some("coder".into()), None)
                .expect("spawn emitter");
            wait_until(|| fake.contains(&key), "the first beat to land");
            // Scope ends here with NO explicit `.stop()` call — simulating
            // a `?`-return between spawn and the dispatch's clean stop.
        }

        assert!(
            !fake.contains(&key),
            "Drop (reached via an early return, no explicit stop()) must remove the presence \
             key. Before #2344's fix, Drop only halted the beat thread, so a session that \
             ended this way kept a beat with nothing left in the process to ever remove it — \
             this fake peer has no TTL clock, so a key still present here can ONLY mean Drop \
             never issued the DEL."
        );
        assert!(
            fake.contains(&claim_key),
            "Drop must also pre-claim the reconciler's session-end edge, same as stop() — \
             otherwise the reconciler wins the (now-unclaimed) edge and records a redundant \
             session.end alongside this early-returning dispatch's own dispatch.error \
             terminal (MUST FIX 2)"
        );
        assert_eq!(
            fake.call_count("DEL", &key),
            1,
            "only Drop ran here (no explicit stop()), so remove_presence_key must have run \
             exactly once (MUST FIX 3)"
        );
    }

    /// Why: #2344.
    #[test]
    fn drop_via_panic_removes_the_presence_key() {
        let fake = fake_redis::FakeRedis::spawn();
        let client = redis::Client::open(fake.url().as_str()).expect("open fake client");
        let sid = test_session("sid-2344-panic");
        let key = session_key(&sid.wire());
        let claim_key = edge_claim_key(&sid.wire());

        // Silences the expected panic's backtrace.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _emitter = spawn_with_client(client, &sid, Some("coder".into()), None)
                .expect("spawn emitter");
            wait_until(|| fake.contains(&key), "the first beat to land");
            panic!("simulated mid-dispatch panic while the session emitter is in scope (#2344)");
        }));
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the closure should have panicked");

        assert!(
            !fake.contains(&key),
            "a panic unwinding through SessionEmitter's scope must remove the presence key via \
             Drop, matching the RAII precedent this module already uses for the beat thread \
             itself — leaving it behind means a just-panicked dispatch (whose bookend guard \
             already emitted its dispatch.error terminal) keeps reading \"running\" with \
             nothing left in the process to say otherwise."
        );
        assert!(
            fake.contains(&claim_key),
            "Drop-via-panic must also pre-claim the reconciler's session-end edge — the \
             dispatch's bookend guard already emitted a dispatch.error for this panic, so an \
             unclaimed edge would let the reconciler record a redundant session.end on top of \
             it once the (real) TTL lapsed (MUST FIX 2)"
        );
        assert_eq!(
            fake.call_count("DEL", &key),
            1,
            "only Drop ran here (the panic unwound before any explicit stop()), so \
             remove_presence_key must have run exactly once (MUST FIX 3)"
        );
    }

    fn sample_beat() -> SessionBeat {
        SessionBeat {
            session_id: "crew-dispatch-coder-1780493601894484-internal".into(),
            machine_uid: Some("00000000-0000-4000-8000-ABCDEF000009".into()),
            display_name: "laptop".into(),
            role: Some("coder".into()),
            model: Some("qwen3.6-35b".into()),
            mission_id: None,
            beat_ts_ms: 1_780_000_000_000,
        }
    }

    #[test]
    fn session_key_is_namespaced_and_distinct_from_machine_presence() {
        assert_eq!(
            session_key("crew-dispatch-coder-123-internal"),
            "darkmux:session-presence:crew-dispatch-coder-123-internal"
        );
        // Must NOT collide with the machine-presence prefix — else the
        // machine `SCAN darkmux:presence:*` would scoop up session keys.
        assert!(!session_key("x").starts_with("darkmux:presence:"));
    }

    #[test]
    fn beat_round_trips_through_json() {
        let beat = sample_beat();
        let json = serde_json::to_string(&beat).unwrap();
        let back: SessionBeat = serde_json::from_str(&json).unwrap();
        assert_eq!(beat, back);
    }

    #[test]
    fn optional_fields_omitted_when_empty_and_default_back() {
        let beat = SessionBeat {
            session_id: "sid".into(),
            machine_uid: None,
            display_name: "mini".into(),
            role: None,
            model: None,
            mission_id: None,
            beat_ts_ms: 1,
        };
        let json = serde_json::to_string(&beat).unwrap();
        assert!(!json.contains("machine_uid"), "None machine_uid omitted: {json}");
        assert!(!json.contains("role"), "None role omitted: {json}");
        assert!(!json.contains("model"), "None model omitted: {json}");
        let back: SessionBeat = serde_json::from_str(&json).unwrap();
        assert_eq!(beat, back);
    }

    #[test]
    fn mission_id_rides_the_beat_and_is_optional() {
        // A mission's run page is live while ANY of its executions is
        // present; it can only know that if the beat names the mission.
        let mut beat = sample_beat();
        beat.mission_id = Some("crawl-1-abc".into());
        let json = serde_json::to_string(&beat).unwrap();
        assert!(json.contains(r#""mission_id":"crawl-1-abc""#), "mission_id on the wire: {json}");
        beat.mission_id = None;
        let json = serde_json::to_string(&beat).unwrap();
        assert!(!json.contains("mission_id"), "None mission_id omitted: {json}");
        // An older beat without the field still parses.
        let old: SessionBeat = serde_json::from_str(r#"{"session_id":"s","display_name":"m","beat_ts_ms":1}"#).unwrap();
        assert_eq!(old.mission_id, None);
    }

    #[test]
    fn minimal_wire_payload_parses() {
        // Only the load-bearing fields — proving enrichment is optional.
        let json = r#"{"session_id":"sid-9","display_name":"studio","beat_ts_ms":42}"#;
        let beat: SessionBeat = serde_json::from_str(json).unwrap();
        assert_eq!(beat.session_id, "sid-9");
        assert_eq!(beat.display_name, "studio");
        assert_eq!(beat.machine_uid, None);
        assert_eq!(beat.role, None);
    }

    /// Needs a live Redis: `cargo test -p darkmux-flow session_roundtrip -- --ignored`
    /// with `DARKMUX_REDIS_URL` set.
    #[test]
    #[ignore]
    fn session_roundtrip_against_live_redis() {
        let Some(url) = std::env::var("DARKMUX_REDIS_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
        else {
            eprintln!("DARKMUX_REDIS_URL unset — skipping live session round-trip");
            return;
        };
        let client = redis::Client::open(url.as_str()).expect("open redis client");
        let sid = format!("session-selftest-{}", std::process::id());
        let beat = SessionBeat {
            session_id: sid.clone(),
            machine_uid: None,
            display_name: "selftest".into(),
            role: Some("coder".into()),
            model: None,
            mission_id: None,
            beat_ts_ms: crate::presence::now_ms(),
        };
        write_session_beat(&client, &beat, DEFAULT_TTL_SECS).expect("write_session_beat");
        let live = read_live_sessions(&client).expect("read_live_sessions");
        let found = live.iter().find(|b| b.session_id == sid).cloned();
        // Clean up BEFORE asserting so a failure can't leak the key.
        let mut conn = open_redis_connection_bounded(&client, REDIS_CONNECT_TIMEOUT).unwrap();
        let _: redis::Value = redis::cmd("DEL")
            .arg(session_key(&sid))
            .query(&mut conn)
            .unwrap();
        assert_eq!(
            found.as_ref().map(|b| b.session_id.as_str()),
            Some(sid.as_str()),
            "self-test beat should appear in read_live_sessions"
        );
        assert_eq!(found.unwrap(), beat, "round-tripped beat should match");
    }

    /// Why: #2227. The tight ceiling (~3.1 s measured) fails when any one of the three bounds is removed.
    #[test]
    fn session_emitter_stop_against_silent_peer_returns_within_bounded_time() {
        // Budget: the phase guard, the first beat's SET, claim_edge's SET NX,
        // stop's DEL, plus slack for a second beat if the thread laps.
        let port = crate::spawn_silent_redis_peer(8);
        // Pins the phase first: a wall-clock bound alone passes on a connect failure too.
        crate::assert_silent_peer_reaches_command_phase(port);
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str())
            .expect("open client against the fake peer");

        // The first beat's SET runs inside the spawn now (#3125).
        let start = std::time::Instant::now();
        let emitter = spawn_with_client(
            client,
            &test_session("sid-2227-teardown"),
            Some("coder".to_string()),
            None,
        )
        .expect("spawn emitter");
        assert!(!emitter.beats(), "a silent peer never acknowledged the first beat");
        emitter.stop();
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "spawning and stopping a SessionEmitter took {elapsed:?} against a command-silent \
             peer; expected bounded by 3 x REDIS_RESPONSE_TIMEOUT + connects \
             (~3.1s measured). Before #2227 this wedged (measured 89.42s), \
             stranding the dispatch with no terminal record."
        );
    }

    /// Why: #2344 (review, MUST FIX 3), #2227.
    #[test]
    fn drop_without_stop_against_silent_peer_returns_within_bounded_time() {
        let port = crate::spawn_silent_redis_peer(8);
        crate::assert_silent_peer_reaches_command_phase(port);
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str())
            .expect("open client against the fake peer");

        let start = std::time::Instant::now();
        {
            let _emitter = spawn_with_client(
                client,
                &test_session("sid-2227-drop-teardown"),
                Some("coder".to_string()),
                None,
            )
            .expect("spawn emitter");

            // Let the beat thread get inside the SET before tearing down.
            std::thread::sleep(std::time::Duration::from_millis(250));
            // Scope ends here with NO explicit `.stop()` — Drop alone must
            // run the same bounded teardown `stop()` does.
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "SessionEmitter::drop() (no explicit stop()) took {elapsed:?} against a \
             command-silent peer; expected bounded the same way stop() is (~3.1s measured), \
             since remove_presence_key issues the same three bounded commands from either \
             path. An unbounded Drop would stall a panic unwind or an early ?-return \
             indefinitely instead of letting the dispatch's own terminal record land."
        );
    }

    /// Why: #2227.
    #[test]
    fn write_session_beat_against_silent_peer_errs_within_bounded_time() {
        let port = crate::spawn_silent_redis_peer(2);
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str()).unwrap();
        let beat = SessionBeat {
            session_id: "sid-2227-beat".into(),
            machine_uid: None,
            display_name: "test".into(),
            role: None,
            model: None,
            mission_id: None,
            beat_ts_ms: 1,
        };

        let start = std::time::Instant::now();
        let res = write_session_beat(&client, &beat, DEFAULT_TTL_SECS);
        let elapsed = start.elapsed();

        let err = res.expect_err("a command-silent peer must surface as Err, not block");
        // Prove the failure came from the COMMAND phase, not the connect —
        // otherwise this degenerates into a duplicate of the #278 connect test.
        let msg = format!("{err:#}");
        assert!(
            msg.contains("SET session beat"),
            "expected a SET-phase error (the connect must have SUCCEEDED); got {msg}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "write_session_beat took {elapsed:?}; expected bounded by \
             REDIS_RESPONSE_TIMEOUT (1s) + connect. Unbounded before #2227."
        );
    }

    /// Why: #2227.
    #[test]
    fn read_live_sessions_against_silent_peer_errs_within_bounded_time() {
        let port = crate::spawn_silent_redis_peer(2);
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str()).unwrap();

        let start = std::time::Instant::now();
        let res = read_live_sessions(&client);
        let elapsed = start.elapsed();

        let err = res.expect_err("a command-silent peer must surface as Err, not block");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("SCAN session-presence keys"),
            "expected a SCAN-phase error (the connect must have SUCCEEDED); got {msg}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "read_live_sessions took {elapsed:?}; expected bounded by \
             REDIS_RESPONSE_TIMEOUT (1s) + connect. Unbounded before #2227."
        );
    }
}
