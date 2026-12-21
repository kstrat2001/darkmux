//! Fleet presence: a short-TTL Redis key per live machine, keyed on its hardware uid: #638, #640.
//! Ephemeral and apart from the flow stream: presence beats are not flow records (#638).

use crate::{bound_redis_response, open_redis_connection_bounded, REDIS_CONNECT_TIMEOUT};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const PRESENCE_KEY_PREFIX: &str = "darkmux:presence:";

/// Why 5 s with a 15 s TTL: a dropped beat or two never flaps a machine offline (#638).
pub const DEFAULT_BEAT_INTERVAL_SECS: u64 = 5;

pub const DEFAULT_TTL_SECS: u64 = 15;

/// Why twice the TTL: a perfect clock reads up to a TTL behind (#3017).
pub const CLOCK_SKEW_THRESHOLD_MS: u64 = 2 * DEFAULT_TTL_SECS * 1000;

/// Negative means behind; `hub_now_ms` is the hub's clock when the beat was read.
pub fn clock_skew_ms(beat_ts_ms: u64, hub_now_ms: u64) -> i64 {
    beat_ts_ms as i64 - hub_now_ms as i64
}

/// The one wording `machine list` and `doctor` share; `None` at or under the threshold.
pub fn clock_skew_words(skew_ms: i64) -> Option<String> {
    if skew_ms.unsigned_abs() <= CLOCK_SKEW_THRESHOLD_MS {
        return None;
    }
    let secs = skew_ms.unsigned_abs() / 1000;
    let amount = match secs {
        s if s < 3600 => format!("{}m", (s + 30) / 60),
        s => format!("{}h{}m", s / 3600, (s % 3600 + 30) / 60),
    };
    let side = if skew_ms < 0 { "behind" } else { "ahead of" };
    Some(format!("clock {amount} {side} the hub"))
}

pub fn skews_of(beats: &[PresenceBeat], hub_now_ms: u64) -> Vec<(String, i64)> {
    beats.iter().map(|b| (b.display_name.clone(), clock_skew_ms(b.beat_ts_ms, hub_now_ms))).collect()
}

pub fn read_hub_time_ms(client: &redis::Client) -> Result<u64> {
    let mut conn = open_redis_connection_bounded(client, REDIS_CONNECT_TIMEOUT)
        .context("getting Redis connection for the hub clock")?;
    bound_redis_response(&conn);
    hub_time_ms_on(&mut conn)
}

/// [`read_hub_time_ms`] on a connection the caller holds (#3432).
pub fn hub_time_ms_on(conn: &mut redis::Connection) -> Result<u64> {
    let (secs, micros): (u64, u64) = redis::cmd("TIME").query(conn).context("TIME")?;
    Ok(secs * 1000 + micros / 1000)
}

/// What a live machine publishes each heartbeat. Kept small (refreshed every
/// few seconds). The identity key is `machine_uid` (stable hardware id);
/// `display_name` is the mutable operator label. `specs` is best-effort
/// enrichment for the machine cards, omitted from the wire when absent.
///
/// (#1855) There used to be a `loaded_models: Vec<String>` beside it, with
/// this doc promising both were "forward-compatible — a later phase
/// populates them without a format change". For `specs` that phase arrived
/// (#2083). For `loaded_models` it never did: every beat hardcoded
/// `Vec::new()`, `skip_serializing_if` meant it was never once on the wire,
/// and its only reader was an unmounted component (deleted in #2725). A
/// field that promises enrichment and ships empty forever is the same
/// confidently-wrong shape this issue is about, one layer down, so it is
/// gone rather than re-promised. The richer per-model data already has a
/// home: `/machine/specs` carries `loaded_models` as structured
/// `LoadedModel` rows, on demand, instead of restating it every few seconds
/// on a heartbeat. Re-adding it here means populating it in the same
/// commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PresenceBeat {
    /// Stable hardware identity (`darkmux_hardware::machine_uid`) — the key
    /// suffix and the join key for this machine's flow records. Immutable.
    pub machine_uid: String,
    /// Mutable operator label (`resolve_machine_id`: `DARKMUX_MACHINE_ID` else
    /// hostname). Shown in the UI; never used as identity.
    pub display_name: String,
    /// `FLOW_SCHEMA_VERSION` this daemon's binary writes — the *live* version
    /// signal the skew check keys on, instead of scanning stream contents.
    pub schema_version: String,
    /// Unix-ms at beat-write time. Diagnostic / "last beat" display only —
    /// liveness is governed by Redis key existence (TTL), NOT by comparing
    /// this against the reader's clock.
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub beat_ts_ms: u64,
    /// One-line machine summary, best-effort. The producer
    /// (`darkmux_hardware::format_spec_summary`) emits `"<chip> · <N> GB"`,
    /// dropping the RAM half when the reading is unknown — so `"Apple M5
    /// Max · 128 GB"`, or just `"Apple M5 Max"` when it is not. Core count
    /// is NOT in it; an earlier version of this line said `chip · ram ·
    /// cores` and no producer ever emitted the third field. Display-only:
    /// never parsed, never keyed on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub specs: Option<String>,
    /// (#1580) The darkmux version this daemon's binary is. `None` from a peer
    /// running a build that predates this field.
    ///
    /// It lives HERE, on the heartbeat, and not only on `machine list`,
    /// because presence needs no HTTP reachability — it travels the shared
    /// Redis. The failure that motivated #1580 is exactly the case where the
    /// deep probe cannot answer: a peer whose daemon is up and heartbeating
    /// but whose HTTP surface is unreachable. `schema_version` above already
    /// proved the pattern works; the darkmux version is the other half of the
    /// same question and was the half nobody could get.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub darkmux_version: Option<String>,
    /// (#3022) The fleet position this machine declares (`fleet.mode`),
    /// stated on every beat so a reader learns which machine is the hub
    /// without asking it. `None` from a peer running a build that predates
    /// this field: not stated, never read as `standalone`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub fleet_mode: Option<darkmux_types::config::DeclaredFleetMode>,
}

pub fn presence_key(machine_uid: &str) -> String {
    format!("{PRESENCE_KEY_PREFIX}{machine_uid}")
}

/// Errors propagate so the emitter logs and carries on; a Redis blip never crashes the daemon.
pub fn write_beat(client: &redis::Client, beat: &PresenceBeat, ttl_secs: u64) -> Result<()> {
    let payload = serde_json::to_string(beat).context("serializing presence beat")?;
    let mut conn = open_redis_connection_bounded(client, REDIS_CONNECT_TIMEOUT)
        .context("getting Redis connection for presence write")?;
    // Why the reply is bounded too: #2227.
    bound_redis_response(&conn);
    // `redis::Value`, so the `+OK` status parses whatever its shape.
    let _: redis::Value = redis::cmd("SET")
        .arg(presence_key(&beat.machine_uid))
        .arg(payload)
        .arg("EX")
        .arg(ttl_secs)
        .query(&mut conn)
        .context("SET presence beat")?;
    Ok(())
}

/// A malformed payload is skipped; a cursor `SCAN`, never `KEYS`.
pub fn read_live(client: &redis::Client) -> Result<Vec<PresenceBeat>> {
    let mut conn = open_redis_connection_bounded(client, REDIS_CONNECT_TIMEOUT)
        .context("getting Redis connection for presence read")?;
    // Why each `SCAN`/`MGET` is bounded: #2227.
    bound_redis_response(&conn);
    read_live_on(&mut conn)
}

/// [`read_live`] on a connection the caller holds (#3432).
pub fn read_live_on(conn: &mut redis::Connection) -> Result<Vec<PresenceBeat>> {
    let values = scan_and_mget(conn, &format!("{PRESENCE_KEY_PREFIX}*"), "presence")?;
    Ok(values.iter().flatten().filter_map(|json| serde_json::from_str::<PresenceBeat>(json).ok()).collect())
}

/// Why one `MGET` after a cursor `SCAN`: #3432. A key that expired between them is `None`.
pub(crate) fn scan_and_mget(conn: &mut redis::Connection, pattern: &str, what: &str) -> Result<Vec<Option<String>>> {
    let mut cursor = "0".to_string();
    let mut keys: Vec<String> = Vec::new();
    loop {
        let (next, batch): (String, Vec<String>) = redis::cmd("SCAN")
            .arg(&cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(200)
            .query(conn)
            .with_context(|| format!("SCAN {what} keys"))?;
        keys.extend(batch);
        if next == "0" {
            break;
        }
        cursor = next;
    }
    if keys.is_empty() {
        // MGET with no keys is an error, not an empty reply.
        return Ok(Vec::new());
    }
    redis::cmd("MGET").arg(&keys).query(conn).with_context(|| format!("MGET {what} keys"))
}

fn build_beat(
    machine_uid: &str,
    display_name: &str,
    schema_version: &str,
    spec_summary: Option<String>,
    fleet_mode: darkmux_types::config::DeclaredFleetMode,
) -> PresenceBeat {
    PresenceBeat {
        machine_uid: machine_uid.to_string(),
        display_name: display_name.to_string(),
        schema_version: schema_version.to_string(),
        beat_ts_ms: now_ms(),
        specs: spec_summary,
        darkmux_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        fleet_mode: Some(fleet_mode),
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Self-disables with no Redis URL or no hardware uid (#640); a Redis blip never crashes the daemon.
pub fn spawn_emitter_thread() -> Option<std::thread::JoinHandle<()>> {
    // Why: #661.
    let url = crate::redis_url()?;
    let machine_uid = match darkmux_hardware::machine_uid() {
        Some(uid) => uid.to_string(),
        None => {
            eprintln!(
                "{}",
                darkmux_types::style::warn(
                    "presence: no stable machine UID (no IOPlatformUUID on macOS, no machine-id on Linux); \
                     presence disabled — this machine can't be identified, and it \
                     won't masquerade under a name (#640)"
                )
            );
            return None;
        }
    };
    // The display label — mutable, never identity. Defaults to the hostname
    // when DARKMUX_MACHINE_ID is unset.
    let display_name = crate::resolve_machine_id().unwrap_or_else(|| "unknown".to_string());
    let schema_version = crate::FLOW_SCHEMA_VERSION.to_string();
    // Computed once: hardware does not change for the process (#2083, #1855).
    let spec_summary = darkmux_hardware::spec_summary();

    let spawned = std::thread::Builder::new()
        .name("darkmux-presence".to_string())
        .spawn(move || {
            let client = match redis::Client::open(url.expose_for_probe()) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{}", darkmux_types::style::warn(&format!("presence: could not open Redis client ({e}); presence disabled")));
                    return;
                }
            };
            eprintln!(
                "presence: heartbeat emitter started — uid={machine_uid} \
                 display={display_name} schema={schema_version} \
                 (every {DEFAULT_BEAT_INTERVAL_SECS}s, TTL {DEFAULT_TTL_SECS}s)"
            );
            // Logs only on health transitions, so a down Redis never spams the log.
            let mut healthy: Option<bool> = None;
            loop {
                let beat = build_beat(
                    &machine_uid,
                    &display_name,
                    &schema_version,
                    spec_summary.clone(),
                    darkmux_types::config_access::declared_fleet_mode(),
                );
                match write_beat(&client, &beat, DEFAULT_TTL_SECS) {
                    Ok(()) => {
                        if healthy != Some(true) {
                            eprintln!(
                                "presence: heartbeat publishing as `{}`",
                                presence_key(&machine_uid)
                            );
                            healthy = Some(true);
                        }
                    }
                    Err(e) => {
                        if healthy != Some(false) {
                            eprintln!(
                                "{}",
                                darkmux_types::style::warn(&format!(
                                    "presence: heartbeat write failing (retrying every \
                                     {DEFAULT_BEAT_INTERVAL_SECS}s): {e}"
                                ))
                            );
                            healthy = Some(false);
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(DEFAULT_BEAT_INTERVAL_SECS));
            }
        });

    match spawned {
        Ok(handle) => Some(handle),
        Err(e) => {
            eprintln!("{}", darkmux_types::style::warn(&format!("presence: could not spawn emitter thread ({e}); presence disabled")));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_types::config::DeclaredFleetMode;

    /// Why each half is bounded and timed separately: #2227.
    #[test]
    fn presence_write_and_read_against_silent_peer_err_within_bounded_time() {
        let port = crate::spawn_silent_redis_peer(4);
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str()).unwrap();

        let start = std::time::Instant::now();
        let write_res = write_beat(&client, &sample_beat(), DEFAULT_TTL_SECS);
        let write_elapsed = start.elapsed();
        let write_err = write_res.expect_err("a command-silent peer must surface as Err");
        let write_msg = format!("{write_err:#}");
        // COMMAND-phase, not connect-phase — otherwise vacuous against #278.
        assert!(
            write_msg.contains("SET presence beat"),
            "expected a SET-phase error (the connect must have SUCCEEDED); got {write_msg}"
        );
        assert!(
            write_elapsed < std::time::Duration::from_secs(3),
            "write_beat took {write_elapsed:?}; expected bounded by \
             REDIS_RESPONSE_TIMEOUT (1s) + connect. Unbounded before #2227."
        );

        let start = std::time::Instant::now();
        let read_res = read_live(&client);
        let read_elapsed = start.elapsed();
        let read_err = read_res.expect_err("a command-silent peer must surface as Err");
        let read_msg = format!("{read_err:#}");
        assert!(
            read_msg.contains("SCAN presence keys"),
            "expected a SCAN-phase error (the connect must have SUCCEEDED); got {read_msg}"
        );
        assert!(
            read_elapsed < std::time::Duration::from_secs(3),
            "read_live took {read_elapsed:?}; expected bounded by \
             REDIS_RESPONSE_TIMEOUT (1s) + connect. Unbounded before #2227."
        );
    }

    /// Why: #3017.
    #[test]
    fn a_skew_is_worded_only_past_the_threshold() {
        let hub = 1_800_000_000_000u64;
        let at = |behind_ms: u64| clock_skew_words(clock_skew_ms(hub - behind_ms, hub));
        assert_eq!(at(0), None);
        assert_eq!(at(DEFAULT_TTL_SECS * 1000), None, "a perfect clock read from a full-TTL-old beat");
        assert_eq!(at(CLOCK_SKEW_THRESHOLD_MS), None, "the threshold itself is not past it");
        assert_eq!(at(CLOCK_SKEW_THRESHOLD_MS + 1000).as_deref(), Some("clock 1m behind the hub"));
        assert_eq!(at(10 * 60 * 1000).as_deref(), Some("clock 10m behind the hub"));
        assert_eq!(clock_skew_words(clock_skew_ms(hub + 3 * 60 * 1000, hub)).as_deref(), Some("clock 3m ahead of the hub"));
        assert_eq!(at(2 * 3600 * 1000 + 5 * 60 * 1000).as_deref(), Some("clock 2h5m behind the hub"));
    }

    #[test]
    fn skews_of_pairs_each_beat_with_its_name() {
        let mut b = sample_beat();
        b.display_name = "studio".into();
        b.beat_ts_ms = 1_000_000 - 600_000;
        assert_eq!(skews_of(&[b], 1_000_000), vec![("studio".to_string(), -600_000)]);
    }

    fn sample_beat() -> PresenceBeat {
        PresenceBeat {
            machine_uid: "00000000-0000-4000-8000-ABCDEF000009".into(),
            display_name: "laptop".into(),
            schema_version: "1.10.0".into(),
            beat_ts_ms: 1_780_000_000_000,
            specs: Some("Apple Silicon · 128 GB".into()),
            darkmux_version: Some("2.8.0".into()),
            fleet_mode: Some(DeclaredFleetMode::Hub),
        }
    }

    /// Why: #1580.
    #[test]
    fn a_beat_carries_the_darkmux_version_over_the_wire() {
        let json = serde_json::to_string(&sample_beat()).unwrap();
        assert!(json.contains("darkmux_version"), "field must reach the wire: {json}");
        let back: PresenceBeat = serde_json::from_str(&json).unwrap();
        assert_eq!(back.darkmux_version.as_deref(), Some("2.8.0"));
    }

    #[test]
    fn a_beat_from_an_older_peer_without_the_field_still_parses() {
        let old = r#"{"machine_uid":"U","display_name":"studio","schema_version":"1.19.0","beat_ts_ms":1}"#;
        let back: PresenceBeat = serde_json::from_str(old).expect("older beat must still parse");
        assert_eq!(back.darkmux_version, None, "absent means unknown, not an error");
        assert_eq!(back.display_name, "studio");
    }

    #[test]
    fn an_unset_version_is_omitted_from_the_wire_entirely() {
        let mut b = sample_beat();
        b.darkmux_version = None;
        let json = serde_json::to_string(&b).unwrap();
        assert!(!json.contains("darkmux_version"), "must be omitted, not null: {json}");
    }

    /// Why: #3022.
    #[test]
    fn a_beat_states_the_declared_fleet_mode_and_an_older_beat_states_none() {
        let beat = build_beat("UID-3", "mini", "2.0.0", None, DeclaredFleetMode::Hub);
        let json = serde_json::to_string(&beat).unwrap();
        assert!(json.contains(r#""fleet_mode":"hub""#), "{json}");
        let back: PresenceBeat = serde_json::from_str(&json).unwrap();
        assert_eq!(back.fleet_mode, Some(DeclaredFleetMode::Hub));
        let old = r#"{"machine_uid":"U","display_name":"studio","schema_version":"1.19.0","beat_ts_ms":1}"#;
        assert_eq!(serde_json::from_str::<PresenceBeat>(old).unwrap().fleet_mode, None);
    }

    /// Why: #2083, #1855.
    #[test]
    fn build_beat_carries_the_computed_spec_summary() {
        let beat = build_beat("UID-1", "laptop", "1.10.0", Some("Apple M5 Max · 128 GB".into()), DeclaredFleetMode::Standalone);
        assert_eq!(beat.specs.as_deref(), Some("Apple M5 Max · 128 GB"));
        assert_eq!(beat.machine_uid, "UID-1");
        assert_eq!(beat.display_name, "laptop");
    }

    #[test]
    fn build_beat_omits_specs_when_the_probe_failed() {
        let beat = build_beat("UID-2", "studio", "1.10.0", None, DeclaredFleetMode::Standalone);
        assert_eq!(beat.specs, None);
    }

    #[test]
    fn presence_key_is_namespaced_on_uid() {
        assert_eq!(
            presence_key("00000000-0000-4000-8000-ABCDEF000009"),
            "darkmux:presence:00000000-0000-4000-8000-ABCDEF000009"
        );
    }

    #[test]
    fn beat_round_trips_through_json() {
        let beat = sample_beat();
        let json = serde_json::to_string(&beat).unwrap();
        let back: PresenceBeat = serde_json::from_str(&json).unwrap();
        assert_eq!(beat, back);
    }

    #[test]
    fn optional_fields_omitted_when_empty_and_default_back() {
        let beat = PresenceBeat {
            machine_uid: "UID-2".into(),
            display_name: "mini".into(),
            schema_version: "1.10.0".into(),
            beat_ts_ms: 1,
            specs: None,
            darkmux_version: None,
            fleet_mode: None,
        };
        let json = serde_json::to_string(&beat).unwrap();
        assert!(!json.contains("specs"), "None specs should be omitted: {json}");
        let back: PresenceBeat = serde_json::from_str(&json).unwrap();
        assert_eq!(beat, back);
    }

    #[test]
    fn minimal_wire_payload_parses() {
        // A beat that only carries the load-bearing fields (what the emitter
        // publishes) must parse — proving the enrichment fields are optional.
        let json = r#"{"machine_uid":"UID-3","display_name":"studio","schema_version":"1.10.0","beat_ts_ms":42}"#;
        let beat: PresenceBeat = serde_json::from_str(json).unwrap();
        assert_eq!(beat.machine_uid, "UID-3");
        assert_eq!(beat.display_name, "studio");
        assert_eq!(beat.specs, None);
    }

    /// Needs a live Redis: `cargo test -p darkmux-flow presence_roundtrip -- --ignored`
    /// with `DARKMUX_REDIS_URL` set.
    #[test]
    #[ignore]
    fn presence_roundtrip_against_live_redis() {
        let Some(url) = std::env::var("DARKMUX_REDIS_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
        else {
            eprintln!("DARKMUX_REDIS_URL unset — skipping live presence round-trip");
            return;
        };
        let client = redis::Client::open(url.as_str()).expect("open redis client");
        let uid = format!("presence-selftest-{}", std::process::id());
        let beat = PresenceBeat {
            machine_uid: uid.clone(),
            display_name: "selftest".into(),
            schema_version: crate::FLOW_SCHEMA_VERSION.to_string(),
            beat_ts_ms: now_ms(),
            specs: None,
            darkmux_version: None,
            fleet_mode: None,
        };
        write_beat(&client, &beat, DEFAULT_TTL_SECS).expect("write_beat");
        let live = read_live(&client).expect("read_live");
        let found = live.iter().find(|b| b.machine_uid == uid).cloned();
        // Clean up BEFORE asserting so a failure can't leak the key.
        let mut conn = open_redis_connection_bounded(&client, REDIS_CONNECT_TIMEOUT).unwrap();
        let _: redis::Value = redis::cmd("DEL")
            .arg(presence_key(&uid))
            .query(&mut conn)
            .unwrap();
        assert_eq!(
            found.as_ref().map(|b| b.machine_uid.as_str()),
            Some(uid.as_str()),
            "self-test beat should appear in read_live"
        );
        assert_eq!(found.unwrap(), beat, "round-tripped beat should match what was written");
    }
}
