//! `GET /panel/:id`: a command's own output in the viewer, so it cannot drift from the CLI. Why: #1569, #1911.
//! A remote caller is served it redacted (#3157). The timeout kills only the child: a new entry must bound its own subprocesses. Why: #3916.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::redaction::{redact_panel_stdout, Redaction};
use darkmux_types::panel_audience::{self, Withheld};
use crate::wire::PanelResponse;
use crate::{current_millis, AppState};

pub(crate) const PANEL_CACHE_TTL: Duration = Duration::from_millis(3_000);

/// Above one cold spawn (about 5s), not stale-while-refresh: one rule, and `age_ms` stays honest. Why: #3071.
pub(crate) const FLEET_PANEL_CACHE_TTL: Duration = Duration::from_millis(8_000);

/// A slow child must never wedge the daemon route. Why: #1570, #1573.
const PANEL_SPAWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Measured 5.6s to 7.1s; kept below [`MANUAL_MIN_INTERVAL`] so a timeout's floor release still matters. Why: #3071.
const DOCTOR_SPAWN_TIMEOUT: Duration = Duration::from_secs(25);

const STDERR_TAIL_LINES: usize = 8;

const PANEL_STDOUT_CAP_BYTES: usize = 512 * 1024;

/// Non-simple, so a foreign origin's CORS preflight fails and the request never reaches doctor. Why: #1602.
pub(crate) const PANEL_HEADER: &str = "x-darkmux-panel";

/// Server-enforced, since `auto_refresh: false` is only advice to the viewer. Why: #1286, #1602.
const MANUAL_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// Past every TTL and the manual floor, so no entry still being served is dropped. Why: #3534.
const PANEL_CACHE_RETAIN: Duration = MANUAL_MIN_INTERVAL;

/// `argv` is empty (the default) or flag-shaped: never a client string. Why: #1911.
pub(crate) struct PanelOptValue {
    pub(crate) value: &'static str,
    pub(crate) argv: &'static [&'static str],
}

/// The shape is the legality proof: no field can hold a client-echoed value. Why: #1911.
pub(crate) struct PanelOpt {
    pub(crate) name: &'static str,
    /// `values[0]` is the default and must have an empty argv, so it shares the no-selection cache key. Why: #1911.
    pub(crate) values: &'static [PanelOptValue],
}

const ALL_OPT: PanelOpt = PanelOpt {
    name: "all",
    values: &[
        PanelOptValue { value: "recent", argv: &[] },
        PanelOptValue { value: "all", argv: &["--all"] },
    ],
};

/// Text-scanned against `RunKindArg` and the UI's `RUNS_KINDS` by `run_kind_arg_vocabulary_matches_the_ui_runs_kinds_twin`. Why: #1911.
const RUN_LIST_KIND_OPT: PanelOpt = PanelOpt {
    name: "kind",
    values: &[
        PanelOptValue { value: "all", argv: &[] },
        PanelOptValue { value: "mission", argv: &["--kind", "mission"] },
        PanelOptValue { value: "dispatch", argv: &["--kind", "dispatch"] },
        PanelOptValue { value: "lab", argv: &["--kind", "lab"] },
    ],
};

/// Client twin: `RUN_LIST_USAGE_OPT` in `ui/src/lenses/console/panels.ts`, drift-guarded. Why: #2902.
const RUN_LIST_USAGE_OPT: PanelOpt = PanelOpt {
    name: "usage",
    values: &[
        PanelOptValue { value: "off", argv: &[] },
        PanelOptValue { value: "on", argv: &["--usage"] },
    ],
};

const MISSION_STATUS_OPTS: &[PanelOpt] = &[ALL_OPT];
const RUN_LIST_OPTS: &[PanelOpt] = &[RUN_LIST_KIND_OPT, ALL_OPT, RUN_LIST_USAGE_OPT];

pub(crate) struct PanelSpec {
    /// Carried here, so `panel_spec`'s one match is the only table. Why: #1602.
    pub(crate) id: &'static str,
    pub(crate) argv: &'static [&'static str],
    pub(crate) auto_refresh: bool,
    pub(crate) cache_ttl: Duration,
    pub(crate) spawn_timeout: Duration,
    pub(crate) opts: &'static [PanelOpt],
    /// Hands the child a fleet-snapshot file instead of its own Redis round trip. Why: #1914, #1711.
    pub(crate) needs_fleet_snapshot: bool,
    pub(crate) roster_opt: Option<RosterOpt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RosterOpt {
    pub(crate) name: &'static str,
    pub(crate) flag: Option<&'static str>,
}

const PROFILE_LIST_REMOTE_OPT: PanelOpt = PanelOpt {
    name: "remote",
    values: &[
        PanelOptValue { value: "off", argv: &[] },
        PanelOptValue { value: "on", argv: &["--remote"] },
    ],
};

const PROFILE_LIST_OPTS: &[PanelOpt] = &[PROFILE_LIST_REMOTE_OPT];

const ROSTER_MACHINE_OPT: &str = "machine";
const ROSTER_MACHINE_FLAG: &str = "--machine";
const POSITIONAL_SEPARATOR: &str = "--";

const ROSTER_AS_FLAG: RosterOpt = RosterOpt { name: ROSTER_MACHINE_OPT, flag: Some(ROSTER_MACHINE_FLAG) };
const ROSTER_AS_POSITIONAL: RosterOpt = RosterOpt { name: ROSTER_MACHINE_OPT, flag: None };

/// Test-only, independent of `panel_spec`, so the drift guard checks against a second list. Why: #1602.
#[cfg(test)]
pub(crate) const PANEL_IDS: &[&str] = &[
    "mission-status",
    "role-list",
    "machine-status",
    "machine-list",
    "config-list",
    "flow-status",
    "lab-fixture-list",
    "run-list",
    "profile-list",
    "doctor",
];

pub(crate) fn panel_spec(id: &str) -> Option<PanelSpec> {
    let (id, argv, auto_refresh, ttl, opts): (
        &'static str,
        &'static [&'static str],
        bool,
        Duration,
        &'static [PanelOpt],
    ) = match id {
        "mission-status" => ("mission-status", &["mission", "status"], true, FLEET_PANEL_CACHE_TTL, MISSION_STATUS_OPTS),
        "role-list" => ("role-list", &["role", "list"], true, PANEL_CACHE_TTL, &[]),
        "machine-status" => ("machine-status", &["machine", "status"], true, PANEL_CACHE_TTL, &[]),
        // A phone has no tooltips: this is the touch path for a machine's status. Why: #3053.
        "machine-list" => ("machine-list", &["machine", "list"], true, PANEL_CACHE_TTL, &[]),
        "config-list" => ("config-list", &["config", "list"], true, PANEL_CACHE_TTL, &[]),
        "flow-status" => ("flow-status", &["flow", "status"], true, PANEL_CACHE_TTL, &[]),
        "lab-fixture-list" => ("lab-fixture-list", &["lab", "fixture", "list"], true, PANEL_CACHE_TTL, &[]),
        // The CLI twin of the RUNS lens's union. Why: #1911.
        "run-list" => ("run-list", &["run", "list"], true, FLEET_PANEL_CACHE_TTL, RUN_LIST_OPTS),
        // Reveals only this machine's own allow-list entry on each peer, never the peer's. Why: #3157.
        "profile-list" => ("profile-list", &["profile", "list"], true, PANEL_CACHE_TTL, PROFILE_LIST_OPTS),
        // Manual-run only: TTL 0, never auto-refreshed, and floored server-side. Why: #1286.
        "doctor" => ("doctor", &["doctor"], false, Duration::ZERO, &[]),
        _ => return None,
    };
    // A future panel that reads the fleet stream must flip this deliberately. Why: #1914, #1711.
    let needs_fleet_snapshot = matches!(id, "run-list" | "mission-status");
    let roster_opt = match id {
        "profile-list" => Some(ROSTER_AS_FLAG),
        "machine-status" => Some(ROSTER_AS_POSITIONAL),
        _ => None,
    };
    Some(PanelSpec { id, argv, auto_refresh, cache_ttl: ttl, spawn_timeout: spawn_timeout_for(id), opts, needs_fleet_snapshot, roster_opt })
}

fn spawn_timeout_for(id: &str) -> Duration {
    if id == "doctor" {
        DOCTOR_SPAWN_TIMEOUT
    } else {
        PANEL_SPAWN_TIMEOUT
    }
}

#[derive(Debug)]
struct ResolvedOpt {
    name: &'static str,
    value: &'static str,
    argv: &'static [&'static str],
    is_default: bool,
}

/// Errs naming the legal set; `Ok` holds one entry per declared opt, in declaration order. Why: #1911.
fn resolve_opts(spec: &PanelSpec, requested: &HashMap<String, String>) -> Result<Vec<ResolvedOpt>, String> {
    let legal_names: Vec<&'static str> = spec.opts.iter().map(|o| o.name).collect();
    for name in requested.keys() {
        if !spec.opts.iter().any(|o| o.name == name.as_str()) {
            return Err(format!(
                "unknown option \"{name}\" for panel \"{}\": legal options: {}\n",
                spec.id,
                if legal_names.is_empty() { "(none)".to_string() } else { legal_names.join(", ") }
            ));
        }
    }

    let mut out = Vec::with_capacity(spec.opts.len());
    for opt in spec.opts {
        let default_value = opt.values[0].value;
        let selected: &str = requested.get(opt.name).map(String::as_str).unwrap_or(default_value);
        let Some(pv) = opt.values.iter().find(|v| v.value == selected) else {
            let legal: Vec<&'static str> = opt.values.iter().map(|v| v.value).collect();
            return Err(format!(
                "unknown value \"{selected}\" for option \"{}\" on panel \"{}\": legal values: {}\n",
                opt.name,
                spec.id,
                legal.join(", ")
            ));
        };
        out.push(ResolvedOpt { name: opt.name, value: pv.value, argv: pv.argv, is_default: pv.value == default_value });
    }
    Ok(out)
}

fn compose_argv(spec: &PanelSpec, resolved: &[ResolvedOpt]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = spec.argv.to_vec();
    for r in resolved {
        out.extend_from_slice(r.argv);
    }
    out
}

/// Defaults are dropped, so no selection and the explicit default share one key. Why: #1911.
fn variant_key(spec_id: &str, resolved: &[ResolvedOpt]) -> String {
    let mut pairs: Vec<(&str, &str)> =
        resolved.iter().filter(|r| !r.is_default).map(|r| (r.name, r.value)).collect();
    pairs.sort_by_key(|(name, _)| *name);
    if pairs.is_empty() {
        spec_id.to_string()
    } else {
        let joined = pairs.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("&");
        format!("{spec_id}?{joined}")
    }
}

/// Every declared opt's value, defaults included. Why: #1911.
fn opts_map(resolved: &[ResolvedOpt]) -> std::collections::BTreeMap<String, String> {
    resolved.iter().map(|r| (r.name.to_string(), r.value.to_string())).collect()
}

/// Taken out of `requested`, so [`resolve_opts`] still refuses `machine` on a panel without it. Why: #3045.
fn resolve_roster_opt(
    spec: &PanelSpec,
    requested: &mut HashMap<String, String>,
    roster_ids: &[String],
    remote_on: bool,
) -> Result<Option<String>, String> {
    let Some(RosterOpt { name, .. }) = spec.roster_opt else { return Ok(None) };
    let Some(raw) = requested.remove(name) else { return Ok(None) };
    if raw.is_empty() {
        return Ok(None);
    }
    let Some(id) = roster_ids.iter().find(|id| id.eq_ignore_ascii_case(&raw)) else {
        return Err(format!(
            "unknown value \"{raw}\" for option \"{name}\" on panel \"{}\": legal values: {}\n",
            spec.id,
            if roster_ids.is_empty() { "(the roster is empty)".to_string() } else { roster_ids.join(", ") }
        ));
    };
    // A roster id reaches argv, so it must pass the machine-name rule even when hand-edited. Why: #3071.
    if let Some(problem) = darkmux_types::profile_address::machine_name_problem(id) {
        return Err(format!(
            "roster id {id:?} is not a legal machine name and is not offered on panel \"{}\": {problem}\n",
            spec.id
        ));
    }
    if remote_on {
        return Err(format!(
            "options \"{name}\" and \"remote\" cannot be combined on panel \"{}\": pick one machine or every peer\n",
            spec.id
        ));
    }
    Ok(Some(id.clone()))
}

fn with_roster_choice(
    spec: &PanelSpec,
    argv: Vec<&'static str>,
    key: String,
    mut echo: std::collections::BTreeMap<String, String>,
    machine: Option<&str>,
) -> (Vec<String>, String, std::collections::BTreeMap<String, String>) {
    let mut argv: Vec<String> = argv.into_iter().map(String::from).collect();
    let (Some(id), Some(roster)) = (machine, spec.roster_opt) else { return (argv, key, echo) };
    match roster.flag {
        Some(flag) => argv.push(flag.to_string()),
        // After `--`, so no roster id reads as a flag. Why: #3071.
        None => argv.push(POSITIONAL_SEPARATOR.to_string()),
    }
    argv.push(id.to_string());
    let joiner = if key.contains('?') { '&' } else { '?' };
    echo.insert(ROSTER_MACHINE_OPT.to_string(), id.to_string());
    (argv, format!("{key}{joiner}{ROSTER_MACHINE_OPT}={id}"), echo)
}

fn duplicate_query_key(raw: &str) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    raw.split('&').filter(|pair| !pair.is_empty()).map(|pair| decode_query_component(pair.split('=').next().unwrap_or(""))).find(|key| !seen.insert(key.clone()))
}

fn decode_query_component(raw: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = match (bytes[i], bytes.get(i + 1).and_then(|b| hex(*b)), bytes.get(i + 2).and_then(|b| hex(*b))) {
            (b'%', Some(hi), Some(lo)) => Some(hi * 16 + lo),
            _ => None,
        };
        match (bytes[i], escaped) {
            (_, Some(byte)) => {
                out.push(byte);
                i += 2;
            }
            (b'+', None) => out.push(b' '),
            (b, None) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_cols(raw: &HashMap<String, String>) -> Option<u16> {
    raw.get("cols").and_then(|v| v.parse::<u16>().ok())
}

fn extract_opt_params(raw: &HashMap<String, String>) -> HashMap<String, String> {
    raw.iter().filter_map(|(k, v)| k.strip_prefix("opt.").map(|name| (name.to_string(), v.clone()))).collect()
}

/// `SystemTime`, not `Instant`: a cached body's `age_ms` must stay true across a host sleep. Why: #2479.
struct CacheEntry {
    body: PanelResponse,
    captured: SystemTime,
}

/// A backward clock jump reads as not fresh. Why: #2479.
fn cache_entry_is_fresh(captured: SystemTime, now: SystemTime, ttl: Duration) -> bool {
    now.duration_since(captured).map(|age| age <= ttl).unwrap_or(false)
}

/// A backward clock jump reports `u64::MAX`, never 0. Why: #2479.
fn cache_entry_age_ms_at(captured: SystemTime, now: SystemTime) -> u64 {
    now.duration_since(captured).map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)).unwrap_or(u64::MAX)
}

type FlightLock = Arc<tokio::sync::Mutex<()>>;

#[derive(Clone, Default)]
pub(crate) struct PanelState {
    /// Test-only: runs instead of the daemon's own binary.
    #[cfg(test)]
    child_exe: Option<std::path::PathBuf>,
    cache: Arc<tokio::sync::Mutex<HashMap<String, CacheEntry>>>,
    flights: Arc<tokio::sync::Mutex<HashMap<String, FlightLock>>>,
    /// Advances at admission, keyed by base id and audience. Why: #1919, #3157.
    /// Wall clock first, with an `Instant` anchor bounding a backward jump. Why: #2479.
    last_manual: Arc<tokio::sync::Mutex<HashMap<ManualKey, (SystemTime, Instant)>>>,
}

type ManualKey = (&'static str, Audience);

/// A remote caller is served redacted and has its own manual-floor window. Why: #3157.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Audience {
    /// This machine, or a caller holding the serve token.
    Local,
    Remote,
}

/// Renders snap to these, so one caller cannot start a render per column. Why: #3534.
const COLS_BUCKETS: &[u16] = &[36, 40, 44, 48, 52, 56, 64, 72, 80, 90, 100, 120, 140, 160, 180, 200];

fn bucket_cols(clamped: u16) -> u16 {
    COLS_BUCKETS.iter().copied().take_while(|b| *b <= clamped).last().unwrap_or(COLS_BUCKETS[0])
}

fn clamp_cols(cols: Option<u16>) -> u16 {
    // Floor 36: a 390px phone fits about 52 columns. Why: #1613.
    cols.unwrap_or(100).clamp(36, 200)
}

/// A timed-out run hands it to [`release_manual_run`], which returns only a claim still its own. Why: #3071.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManualClaim {
    audience: Audience,
    at: (SystemTime, Instant),
}

/// Checks and claims the floor under one lock, at admission. Why: #1919.
/// Takes only the base id, so cycling `opt.*` values cannot defeat the floor. Why: #1911.
async fn admit_manual_run(panels: &PanelState, id: &'static str, audience: Audience) -> Result<ManualClaim, (StatusCode, String)> {
    admit_manual_run_at(panels, id, audience, SystemTime::now()).await
}

/// `now` is injected so a test drives the real wrapper. Why: #2479.
async fn admit_manual_run_at(
    panels: &PanelState,
    id: &'static str,
    audience: Audience,
    now: SystemTime,
) -> Result<ManualClaim, (StatusCode, String)> {
    // The monotonic anchor is always the real clock; only the wall clock is injected. Why: #2479.
    let now_instant = Instant::now();
    let mut last = panels.last_manual.lock().await;
    if let Some(&(prev, prev_instant)) = last.get(&(id, audience)) {
        let monotonic_elapsed = now_instant.duration_since(prev_instant);
        if let Some(remaining) = manual_floor_wait(prev, now, monotonic_elapsed, MANUAL_MIN_INTERVAL) {
            let wait = remaining.as_secs() + 1;
            let since = now.duration_since(prev).unwrap_or(Duration::ZERO).max(monotonic_elapsed);
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "panel \"{id}\" is manual-run only and was started {}s ago: it probes \
                     the machine, so it is floored at {}s between runs. Retry-After: {wait}\n",
                    since.as_secs(),
                    MANUAL_MIN_INTERVAL.as_secs()
                ),
            ));
        }
    }
    let claim = ManualClaim { audience, at: (now, now_instant) };
    last.insert((id, audience), claim.at);
    Ok(claim)
}

/// Wall clock first, since macOS `Instant` stops during sleep. Why: #2479.
/// The larger of both gaps, so a backward wall-clock jump floors for at most `min_interval`.
fn manual_floor_wait(
    prev: SystemTime,
    now: SystemTime,
    monotonic_elapsed: Duration,
    min_interval: Duration,
) -> Option<Duration> {
    let by_wall = now.duration_since(prev).unwrap_or(Duration::ZERO);
    let since = by_wall.max(monotonic_elapsed);
    if since >= min_interval {
        None
    } else {
        Some(min_interval - since)
    }
}

/// The header is checked before the allowlist, so a drive-by never learns which ids exist. Why: #1602.
fn admit_panel_request(id: &str, headers: &axum::http::HeaderMap) -> Result<PanelSpec, (StatusCode, String)> {
    if !headers.contains_key(PANEL_HEADER) {
        return Err((
            StatusCode::FORBIDDEN,
            format!(
                "panel requests require the `{PANEL_HEADER}` header: it forces a CORS \
                 preflight so a foreign page cannot drive this endpoint from the \
                 operator's browser\n"
            ),
        ));
    }

    let Some(spec) = panel_spec(id) else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("unknown panel \"{id}\": panels are a fixed allowlist, not arbitrary commands\n"),
        ));
    };
    Ok(spec)
}

async fn resolve_selection(
    state: &AppState,
    spec: &PanelSpec,
    params: &HashMap<String, String>,
) -> Result<(Vec<String>, String, std::collections::BTreeMap<String, String>), (StatusCode, String)> {
    let bad = |msg: String| (StatusCode::BAD_REQUEST, msg);
    let mut requested = extract_opt_params(params);
    let machine = match (spec.roster_opt, requested.contains_key(ROSTER_MACHINE_OPT)) {
        (Some(_), true) => {
            let roster = crate::fleet_view::cached_view(state).await.map_err(|(code, msg)| (code, msg.to_string()))?.selector_names();
            let remote_on = requested.get("remote").is_some_and(|v| v == "on");
            resolve_roster_opt(spec, &mut requested, &roster, remote_on).map_err(bad)?
        }
        _ => None,
    };
    let resolved = resolve_opts(spec, &requested).map_err(bad)?;
    Ok(with_roster_choice(spec, compose_argv(spec, &resolved), variant_key(spec.id, &resolved), opts_map(&resolved), machine.as_deref()))
}

/// The one filter for a remote caller, stdout and stderr alike; whole tokens only, never a machine name. Why: #3071, #3157.
fn redact_for_remote(body: &mut PanelResponse, r: &Redaction, w: &Withheld, machine: Option<&str>) {
    let mut withheld = false;
    for text in [&mut body.ansi_text, &mut body.stderr_tail] {
        let shown = redact_panel_stdout(text, r, w);
        withheld |= shown != *text || shown.contains(panel_audience::WITHHELD);
        *text = shown;
    }
    body.withheld = if withheld {
        panel_audience::notice(&format!("darkmux {}", body.argv.join(" ")), machine)
    } else {
        String::new()
    };
}

const COLS_KEY_SEPARATOR: &str = "\u{0}cols=";

fn audience_key(key: &str, remote: bool, cols: u16) -> String {
    let audience = if remote { "\u{0}remote" } else { "" };
    format!("{key}{audience}{COLS_KEY_SEPARATOR}{cols}")
}

pub(crate) async fn panel_handler(
    Path(id): Path<String>,
    raw_query: axum::extract::RawQuery,
    params: Query<HashMap<String, String>>,
    peer: Option<axum::extract::ConnectInfo<std::net::SocketAddr>>,
    headers: axum::http::HeaderMap,
    State(state): State<AppState>,
) -> Result<axum::Json<PanelResponse>, (StatusCode, String)> {
    let remote = !crate::caller_is_local_or_holds_token(peer.map(|c| c.0), &headers);
    run_panel(&id, raw_query.0, params.0, remote, &headers, &state).await.map(axum::Json)
}

async fn redact_fresh_for_remote(body: &mut PanelResponse) -> Result<(), (StatusCode, String)> {
    let (r, w, machine) = tokio::task::spawn_blocking(|| {
        (Redaction::derive_cached(), crate::redaction::panel_withheld_cached(), darkmux_flow::resolve_machine_id())
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("redacting panel \"{}\": {e}\n", body.panel)))?;
    redact_for_remote(body, &r, &w, machine.as_deref());
    Ok(())
}

async fn run_panel(
    id: &str,
    raw_query: Option<String>,
    params: HashMap<String, String>,
    remote: bool,
    headers: &axum::http::HeaderMap,
    state: &AppState,
) -> Result<PanelResponse, (StatusCode, String)> {
    let spec = admit_panel_request(id, headers)?;
    // A repeated key is refused, never resolved last-wins. Why: #3071.
    if let Some(key) = raw_query.as_deref().and_then(duplicate_query_key) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("query key \"{key}\" appears more than once on panel \"{}\": send each key once\n", spec.id),
        ));
    }
    let id: &'static str = spec.id;

    let (final_argv, key, opts_echo) = resolve_selection(state, &spec, &params).await?;

    // Lenient on read, unlike `opt.*`: a wrong width is cosmetic, a wrong option is another command. Why: #1911.
    let cols = bucket_cols(clamp_cols(parse_cols(&params)));
    let key = audience_key(&key, remote, cols);

    let claim = match admit_run(state, &spec, remote, &key).await? {
        Admitted::Run(claim) => claim,
        Admitted::Answer(body) => return Ok(body),
    };

    if let Some(body) = cached_if_fresh(&state.panels, &key, spec.cache_ttl).await {
        return Ok(body);
    }

    let flight = {
        let mut flights = state.panels.flights.lock().await;
        flights.entry(key.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    };
    let _guard = flight.lock().await;
    if let Some(body) = cached_if_fresh(&state.panels, &key, spec.cache_ttl).await {
        return Ok(body);
    }

    // The daemon's own snapshot: a subprocess cannot reach its in-process cache. Why: #1914.
    // Best-effort: any failure skips the env var and the child reads Redis itself.
    let fleet_snapshot = if spec.needs_fleet_snapshot { prepare_fleet_snapshot(id).await } else { None };

    let started = Instant::now();
    let exe = child_exe(&state.panels).map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, format!("resolving current_exe: {e}\n"))
    })?;
    let cmd = panel_command(exe, &final_argv, cols, id, remote, fleet_snapshot.as_ref());

    let output = run_child(&state.panels, &spec, claim, cmd).await?;

    let gather_ms = started.elapsed().as_millis() as u64;
    let ansi_text = capped_stdout(&String::from_utf8_lossy(&output.stdout));
    let stderr_tail = stderr_tail(&String::from_utf8_lossy(&output.stderr));

    let body = PanelResponse {
        panel: id.to_string(),
        argv: final_argv.clone(),
        opts: opts_echo,
        captured_ts_ms: current_millis(),
        gather_ms,
        exit_code: output.status.code(),
        ansi_text,
        stderr_tail,
        withheld: String::new(),
        cols,
        cache_ttl_ms: spec.cache_ttl.as_millis() as u64,
        age_ms: 0,
        auto_refresh: spec.auto_refresh,
    };
    finish_run(state, &spec, remote, key, body).await
}

/// Redacted before it is cached, so a value rotated out inside the TTL never reaches a remote caller. Why: #3157.
async fn finish_run(
    state: &AppState,
    spec: &PanelSpec,
    remote: bool,
    key: String,
    mut body: PanelResponse,
) -> Result<PanelResponse, (StatusCode, String)> {
    if remote {
        redact_fresh_for_remote(&mut body).await?;
    }
    keep_panel_run(state, spec, remote, key, &body).await;
    Ok(body)
}

enum Admitted {
    Run(Option<ManualClaim>),
    Answer(PanelResponse),
}

/// A remote caller inside its window gets the last remote run, never a new probe. Why: #3157.
async fn admit_run(state: &AppState, spec: &PanelSpec, remote: bool, key: &str) -> Result<Admitted, (StatusCode, String)> {
    if spec.auto_refresh {
        return Ok(Admitted::Run(None));
    }
    let audience = if remote { Audience::Remote } else { Audience::Local };
    match admit_manual_run(&state.panels, spec.id, audience).await {
        Ok(claim) => Ok(Admitted::Run(Some(claim))),
        Err(refused) if remote => last_remote_run(&state.panels, key).await.map(Admitted::Answer).ok_or(refused),
        Err(refused) => Err(refused),
    }
}

async fn keep_panel_run(state: &AppState, spec: &PanelSpec, remote: bool, key: String, body: &PanelResponse) {
    if spec.cache_ttl.is_zero() && !remote {
        // No record here: admission claimed the window, and recording again would extend the floor. Why: #1919.
        return;
    }
    // Kept as the last remote run for [`last_remote_run`]; `cached_if_fresh` never serves it (TTL 0). Why: #3157.
    let mut cache = state.panels.cache.lock().await;
    let now = SystemTime::now();
    cache.retain(|_, e| cache_entry_is_fresh(e.captured, now, PANEL_CACHE_RETAIN));
    cache.insert(key, CacheEntry { body: body.clone(), captured: now });
}

fn panel_command(
    exe: std::path::PathBuf,
    final_argv: &[String],
    cols: u16,
    id: &'static str,
    remote: bool,
    fleet_snapshot: Option<&tempfile::NamedTempFile>,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(final_argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // NO_COLOR is removed for the child only: a panel is not the operator's terminal. Why: #1602.
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .env("COLUMNS", cols.to_string())
        // Opt-in: a verb may make its hints actionable in a panel; one that ignores it is unchanged. Why: #1911.
        .env("DARKMUX_PANEL", id)
        // Removed otherwise, so an inherited value never redacts this machine's own view. Why: #3157.
        .env_remove(panel_audience::AUDIENCE_ENV)
        .kill_on_drop(true);

    if remote {
        cmd.env(panel_audience::AUDIENCE_ENV, panel_audience::REMOTE);
    }
    if let Some(file) = fleet_snapshot {
        cmd.env(crate::FLEET_SNAPSHOT_ENV_VAR, file.path());
    }
    cmd
}

fn child_exe(panels: &PanelState) -> std::io::Result<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(exe) = &panels.child_exe {
        return Ok(exe.clone());
    }
    let _ = panels;
    std::env::current_exe()
}

async fn prepare_fleet_snapshot(id: &str) -> Option<tempfile::NamedTempFile> {
    match tokio::task::spawn_blocking(crate::fleet_flow_records).await {
        Ok(read) => match crate::write_fleet_snapshot_file(&read) {
            Ok(file) => Some(file),
            Err(e) => {
                eprintln!(
                    "darkmux serve: panel \"{id}\": could not write the fleet snapshot \
                     ({e}); the child will read Redis directly"
                );
                None
            }
        },
        Err(e) => {
            eprintln!(
                "darkmux serve: panel \"{id}\": fleet read task failed ({e}); the child \
                 will read Redis directly"
            );
            None
        }
    }
}

/// A timed-out manual run releases its floor: it got no result, and a retry is not a loop. Why: #3071.
async fn run_child(
    panels: &PanelState,
    spec: &PanelSpec,
    claim: Option<ManualClaim>,
    mut cmd: tokio::process::Command,
) -> Result<std::process::Output, (StatusCode, String)> {
    let id = spec.id;
    match tokio::time::timeout(spec.spawn_timeout, cmd.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err((StatusCode::INTERNAL_SERVER_ERROR, format!("spawning panel \"{id}\": {e}\n"))),
        Err(_) => {
            if let Some(claim) = claim {
                release_manual_run(panels, id, claim).await;
            }
            Err((
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "panel \"{id}\" is slow: it did not finish within {}s; try again{}\n",
                    spec.spawn_timeout.as_secs(),
                    if spec.auto_refresh { "" } else { "; this timeout did not use up the manual-run wait" }
                ),
            ))
        }
    }
}

/// Removes the entry only while it is still `claim`, so a later run's claim survives. Why: #3071.
async fn release_manual_run(panels: &PanelState, id: &'static str, claim: ManualClaim) {
    let mut last = panels.last_manual.lock().await;
    let key = (id, claim.audience);
    if last.get(&key) == Some(&claim.at) {
        last.remove(&key);
    }
}

/// Drops `[darkmux-liveness]` traces (#1311), then keeps error lines first. Why: #3071.
fn stderr_tail(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().filter(|l| !l.starts_with("[darkmux-liveness]")).collect();
    let is_error = |l: &str| {
        let l = l.trim_start().to_ascii_lowercase();
        // Rust prints `thread 'main' panicked at ...`, so the word is not a prefix.
        l.starts_with("error") || l.starts_with("fatal") || l.contains(" panicked at ")
    };
    let mut keep = vec![false; lines.len()];
    let mut budget = STDERR_TAIL_LINES;
    for (i, _) in lines.iter().enumerate().rev().filter(|(_, l)| is_error(l)).take(budget) {
        keep[i] = true;
        budget -= 1;
    }
    for i in (0..lines.len()).rev().filter(|i| !keep[*i]).take(budget).collect::<Vec<_>>() {
        keep[i] = true;
    }
    lines.iter().zip(&keep).filter(|(_, k)| **k).map(|(l, _)| *l).collect::<Vec<_>>().join("\n")
}

fn capped_stdout(stdout: &str) -> String {
    if stdout.len() <= PANEL_STDOUT_CAP_BYTES {
        return stdout.to_string();
    }
    let mut end = PANEL_STDOUT_CAP_BYTES;
    while !stdout.is_char_boundary(end) {
        end -= 1;
    }
    let cut = stdout[..end].rfind('\n').map_or(end, |i| i + 1);
    format!(
        "{}[output truncated: {} of {} bytes shown]\n",
        &stdout[..cut],
        cut,
        stdout.len()
    )
}

/// Any width when none matches: a remote caller is redacted, never refused. Why: #3534.
async fn last_remote_run(panels: &PanelState, key: &str) -> Option<PanelResponse> {
    let cache = panels.cache.lock().await;
    let any_width = key.rsplit_once(COLS_KEY_SEPARATOR).map_or(key, |(variant, _)| variant);
    let entry = cache.get(key).or_else(|| {
        cache
            .iter()
            .filter(|(k, _)| k.rsplit_once(COLS_KEY_SEPARATOR).is_some_and(|(variant, _)| variant == any_width))
            .map(|(_, e)| e)
            .max_by_key(|e| e.captured)
    })?;
    let mut body = entry.body.clone();
    body.age_ms = cache_entry_age_ms_at(entry.captured, SystemTime::now());
    Some(body)
}

/// `age_ms` is restamped so the client sees it got a cached copy. Why: #1286.
async fn cached_if_fresh(panels: &PanelState, key: &str, ttl: Duration) -> Option<PanelResponse> {
    if ttl.is_zero() {
        return None;
    }
    let cache = panels.cache.lock().await;
    let entry = cache.get(key)?;
    let now = SystemTime::now();
    if !cache_entry_is_fresh(entry.captured, now, ttl) {
        return None;
    }
    let mut body = entry.body.clone();
    body.age_ms = cache_entry_age_ms_at(entry.captured, now);
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_is_closed_and_argv_is_fixed() {
        assert!(panel_spec("mission-status").is_some());
        assert!(panel_spec("doctor").is_some());
        assert!(panel_spec("rm -rf /").is_none());
        assert!(panel_spec("mission status").is_none(), "argv-looking ids are not ids");
        assert!(panel_spec("").is_none());
    }

    #[test]
    fn every_listed_id_has_a_spec_and_reports_itself() {
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap_or_else(|| panic!("PANEL_IDS lists {id} with no spec"));
            assert_eq!(spec.id, *id, "a spec must report the id it was looked up by");
            assert!(!spec.argv.is_empty(), "{id} has empty argv");
        }
        // Growth is a doctrine decision: no model dispatch, no mutation, no open value space. Why: #1286, #1911.
        assert_eq!(PANEL_IDS.len(), 10, "allowlist growth is a doctrine decision, not a drive-by");
    }

    /// Why: #1914, #1711.
    #[test]
    fn only_these_ids_need_a_fleet_snapshot() {
        let needs_one: &[&str] = &["run-list", "mission-status"];
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            assert_eq!(
                spec.needs_fleet_snapshot,
                needs_one.contains(id),
                "{id}.needs_fleet_snapshot should be {} but was {}",
                needs_one.contains(id),
                spec.needs_fleet_snapshot
            );
        }
    }

    /// Why: #1911.
    #[test]
    fn no_panel_bakes_a_flag_into_its_base_argv() {
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            assert!(
                spec.argv.iter().all(|t| !t.starts_with('-')),
                "{id} bakes a flag into its argv: flags are opts, ids are verbs"
            );
        }
    }

    #[test]
    fn doctor_is_manual_only_and_uncached() {
        let d = panel_spec("doctor").unwrap();
        assert!(!d.auto_refresh, "doctor probes: auto-polling it is the observer joining the observed");
        assert!(d.cache_ttl.is_zero(), "an explicit doctor run must be a real run");
        for id in
            ["mission-status", "role-list", "machine-status", "machine-list", "config-list", "flow-status", "lab-fixture-list", "run-list"]
        {
            let s = panel_spec(id).unwrap();
            assert!(s.auto_refresh, "{id}");
            let want = if s.needs_fleet_snapshot { FLEET_PANEL_CACHE_TTL } else { PANEL_CACHE_TTL };
            assert_eq!(s.cache_ttl, want, "{id}");
        }
    }

    #[test]
    fn a_width_renders_at_the_widest_bucket_that_fits_it() {
        assert_eq!(bucket_cols(36), 36);
        assert_eq!(bucket_cols(43), 40);
        assert_eq!(bucket_cols(100), 100);
        assert_eq!(bucket_cols(164), 160);
        assert_eq!(bucket_cols(200), 200);
        for w in 36..=200u16 {
            assert!(bucket_cols(w) <= w && COLS_BUCKETS.contains(&bucket_cols(w)), "{w}");
        }
        assert!(COLS_BUCKETS.windows(2).all(|p| p[0] < p[1]), "ascending");
        assert_eq!((COLS_BUCKETS[0], *COLS_BUCKETS.last().unwrap()), (clamp_cols(Some(0)), clamp_cols(Some(u16::MAX))));
        assert!(COLS_BUCKETS.contains(&clamp_cols(None)), "the default width is a bucket");
    }

    #[test]
    fn cols_clamped_hard() {
        assert_eq!(clamp_cols(None), 100);
        assert_eq!(clamp_cols(Some(10)), 36);
        assert_eq!(clamp_cols(Some(5000)), 200);
        assert_eq!(clamp_cols(Some(120)), 120);
        // Why: #1613.
        assert_eq!(clamp_cols(Some(52)), 52, "a phone's width is not a floor violation");
        assert_eq!(clamp_cols(Some(46)), 46);
    }


    #[test]
    fn every_default_value_has_empty_argv() {
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            for opt in spec.opts {
                assert!(
                    opt.values[0].argv.is_empty(),
                    "{id}'s opt \"{}\" default value \"{}\" must carry empty argv",
                    opt.name,
                    opt.values[0].value
                );
                // Only the default may: an empty non-default spawns again for the same command line. Why: #1911.
                for v in &opt.values[1..] {
                    assert!(
                        !v.argv.is_empty(),
                        "{id}'s opt \"{}\" non-default value \"{}\" carries empty argv: only \
                         values[0] may, or it is a distinct selection that changes nothing",
                        opt.name,
                        v.value
                    );
                }
            }
        }
    }

    #[test]
    fn every_opt_value_argv_is_flag_shaped() {
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            for opt in spec.opts {
                for v in opt.values {
                    if v.argv.is_empty() {
                        continue;
                    }
                    assert!(
                        v.argv[0].starts_with('-'),
                        "{id}'s opt \"{}\" value \"{}\" has non-flag-shaped argv: {:?}",
                        opt.name,
                        v.value,
                        v.argv
                    );
                    // A flag plus at most one value: checking only `argv[0]` let a positional ride along.
                    assert!(
                        v.argv.len() <= 2,
                        "{id}'s opt \"{}\" value \"{}\" has more than a flag and its value: {:?}",
                        opt.name,
                        v.value,
                        v.argv
                    );
                    if let Some(tail) = v.argv.get(1) {
                        assert!(
                            !tail.starts_with('-'),
                            "{id}'s opt \"{}\" value \"{}\" packs a second flag into one fragment: {:?}",
                            opt.name,
                            v.value,
                            v.argv
                        );
                    }
                }
            }
        }
    }

    /// A roster `machine` opt is bounded by the roster, so it is not counted. Why: #1911, #2902.
    #[test]
    fn variant_cross_product_stays_bounded() {
        let mut total = 0usize;
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            let variants: usize = spec.opts.iter().map(|o| o.values.len()).product::<usize>().max(1);
            total += variants;
        }
        assert!(
            total <= 27,
            "variant cross-product grew to {total}: bumping the bound is a doctrine \
             decision (#1911), not a drive-by"
        );
    }


    #[test]
    fn resolve_opts_defaults_every_declared_opt_when_nothing_requested() {
        let spec = panel_spec("run-list").unwrap();
        let requested = HashMap::new();
        let resolved = resolve_opts(&spec, &requested).unwrap();
        assert_eq!(resolved.len(), 3, "one resolved entry per DECLARED opt, defaulted");
        assert_eq!(resolved[0].name, "kind");
        assert_eq!(resolved[0].value, "all");
        assert!(resolved[0].argv.is_empty());
        assert!(resolved[0].is_default);
        assert_eq!(resolved[1].name, "all");
        assert_eq!(resolved[1].value, "recent");
        assert!(resolved[1].argv.is_empty());
        assert!(resolved[1].is_default);
        assert_eq!(resolved[2].name, "usage");
        assert_eq!(resolved[2].value, "off");
        assert!(resolved[2].argv.is_empty());
        assert!(resolved[2].is_default);
    }

    #[test]
    fn resolve_opts_picks_the_named_value() {
        let spec = panel_spec("run-list").unwrap();
        let mut requested = HashMap::new();
        requested.insert("kind".to_string(), "lab".to_string());
        let resolved = resolve_opts(&spec, &requested).unwrap();
        assert_eq!(resolved[0].value, "lab");
        assert_eq!(resolved[0].argv, &["--kind", "lab"]);
        assert!(!resolved[0].is_default);
    }

    #[test]
    fn resolve_opts_rejects_an_unknown_name_naming_the_legal_set() {
        let spec = panel_spec("run-list").unwrap();
        let mut requested = HashMap::new();
        requested.insert("machine".to_string(), "studio".to_string());
        let err = resolve_opts(&spec, &requested).unwrap_err();
        assert!(err.contains("unknown option"), "{err}");
        assert!(err.contains("machine"), "{err}");
        assert!(err.contains("kind"), "must name the legal set: {err}");
        assert!(err.contains("all"), "must name the legal set: {err}");
    }

    #[test]
    fn resolve_opts_rejects_an_unknown_value_naming_the_legal_set() {
        let spec = panel_spec("run-list").unwrap();
        let mut requested = HashMap::new();
        requested.insert("kind".to_string(), "bogus".to_string());
        let err = resolve_opts(&spec, &requested).unwrap_err();
        assert!(err.contains("unknown value"), "{err}");
        assert!(err.contains("bogus"), "{err}");
        assert!(err.contains("all"), "must list every legal value: {err}");
        assert!(err.contains("mission"), "{err}");
        assert!(err.contains("dispatch"), "{err}");
        assert!(err.contains("lab"), "{err}");
    }

    #[test]
    fn resolve_opts_on_a_no_opts_panel_rejects_any_opt_name() {
        let spec = panel_spec("doctor").unwrap();
        let mut requested = HashMap::new();
        requested.insert("kind".to_string(), "mission".to_string());
        let err = resolve_opts(&spec, &requested).unwrap_err();
        assert!(err.contains("unknown option"), "{err}");
        assert!(err.contains("(none)"), "a no-opts panel's legal set is empty: {err}");
    }


    #[test]
    fn compose_argv_is_declaration_order_never_query_order() {
        let spec = panel_spec("run-list").unwrap();
        // `HashMap` order is random per process, so both permutations run.
        for pairs in [[("all", "all"), ("kind", "mission")], [("kind", "mission"), ("all", "all")]] {
            let mut requested = HashMap::new();
            for (k, v) in pairs {
                requested.insert(k.to_string(), v.to_string());
            }
            let resolved = resolve_opts(&spec, &requested).unwrap();
            let names: Vec<&str> = resolved.iter().map(|r| r.name).collect();
            let declared: Vec<&str> = spec.opts.iter().map(|o| o.name).collect();
            assert_eq!(names, declared, "resolved opts must be in DECLARATION order, not query order");
            let argv = compose_argv(&spec, &resolved);
            assert_eq!(
                argv,
                vec!["run", "list", "--kind", "mission", "--all"],
                "argv must follow declaration order (kind, then all), not query-string order: {argv:?}"
            );
        }
    }

    /// Why: #2902.
    #[test]
    fn run_list_declares_the_usage_toggle_as_its_last_opt() {
        let spec = panel_spec("run-list").unwrap();
        let usage = spec.opts.iter().find(|o| o.name == "usage").expect("run-list declares a usage opt");
        assert_eq!(usage.values.len(), 2);
        assert_eq!((usage.values[0].value, usage.values[0].argv), ("off", &[][..]));
        assert_eq!((usage.values[1].value, usage.values[1].argv), ("on", &["--usage"][..]));
        assert_eq!(spec.opts.last().map(|o| o.name), Some("usage"), "declared last, so argv order is kind, all, usage");
        let mut requested = HashMap::new();
        requested.insert("usage".to_string(), "on".to_string());
        requested.insert("all".to_string(), "all".to_string());
        let resolved = resolve_opts(&spec, &requested).unwrap();
        assert_eq!(compose_argv(&spec, &resolved), vec!["run", "list", "--all", "--usage"]);
        assert_eq!(variant_key(spec.id, &resolved), "run-list?all=all&usage=on");
        assert!(panel_spec("mission-status").unwrap().opts.iter().all(|o| o.name != "usage"));
    }


    #[test]
    fn variant_key_is_base_id_alone_when_everything_is_default() {
        let spec = panel_spec("run-list").unwrap();
        let resolved = resolve_opts(&spec, &HashMap::new()).unwrap();
        assert_eq!(variant_key(spec.id, &resolved), "run-list");
    }

    #[test]
    fn variant_key_matches_regardless_of_whether_the_default_was_explicit() {
        let spec = panel_spec("run-list").unwrap();
        let nothing = resolve_opts(&spec, &HashMap::new()).unwrap();
        let mut explicit = HashMap::new();
        explicit.insert("kind".to_string(), "all".to_string());
        explicit.insert("all".to_string(), "recent".to_string());
        let picked_default = resolve_opts(&spec, &explicit).unwrap();
        assert_eq!(
            variant_key(spec.id, &nothing),
            variant_key(spec.id, &picked_default),
            "no selection and explicitly picking the default must be ONE cache entry"
        );
    }

    #[test]
    fn variant_key_sorts_non_default_pairs_by_name() {
        let spec = panel_spec("run-list").unwrap();
        let mut requested = HashMap::new();
        requested.insert("all".to_string(), "all".to_string());
        requested.insert("kind".to_string(), "lab".to_string());
        let resolved = resolve_opts(&spec, &requested).unwrap();
        assert_eq!(variant_key(spec.id, &resolved), "run-list?all=all&kind=lab");
    }

    #[test]
    fn variant_key_differs_for_different_selections() {
        let spec = panel_spec("run-list").unwrap();
        let mut a = HashMap::new();
        a.insert("kind".to_string(), "mission".to_string());
        let mut b = HashMap::new();
        b.insert("kind".to_string(), "dispatch".to_string());
        let ra = resolve_opts(&spec, &a).unwrap();
        let rb = resolve_opts(&spec, &b).unwrap();
        assert_ne!(variant_key(spec.id, &ra), variant_key(spec.id, &rb));
    }


    #[test]
    fn opts_map_echoes_every_declared_opt_including_defaults() {
        let spec = panel_spec("run-list").unwrap();
        let resolved = resolve_opts(&spec, &HashMap::new()).unwrap();
        let map = opts_map(&resolved);
        let expected: std::collections::BTreeMap<String, String> =
            [("kind", "all"), ("all", "recent"), ("usage", "off")].map(|(k, v)| (k.to_string(), v.to_string())).into();
        assert_eq!(map, expected);
    }

    #[test]
    fn opts_map_is_empty_object_for_a_no_opts_panel() {
        let spec = panel_spec("doctor").unwrap();
        let resolved = resolve_opts(&spec, &HashMap::new()).unwrap();
        assert!(opts_map(&resolved).is_empty());
    }


    #[test]
    fn mission_status_all_is_not_a_panel() {
        assert!(
            panel_spec("mission-status-all").is_none(),
            "mission-status-all folded into mission-status's `all` opt (#1911) and its alias \
             is retired: it must not resolve at all"
        );
    }

    #[test]
    fn the_all_opt_composes_the_unlimited_argv_and_its_own_cache_key() {
        let spec = panel_spec("mission-status").unwrap();
        let requested: HashMap<String, String> = [("all".to_string(), "all".to_string())].into();
        let resolved = resolve_opts(&spec, &requested).unwrap();
        assert_eq!(compose_argv(&spec, &resolved), vec!["mission", "status", "--all"]);
        assert_eq!(variant_key(spec.id, &resolved), "mission-status?all=all");
    }


    /// Unreachable today; pinned because only legal combinations may become keys. Why: #1911.
    #[test]
    fn no_opt_name_or_value_contains_a_variant_key_separator() {
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            for opt in spec.opts {
                assert!(
                    !opt.name.contains(['?', '&', '=']),
                    "{id}'s opt name {:?} contains a variant-key separator",
                    opt.name
                );
                for v in opt.values {
                    assert!(
                        !v.value.contains(['?', '&', '=']),
                        "{id}'s opt \"{}\" value {:?} contains a variant-key separator: two \
                         different selections could canonicalize to one cache key",
                        opt.name,
                        v.value
                    );
                }
            }
        }
    }

    /// A spec declaring one without the other contradicts itself. Why: #1919.
    #[test]
    fn manual_is_spelled_the_same_way_by_both_fields() {
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            assert_eq!(
                spec.auto_refresh,
                !spec.cache_ttl.is_zero(),
                "{id} disagrees with itself about being manual: auto_refresh={}, ttl={:?}: the \
                 floor gate reads auto_refresh and the floor CLOCK reads the ttl, so a mismatch \
                 means the floor never fires",
                spec.auto_refresh,
                spec.cache_ttl
            );
        }
    }


    #[test]
    fn extract_opt_params_takes_only_the_opt_prefixed_params() {
        let mut raw = HashMap::new();
        raw.insert("cols".to_string(), "80".to_string());
        raw.insert("opt.kind".to_string(), "lab".to_string());
        raw.insert("kind".to_string(), "mission".to_string());
        let got = extract_opt_params(&raw);
        assert_eq!(got.len(), 1, "only `opt.`-prefixed params are options: {got:?}");
        assert_eq!(got.get("kind"), Some(&"lab".to_string()));
    }

    #[test]
    fn extract_opt_params_ignores_an_unprefixed_lookalike() {
        let mut raw = HashMap::new();
        raw.insert("kind".to_string(), "lab".to_string());
        assert!(extract_opt_params(&raw).is_empty());
    }

    #[test]
    fn extract_opt_params_keeps_an_empty_name_so_it_can_be_rejected() {
        let mut raw = HashMap::new();
        raw.insert("opt.".to_string(), "x".to_string());
        let got = extract_opt_params(&raw);
        assert_eq!(got.get(""), Some(&"x".to_string()), "an empty name must survive to be 400'd, not vanish");
    }

    /// Why: #1911.
    #[test]
    fn cols_is_lenient_on_read() {
        for bad in ["abc", "", "99999", "-1", "80.5"] {
            let mut raw = HashMap::new();
            raw.insert("cols".to_string(), bad.to_string());
            assert_eq!(parse_cols(&raw), None, "{bad:?} should fall back to the default width");
        }
        let mut good = HashMap::new();
        good.insert("cols".to_string(), "80".to_string());
        assert_eq!(parse_cols(&good), Some(80));
    }

    // Error paths only: a 200 spawns `current_exe()`, which under `cargo test` is the harness.

    async fn panel_get(uri: &str, with_header: bool) -> (StatusCode, String) {
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use tower::util::ServiceExt;
        let flows = tempfile::TempDir::new().unwrap();
        let app = crate::build_router_local(flows.path().to_path_buf());
        let mut req = Request::builder().uri(uri);
        if with_header {
            req = req.header(PANEL_HEADER, "1");
        }
        let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 65536).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn handler_rejects_an_unknown_opt_name_before_spawning() {
        let (status, body) = panel_get("/panel/run-list?opt.machine=studio", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("unknown option"), "{body}");
        assert!(body.contains("machine"), "{body}");
        assert!(body.contains("kind"), "must name the legal set: {body}");
    }

    #[tokio::test]
    async fn handler_validates_the_profile_list_machine_against_the_roster() {
        let (status, body) = panel_get("/panel/profile-list?opt.machine=no-such-machine-in-any-roster", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("unknown value") && body.contains("legal values"), "{body}");
        assert!(!body.contains("unknown option"), "machine is a declared opt of profile-list: {body}");
    }

    #[tokio::test]
    async fn handler_rejects_an_unknown_opt_value_before_spawning() {
        let (status, body) = panel_get("/panel/run-list?opt.kind=bogus", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("unknown value"), "{body}");
    }

    #[tokio::test]
    async fn handler_ignores_an_unprefixed_lookalike_param() {
        let (status, body) = panel_get("/panel/run-list?kind=bogus", true).await;
        assert_ne!(status, StatusCode::BAD_REQUEST, "a non-`opt.` param must not be read as an option: {body}");
    }

    #[tokio::test]
    async fn handler_rejects_an_illegal_opt_value() {
        let (status, body) = panel_get("/panel/mission-status?opt.all=bogus", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("unknown value"), "{body}");
    }

    #[tokio::test]
    async fn handler_answers_the_retired_mission_status_all_id_with_404() {
        let (status, _) = panel_get("/panel/mission-status-all", true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn handler_rejects_an_opt_on_a_panel_that_declares_none() {
        let (status, body) = panel_get("/panel/flow-status?opt.kind=lab", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("(none)"), "{body}");
    }

    #[tokio::test]
    async fn handler_still_refuses_an_unknown_id_and_a_missing_header() {
        let (status, _) = panel_get("/panel/not-a-panel", true).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the allowlist still closes over ids");
        let (status, _) = panel_get("/panel/run-list", false).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "the CORS-preflight header gate still applies");
    }


    /// Why: #1919.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn admit_manual_run_admits_exactly_one_of_five_concurrent_racers() {
        let panels = PanelState::default();
        let admitted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let p = panels.clone();
            let a = admitted.clone();
            handles.push(tokio::spawn(async move {
                if admit_manual_run(&p, "doctor", Audience::Local).await.is_ok() {
                    a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(
            admitted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the floor admitted more than one concurrent racer: check and claim are not atomic, \
             so N browser tabs produce N real doctor probes (#1919)"
        );
    }

    /// Why: #1919.
    #[tokio::test]
    async fn panel_handler_returns_429_when_the_floor_is_already_claimed() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::util::ServiceExt;
        let flows = tempfile::TempDir::new().unwrap();
        let app = crate::build_router_local(flows.path().to_path_buf());
        // Reaching the state directly is the only way in without spawning.
        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/panel/doctor")
                    .header(PANEL_HEADER, "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(first.status(), StatusCode::TOO_MANY_REQUESTS, "first call must not be floored");

        let second = app
            .oneshot(
                Request::builder()
                    .uri("/panel/doctor")
                    .header(PANEL_HEADER, "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            second.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "the second immediate request must be floored: if this passes with the call site \
             disabled, nothing pins that the floor runs at all (#1919)"
        );
    }

    #[tokio::test]
    async fn manual_floor_is_open_before_any_run_is_recorded() {
        let panels = PanelState::default();
        assert!(admit_manual_run(&panels, "doctor", Audience::Local).await.is_ok());
    }

    #[tokio::test]
    async fn manual_floor_fires_on_the_second_call_within_the_window() {
        let panels = PanelState::default();
        panels.last_manual.lock().await.insert(("doctor", Audience::Local), (SystemTime::now(), Instant::now()));
        let err = admit_manual_run(&panels, "doctor", Audience::Local).await.unwrap_err();
        assert_eq!(err.0, StatusCode::TOO_MANY_REQUESTS);
        assert!(err.1.contains("floored"), "{}", err.1);
    }

    #[tokio::test]
    async fn manual_floor_is_independent_per_base_id() {
        let panels = PanelState::default();
        panels.last_manual.lock().await.insert(("doctor", Audience::Local), (SystemTime::now(), Instant::now()));
        assert!(admit_manual_run(&panels, "some-other-manual-panel", Audience::Local).await.is_ok());
    }

    /// Why: #2479.
    #[tokio::test]
    async fn admit_manual_run_at_opens_the_floor_through_the_real_call_site_after_the_window() {
        let panels = PanelState::default();
        let prev = SystemTime::now();
        panels.last_manual.lock().await.insert(("doctor", Audience::Local), (prev, Instant::now()));
        assert!(
            admit_manual_run_at(&panels, "doctor", Audience::Local, prev + Duration::from_secs(1)).await.is_err(),
            "sanity: 1s after the previous run must still be floored"
        );

        panels.last_manual.lock().await.insert(("doctor", Audience::Local), (prev, Instant::now()));
        let well_past_the_window = prev + MANUAL_MIN_INTERVAL + Duration::from_secs(5);
        assert!(
            admit_manual_run_at(&panels, "doctor", Audience::Local, well_past_the_window).await.is_ok(),
            "the floor must open once MANUAL_MIN_INTERVAL of real elapsed time has passed, \
             through the actual admission path a real request takes: an argument swap in the \
             manual_floor_wait call site would floor this forever"
        );
    }

    /// Why: #1911.
    #[tokio::test]
    async fn manual_floor_stays_floored_across_repeated_checks_on_one_base_id() {
        let panels = PanelState::default();
        panels.last_manual.lock().await.insert(("doctor", Audience::Local), (SystemTime::now(), Instant::now()));
        for _ in 0..3 {
            let err = admit_manual_run(&panels, "doctor", Audience::Local).await.unwrap_err();
            assert_eq!(
                err.0,
                StatusCode::TOO_MANY_REQUESTS,
                "repeated checks against the SAME base id must stay floored: there is no \
                 variant key in scope that could reset it"
            );
        }
    }


    #[test]
    fn manual_floor_wait_boundary_is_exact() {
        let prev = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let min_interval = Duration::from_secs(30);

        let just_short = prev + Duration::from_secs(29);
        assert_eq!(
            manual_floor_wait(prev, just_short, Duration::ZERO, min_interval),
            Some(Duration::from_secs(1)),
            "1s short of the window must still report exactly 1s remaining"
        );

        let exactly_at = prev + Duration::from_secs(30);
        assert_eq!(
            manual_floor_wait(prev, exactly_at, Duration::ZERO, min_interval),
            None,
            "a gap exactly equal to min_interval must admit: the check is >=, not >"
        );
    }

    /// Why: #2479.
    #[test]
    fn manual_floor_wait_a_multi_hour_gap_is_never_floored() {
        let prev = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000);
        let four_hours_later = prev + Duration::from_secs(4 * 60 * 60);
        assert_eq!(
            manual_floor_wait(prev, four_hours_later, Duration::ZERO, Duration::from_secs(30)),
            None,
            "a 4-hour real-time gap must admit outright, not report a remaining wait: the \
             defect this fix closes is exactly a deadline that stays 'in the future' across a \
             gap the operator's own clock has long since cleared"
        );
    }

    #[test]
    fn manual_floor_wait_still_floors_within_the_window() {
        let prev = SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000);
        let ten_seconds_later = prev + Duration::from_secs(10);
        assert_eq!(
            manual_floor_wait(prev, ten_seconds_later, Duration::ZERO, Duration::from_secs(30)),
            Some(Duration::from_secs(20)),
            "10s into a 30s window must report 20s remaining"
        );
    }

    #[test]
    fn manual_floor_wait_backward_clock_jump_stays_floored() {
        let prev = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000);
        let now = prev - Duration::from_secs(5);
        assert_eq!(
            manual_floor_wait(prev, now, Duration::ZERO, Duration::from_secs(30)),
            Some(Duration::from_secs(30)),
            "an unmeasurable (backward) gap, with no monotonic evidence of real elapsed time, \
             must fail closed at the full interval, not open"
        );
    }

    /// Why: #2479.
    #[test]
    fn manual_floor_wait_monotonic_side_opens_the_floor_despite_a_backward_wall_clock_jump() {
        let prev = SystemTime::UNIX_EPOCH + Duration::from_secs(5_000_000);
        let now = prev - Duration::from_secs(3600); // an hour-back NTP step
        let min_interval = Duration::from_secs(30);
        // 35 REAL (monotonic) seconds have genuinely passed since
        // admission, despite the wall clock claiming otherwise.
        let monotonic_elapsed = Duration::from_secs(35);
        assert_eq!(
            manual_floor_wait(prev, now, monotonic_elapsed, min_interval),
            None,
            "35 real monotonic seconds since admission must open a 30s floor, even though the \
             wall clock: having just jumped an hour backward: reads as no time having passed \
             at all"
        );
    }

    #[test]
    fn manual_floor_wait_monotonic_side_still_floors_before_its_own_window_closes() {
        let prev = SystemTime::UNIX_EPOCH + Duration::from_secs(6_000_000);
        let now = prev - Duration::from_secs(3600);
        let min_interval = Duration::from_secs(30);
        let monotonic_elapsed = Duration::from_secs(20);
        assert_eq!(
            manual_floor_wait(prev, now, monotonic_elapsed, min_interval),
            Some(Duration::from_secs(10)),
            "20 real monotonic seconds into a 30s window must report 10s remaining, computed \
             from the monotonic side since the wall-clock side reads zero"
        );
    }


    #[test]
    fn cache_entry_is_fresh_within_ttl() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(7_000_000);
        let now = captured + Duration::from_millis(500);
        assert!(cache_entry_is_fresh(captured, now, PANEL_CACHE_TTL));
    }

    #[test]
    fn cache_entry_is_stale_after_ttl_of_pure_awake_time() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(7_000_000);
        let now = captured + Duration::from_secs(10); // PANEL_CACHE_TTL is 3s
        assert!(!cache_entry_is_fresh(captured, now, PANEL_CACHE_TTL));
    }

    /// Why: #2479.
    #[test]
    fn cache_entry_is_stale_after_a_simulated_multi_hour_sleep_gap() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(7_000_000);
        let now = captured + Duration::from_secs(4 * 3600);
        assert!(!cache_entry_is_fresh(captured, now, PANEL_CACHE_TTL));
    }

    #[test]
    fn cache_entry_backward_clock_jump_is_treated_as_not_fresh() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(7_000_000);
        let now = captured - Duration::from_secs(60);
        assert!(
            !cache_entry_is_fresh(captured, now, PANEL_CACHE_TTL),
            "a clock that just stepped backward must not also be trusted to vouch for the cache"
        );
    }

    #[test]
    fn cache_entry_age_ms_reports_the_real_wall_clock_gap() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(7_000_000);
        let now = captured + Duration::from_secs(4 * 3600);
        assert_eq!(cache_entry_age_ms_at(captured, now), 4 * 3600 * 1000);
    }

    #[test]
    fn cache_entry_age_ms_fails_loud_not_falsely_fresh_on_backward_jump() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(7_000_000);
        let now = captured - Duration::from_secs(60);
        assert_eq!(cache_entry_age_ms_at(captured, now), u64::MAX);
    }


    fn roster() -> Vec<String> {
        vec!["studio".to_string(), "mini".to_string()]
    }

    fn req(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn profile_list_is_a_read_panel_over_the_profile_verb() {
        let spec = panel_spec("profile-list").unwrap();
        assert_eq!(spec.argv, &["profile", "list"]);
        assert_eq!(spec.roster_opt, Some(ROSTER_AS_FLAG));
        assert!(!spec.needs_fleet_snapshot);
        let others = PANEL_IDS.iter().filter(|id| !matches!(**id, "profile-list" | "machine-status"));
        assert!(others.into_iter().all(|id| panel_spec(id).unwrap().roster_opt.is_none()), "only these two panels take a machine");
    }

    #[test]
    fn a_roster_machine_becomes_the_roster_own_spelling_in_argv_key_and_echo() {
        let spec = panel_spec("profile-list").unwrap();
        let mut requested = req(&[("machine", "STUDIO")]);
        let machine = resolve_roster_opt(&spec, &mut requested, &roster(), false).unwrap();
        assert_eq!(machine.as_deref(), Some("studio"), "the roster's spelling, not the client's bytes");
        let resolved = resolve_opts(&spec, &requested).unwrap();
        let (argv, key, echo) =
            with_roster_choice(&spec, compose_argv(&spec, &resolved), variant_key(spec.id, &resolved), opts_map(&resolved), machine.as_deref());
        assert_eq!(argv, vec!["profile", "list", "--machine", "studio"]);
        assert_eq!(key, "profile-list?machine=studio");
        assert_eq!(echo.get("machine").map(String::as_str), Some("studio"));
    }

    #[test]
    fn no_machine_is_the_local_list_with_the_plain_key() {
        let spec = panel_spec("profile-list").unwrap();
        for raw in [req(&[]), req(&[("machine", "")])] {
            let mut requested = raw;
            let machine = resolve_roster_opt(&spec, &mut requested, &roster(), false).unwrap();
            assert_eq!(machine, None);
            let resolved = resolve_opts(&spec, &requested).unwrap();
            let (argv, key, echo) =
                with_roster_choice(&spec, compose_argv(&spec, &resolved), variant_key(spec.id, &resolved), opts_map(&resolved), None);
            assert_eq!((argv, key.as_str()), (vec!["profile".to_string(), "list".to_string()], "profile-list"));
            assert!(!echo.contains_key("machine"));
        }
    }

    #[test]
    fn a_machine_that_is_not_in_the_roster_is_refused_naming_the_roster() {
        let spec = panel_spec("profile-list").unwrap();
        for bad in ["nowhere", "studio --remote", "../studio", "studio&remote=on"] {
            let err = resolve_roster_opt(&spec, &mut req(&[("machine", bad)]), &roster(), false).unwrap_err();
            assert!(err.contains("legal values: studio, mini"), "{bad}: {err}");
        }
        let empty = resolve_roster_opt(&spec, &mut req(&[("machine", "studio")]), &[], false).unwrap_err();
        assert!(empty.contains("the roster is empty"), "{empty}");
    }

    #[test]
    fn this_machines_own_name_is_a_legal_machine_though_the_roster_does_not_list_it() {
        use crate::fleet_view::{gather_view, tests as fv, FLEET_VIEW_CACHE_TTL};
        let spec = panel_spec("profile-list").unwrap();
        let s = fv::scripted(fv::identity("laptop", None, Some("nLAPTOP")), vec![fv::entry("studio")]);
        let names = gather_view(&s, FLEET_VIEW_CACHE_TTL).selector_names();
        let machine = resolve_roster_opt(&spec, &mut req(&[("machine", "LAPTOP")]), &names, false).unwrap();
        assert_eq!(machine.as_deref(), Some("laptop"), "the roster's own spelling of this machine");
        assert!(resolve_roster_opt(&spec, &mut req(&[("machine", "studio")]), &names, false).is_ok());
    }

    #[test]
    fn a_machine_and_remote_together_are_refused() {
        let spec = panel_spec("profile-list").unwrap();
        let err = resolve_roster_opt(&spec, &mut req(&[("machine", "studio")]), &roster(), true).unwrap_err();
        assert!(err.contains("cannot be combined"), "{err}");
    }

    #[test]
    fn remote_is_a_static_toggle_and_machine_is_unknown_to_every_other_panel() {
        let spec = panel_spec("profile-list").unwrap();
        let resolved = resolve_opts(&spec, &req(&[("remote", "on")])).unwrap();
        assert_eq!(compose_argv(&spec, &resolved), vec!["profile", "list", "--remote"]);
        assert_eq!(variant_key(spec.id, &resolved), "profile-list?remote=on");
        // A panel with no roster opt leaves `machine` for `resolve_opts` to refuse.
        let run = panel_spec("run-list").unwrap();
        let mut requested = req(&[("machine", "studio")]);
        assert_eq!(resolve_roster_opt(&run, &mut requested, &roster(), false), Ok(None));
        assert!(resolve_opts(&run, &requested).unwrap_err().contains("unknown option \"machine\""));
    }


    #[test]
    fn machine_list_is_a_read_panel_over_the_fleet_view() {
        let spec = panel_spec("machine-list").unwrap();
        assert_eq!(spec.argv, &["machine", "list"]);
        assert!(spec.opts.is_empty() && spec.roster_opt.is_none());
        assert!(!spec.needs_fleet_snapshot);
    }

    #[test]
    fn a_machine_status_roster_machine_is_its_positional_id() {
        let spec = panel_spec("machine-status").unwrap();
        assert_eq!(spec.roster_opt, Some(ROSTER_AS_POSITIONAL));
        let mut requested = req(&[("machine", "STUDIO")]);
        let machine = resolve_roster_opt(&spec, &mut requested, &roster(), false).unwrap();
        let resolved = resolve_opts(&spec, &requested).unwrap();
        let (argv, key, echo) = with_roster_choice(
            &spec,
            compose_argv(&spec, &resolved),
            variant_key(spec.id, &resolved),
            opts_map(&resolved),
            machine.as_deref(),
        );
        assert_eq!(argv, vec!["machine", "status", "--", "studio"]);
        assert_eq!(key, "machine-status?machine=studio");
        assert_eq!(echo.get("machine").map(String::as_str), Some("studio"));
        let err = resolve_roster_opt(&spec, &mut req(&[("machine", "nowhere")]), &roster(), false).unwrap_err();
        assert!(err.contains("legal values: studio, mini"), "{err}");
    }

    #[tokio::test]
    async fn handler_validates_the_machine_status_machine_against_the_roster() {
        let (status, body) = panel_get("/panel/machine-status?opt.machine=no-such-machine-in-any-roster", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("unknown value") && body.contains("legal values"), "{body}");
    }


    #[test]
    fn fleet_reading_panels_cache_longer_than_one_cold_spawn() {
        assert!(FLEET_PANEL_CACHE_TTL > Duration::from_secs(5), "TTL under one cold spawn re-spawns on every poll");
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            if spec.needs_fleet_snapshot {
                assert_eq!(spec.cache_ttl, FLEET_PANEL_CACHE_TTL, "{id}");
            }
        }
    }

    #[test]
    fn doctor_gets_more_spawn_time_than_the_fast_verbs() {
        assert_eq!(panel_spec("doctor").unwrap().spawn_timeout, DOCTOR_SPAWN_TIMEOUT);
        assert!(DOCTOR_SPAWN_TIMEOUT >= Duration::from_secs(21), "doctor measures 7s with black-holed peers");
        for id in PANEL_IDS.iter().filter(|id| **id != "doctor") {
            assert_eq!(panel_spec(id).unwrap().spawn_timeout, PANEL_SPAWN_TIMEOUT, "{id}");
        }
    }

    fn sleeping_child() -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30").kill_on_drop(true);
        cmd
    }

    #[tokio::test]
    async fn a_timed_out_manual_spawn_is_slow_not_wedged_and_releases_the_floor() {
        let panels = PanelState::default();
        let mut spec = panel_spec("doctor").unwrap();
        spec.spawn_timeout = Duration::from_millis(50);
        let claim = admit_manual_run(&panels, spec.id, Audience::Local).await.unwrap();
        let (status, body) = run_child(&panels, &spec, Some(claim), sleeping_child()).await.unwrap_err();
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(body.contains("slow"), "{body}");
        assert!(!body.contains("wedged"), "{body}");
        admit_manual_run(&panels, spec.id, Audience::Local).await.expect("the timeout must give the manual-run window back");
    }

    #[tokio::test]
    async fn a_timed_out_auto_panel_is_slow_too() {
        let panels = PanelState::default();
        let mut spec = panel_spec("role-list").unwrap();
        spec.spawn_timeout = Duration::from_millis(50);
        let (status, body) = run_child(&panels, &spec, None, sleeping_child()).await.unwrap_err();
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(body.contains("slow") && !body.contains("manual-run wait"), "{body}");
    }

    #[tokio::test]
    async fn a_finished_manual_spawn_still_holds_the_floor() {
        let panels = PanelState::default();
        let spec = panel_spec("doctor").unwrap();
        let claim = admit_manual_run(&panels, spec.id, Audience::Local).await.unwrap();
        let mut ok = tokio::process::Command::new("true");
        ok.kill_on_drop(true);
        run_child(&panels, &spec, Some(claim), ok).await.unwrap();
        assert_eq!(admit_manual_run(&panels, spec.id, Audience::Local).await.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn a_repeated_query_key_is_found_even_when_encoded_differently() {
        assert_eq!(duplicate_query_key("cols=80&opt.kind=lab&opt.kind=all"), Some("opt.kind".into()));
        assert_eq!(duplicate_query_key("opt.all=all&opt%2Eall=recent"), Some("opt.all".into()));
        assert_eq!(duplicate_query_key("cols=80&opt.kind=lab&opt.all=all"), None);
        assert_eq!(duplicate_query_key(""), None);
        // The same VALUE twice is still a repeated key.
        assert_eq!(duplicate_query_key("cols=80&cols=80"), Some("cols".into()));
    }

    #[tokio::test]
    async fn handler_refuses_a_repeated_query_key_naming_it() {
        let (status, body) = panel_get("/panel/run-list?opt.kind=lab&opt.kind=all", true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("\"opt.kind\"") && body.contains("more than once"), "{body}");
    }

    #[test]
    fn stderr_tail_drops_liveness_lines_and_keeps_the_real_error() {
        let mut raw = String::from("error: the roster is unreadable\n");
        for i in 0..20 {
            raw.push_str(&format!("[darkmux-liveness] T +{i}ms phase pid=1 case=c\n"));
        }
        let tail = stderr_tail(&raw);
        assert_eq!(tail, "error: the roster is unreadable");
    }

    #[test]
    fn stderr_tail_prefers_error_lines_over_later_noise() {
        let mut raw = String::from("error: first\n");
        for i in 0..30 {
            raw.push_str(&format!("note {i}\n"));
        }
        let tail = stderr_tail(&raw);
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), STDERR_TAIL_LINES);
        assert_eq!(lines[0], "error: first", "the error survives and keeps its place: {tail}");
        assert_eq!(*lines.last().unwrap(), "note 29");
    }

    #[test]
    fn stdout_is_capped_at_a_line_with_a_visible_note() {
        let line = "x".repeat(99) + "\n";
        let big = line.repeat(PANEL_STDOUT_CAP_BYTES / 100 + 50);
        let out = capped_stdout(&big);
        assert!(out.len() < big.len());
        assert!(out.contains("[output truncated:"), "{}", &out[out.len().saturating_sub(80)..]);
        assert!(out.starts_with(&line));
        assert_eq!(capped_stdout("small\n"), "small\n");
    }

    #[test]
    fn a_flag_shaped_roster_id_is_refused() {
        for spec_id in ["profile-list", "machine-status"] {
            let spec = panel_spec(spec_id).unwrap();
            let err = resolve_roster_opt(&spec, &mut req(&[("machine", "--all")]), &["--all".to_string()], false).unwrap_err();
            assert!(err.contains("not a legal machine name"), "{spec_id}: {err}");
        }
    }

    #[test]
    fn a_positional_roster_id_follows_a_separator_and_a_flag_id_follows_its_flag() {
        let argv_of = |id: &str| {
            let spec = panel_spec(id).unwrap();
            let mut requested = req(&[("machine", "studio")]);
            let machine = resolve_roster_opt(&spec, &mut requested, &roster(), false).unwrap();
            let resolved = resolve_opts(&spec, &requested).unwrap();
            with_roster_choice(&spec, compose_argv(&spec, &resolved), variant_key(spec.id, &resolved), opts_map(&resolved), machine.as_deref()).0
        };
        assert_eq!(argv_of("machine-status"), ["machine", "status", "--", "studio"]);
        assert_eq!(argv_of("profile-list"), ["profile", "list", "--machine", "studio"]);
    }

    /// Asked of `with_roster_choice` itself, so the rule has one owner.
    fn argv_before_id(spec: &PanelSpec) -> Vec<String> {
        let (argv, _, _) = with_roster_choice(spec, spec.argv.to_vec(), spec.id.to_string(), Default::default(), Some("ID"));
        argv[spec.argv.len()..argv.len() - 1].to_vec()
    }

    #[test]
    fn panel_table_matches_the_generated_fixture() {
        let table: Vec<serde_json::Value> = PANEL_IDS
            .iter()
            .map(|id| {
                let s = panel_spec(id).unwrap();
                serde_json::json!({
                    "id": s.id,
                    "argv": s.argv,
                    "auto_refresh": s.auto_refresh,
                    "opts": s.opts.iter().map(|o| serde_json::json!({
                        "name": o.name,
                        "values": o.values.iter().map(|v| serde_json::json!({"value": v.value, "argv": v.argv})).collect::<Vec<_>>(),
                    })).collect::<Vec<_>>(),
                    "roster_opt": s.roster_opt.map(|r| serde_json::json!({
                        "name": r.name,
                        "flag": r.flag,
                        "argv_before_id": argv_before_id(&s),
                    })),
                })
            })
            .collect();
        let rendered = serde_json::to_string_pretty(&table).unwrap() + "\n";
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../ui/src/lenses/console/panel-table.generated.json");
        if std::env::var_os("DARKMUX_REGENERATE_FIXTURES").is_some() {
            std::fs::write(&path, &rendered).expect("writing the panel table fixture");
            return;
        }
        let on_disk = std::fs::read_to_string(&path)
            .expect("panel-table.generated.json is missing: regenerate with DARKMUX_REGENERATE_FIXTURES=1");
        assert_eq!(
            rendered, on_disk,
            "the panel table changed: regenerate with `DARKMUX_REGENERATE_FIXTURES=1 cargo nextest run -p \
             darkmux-serve panel_table`, then update ui/src/lenses/console/panels.ts to match"
        );
    }


    fn probe_body() -> PanelResponse {
        PanelResponse {
            panel: "machine-status".into(),
            argv: vec!["machine".into(), "status".into()],
            opts: Default::default(),
            captured_ts_ms: 0,
            gather_ms: 1,
            exit_code: Some(1),
            ansi_text: "\x1b[2mregistry:\x1b[0m \x1b[2m/Users/tester/.darkmux/fleet.json\x1b[0m\nfixture: \x1b[2m/Users/tester/fx/a\x1b[0m\n\x1b[1mpeerone\x1b[0m at \x1b[2mpeerone.tailnet.example:8765\x1b[0m\n".into(),
            withheld: String::new(),
            stderr_tail: "the roster address for peerone (`peerone.tailnet.example:8765`) does not resolve\nwarning: env var X (/Users/tester/notebook) is ignored".into(),
            cols: 100,
            cache_ttl_ms: 3000,
            age_ms: 0,
            auto_refresh: true,
        }
    }

    fn redaction() -> Redaction {
        Redaction::from_parts(
            &[("peerone", "peerone.tailnet.example:8765"), ("ten", "10.1.2.3")],
            &[],
            Some("/Users/tester".into()),
            None,
        )
    }

    fn remote_view(body: &mut PanelResponse, r: &Redaction) {
        redact_for_remote(body, r, &Withheld::default(), Some("studio"));
    }

    /// Why: #3157.
    #[test]
    fn a_remote_caller_reads_stderr_redacted_with_no_roster_address_or_home_path() {
        let mut body = probe_body();
        let w = Withheld::from_values(["/opt/fake/bin/lms".to_string()]);
        body.stderr_tail.push_str("\nerror: `/opt/fake/bin/lms` was not found");
        redact_for_remote(&mut body, &redaction(), &w, Some("studio"));
        let all = format!("{}{}", body.ansi_text, body.stderr_tail);
        assert!(!all.contains("tailnet.example") && !all.contains("/Users/") && !all.contains("/opt/fake"), "{all}");
        assert!(body.ansi_text.contains("at \x1b[2m(address hidden)\x1b[0m"), "{}", body.ansi_text);
        assert!(body.ansi_text.contains("\x1b[2m~/.darkmux/fleet.json\x1b[0m"), "{}", body.ansi_text);
        assert_eq!(
            body.stderr_tail,
            "the roster address for peerone (`(address hidden)`) does not resolve\nwarning: env var X (~/notebook) is ignored\n\
             error: `(shown on this machine only)` was not found",
            "stderr is shown redacted"
        );
        assert_eq!(body.withheld, panel_audience::notice("darkmux machine status", Some("studio")));
    }

    #[test]
    fn a_remote_caller_is_told_nothing_when_nothing_was_withheld() {
        let mut body = probe_body();
        body.stderr_tail.clear();
        body.ansi_text = "role list\nanalyst coder\n".into();
        remote_view(&mut body, &redaction());
        assert_eq!((body.stderr_tail.as_str(), body.withheld.as_str()), ("", ""));
    }

    #[test]
    fn a_configured_location_is_withheld_and_the_notice_says_so() {
        let w = Withheld::from_values(["/opt/fake/bin/lms".to_string(), "https://myres.example.com/v1".into()]);
        let mut body = probe_body();
        body.stderr_tail.clear();
        body.ansi_text = "lms at \x1b[2m/opt/fake/bin/lms\x1b[0m; endpoint https://myres.example.com/v1\n".into();
        redact_for_remote(&mut body, &redaction(), &w, Some("studio"));
        assert_eq!(
            body.ansi_text,
            "lms at \x1b[2m(shown on this machine only)\x1b[0m; endpoint (shown on this machine only)\n"
        );
        assert!(!body.withheld.is_empty());
        let mut body = probe_body();
        body.stderr_tail.clear();
        body.ansi_text = "\"busy_policy\": \"(shown on this machine only)\"\n".into();
        redact_for_remote(&mut body, &redaction(), &Withheld::default(), Some("studio"));
        assert!(!body.withheld.is_empty(), "the verb's own remote form earns the notice");
    }

    #[test]
    fn the_redaction_set_is_derived_from_the_roster_addresses_and_their_hosts() {
        let r = Redaction::from_parts(
            &[("a", "Peer.Example:8765"), ("b", "[fd7a::1]:8765"), ("c", "10.0.0.4"), ("d", "")],
            &[],
            Some("/".into()),
            None,
        );
        for want in ["Peer.Example:8765", "Peer.Example", "[fd7a::1]:8765", "fd7a::1", "10.0.0.4"] {
            assert!(r.addresses().contains(&want), "{want} in {:?}", r.addresses());
        }
        assert!(r.addresses().windows(2).all(|w| w[0].len() >= w[1].len()), "longest first");
        assert!(r.dirs().is_empty(), "a bare / is not a home to rewrite");
    }

    fn body_with(text: &str) -> PanelResponse {
        let mut b = probe_body();
        b.ansi_text = text.to_string();
        b.stderr_tail.clear();
        b
    }

    fn filtered(r: &Redaction, text: &str) -> String {
        let mut b = body_with(text);
        remote_view(&mut b, r);
        b.ansi_text
    }

    #[test]
    fn short_hostnames_do_not_corrupt_ordinary_output() {
        let r = Redaction::from_parts(
            &[("mac", "mac"), ("ana", "ana"), ("mini", "mini"), ("studio", "studio")],
            &[],
            Some("/Users/kain".into()),
            None,
        );
        let text = "darkmux machine list\nmacos aarch64\nanalyst bail-with-explanation\nmini studio ana mac\n";
        assert_eq!(filtered(&r, text), text);
    }

    #[test]
    fn a_short_address_is_hidden_only_as_a_whole_token() {
        let r = Redaction::from_parts(&[("peerone", "mac.local"), ("peertwo", "ana.local")], &[], None, None);
        assert_eq!(
            filtered(&r, "mac.local is up; macos aarch64; analyst; lmstudio-community/mac.local-x ana.local, (mac.local)"),
            "(address hidden) is up; macos aarch64; analyst; lmstudio-community/mac.local-x (address hidden), ((address hidden))"
        );
    }

    #[test]
    fn a_host_that_equals_a_roster_id_is_public_but_its_port_form_is_not() {
        let r = Redaction::from_parts(&[("studio", "studio:8765")], &[], None, None);
        assert_eq!(filtered(&r, "studio at studio:8765"), "studio at (address hidden)");
        let r = Redaction::from_parts(&[("peerone", "boxa.tailnet.example:8765")], &["boxa.tailnet.example".to_string()], None, None);
        assert_eq!(filtered(&r, "boxa.tailnet.example"), "boxa.tailnet.example");
    }

    #[test]
    fn a_model_key_that_contains_a_host_as_a_substring_survives() {
        let r = Redaction::from_parts(&[("peerone", "studio.example"), ("peertwo", "studio")], &[], None, None);
        assert_eq!(
            filtered(&r, "lmstudio-community/qwen3-4b studio.example lmstudio:1234 lmstudio.example studio:1234"),
            "lmstudio-community/qwen3-4b (address hidden) lmstudio:1234 lmstudio.example (address hidden):1234"
        );
    }

    #[test]
    fn a_bare_roster_host_is_hidden_only_where_it_addresses() {
        let r = Redaction::from_parts(&[("peerone", "studio:8765")], &[], None, None);
        assert_eq!(filtered(&r, "LM Studio: the Studio is busy"), "LM Studio: the Studio is busy");
        assert_eq!(
            filtered(&r, "at studio:8765 and http://studio/x and studio:9000 and me@studio"),
            "at (address hidden) and http://(address hidden)/x and (address hidden):9000 and me@(address hidden)"
        );
    }

    #[test]
    fn the_home_rewrite_respects_path_boundaries_and_covers_darkmux_home() {
        let r = Redaction::from_parts(&[], &[], Some("/srv/kain".into()), Some("/Volumes/x/dm".into()));
        assert_eq!(
            filtered(&r, "/srv/kain/a /srv/kainx/b /Volumes/x/dm/c /Volumes/x/dmz"),
            "~/a /srv/kainx/b $DARKMUX_HOME/c /Volumes/x/dmz"
        );
        // Another account's home reads `~` whoever it is.
        assert_eq!(filtered(&r, "/Users/kainx/b"), "~/b");
        // A DARKMUX_HOME inside HOME is covered by the HOME rewrite.
        let r = Redaction::from_parts(&[], &[], Some("/srv/kain".into()), Some("/srv/kain/.darkmux".into()));
        assert_eq!(filtered(&r, "/srv/kain/.darkmux/x"), "~/.darkmux/x");
    }

    fn app_state() -> AppState {
        AppState {
            flows_dir: std::path::PathBuf::new(),
            sse_open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            lab_dir: None,
            panels: PanelState::default(),
            fleet: crate::fleet_view::FleetContext::hermetic(),
            live_ingest: None,
        }
    }

    /// A remote caller's form is spawned from a child printing raw output, so the daemon's filter is under test.
    async fn served_to(peer: &str, host: &str) -> PanelResponse {
        let dir = tempfile::tempdir().unwrap();
        let roster = dir.path().join("fleet.json");
        std::fs::write(
            &roster,
            r#"{"version":"2","machines":{"peerone":{"id":"peerone","address":"peerone.tailnet.example:8765","added_unix_ms":1}}}"#,
        )
        .unwrap();
        let probe = probe_body();
        let (out, err, child) = (dir.path().join("out"), dir.path().join("err"), dir.path().join("child.sh"));
        std::fs::write(&out, &probe.ansi_text).unwrap();
        std::fs::write(&err, &probe.stderr_tail).unwrap();
        std::fs::write(&child, format!("#!/bin/sh\ncat '{}'\ncat '{}' >&2\n", out.display(), err.display())).unwrap();
        std::fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // The first exec of a fresh executable is scanned: run it outside the spawn bound. Why: #2976.
        let _ = std::process::Command::new(&child).output();
        let (prev_fleet, prev_home) = (std::env::var("DARKMUX_FLEET_FILE").ok(), std::env::var("HOME").ok());
        std::env::set_var("DARKMUX_FLEET_FILE", &roster);
        std::env::set_var("HOME", "/Users/tester");
        let mut state = app_state();
        state.panels.child_exe = Some(child);
        state.panels.cache.lock().await.insert(audience_key("role-list", false, clamp_cols(None)), CacheEntry { body: probe, captured: SystemTime::now() });
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(PANEL_HEADER, "1".parse().unwrap());
        headers.insert("host", host.parse().unwrap());
        let out = panel_handler(
            Path("role-list".to_string()),
            axum::extract::RawQuery(None),
            Query(HashMap::new()),
            Some(axum::extract::ConnectInfo(crate::local_peer::operator(peer.parse().unwrap()))),
            headers,
            State(state),
        )
        .await;
        for (k, v) in [("DARKMUX_FLEET_FILE", prev_fleet), ("HOME", prev_home)] {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        out.unwrap().0
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_handler_filters_a_remote_caller_and_leaves_this_machine_alone() {
        darkmux_types::run_in_own_process!();
        let remote = served_to("100.64.1.2:50000", "localhost:8765").await;
        let all = format!("{}{}", remote.ansi_text, remote.stderr_tail);
        assert!(!all.contains("tailnet.example") && !all.contains("/Users/"), "{all}");
        assert!(remote.stderr_tail.contains("does not resolve"), "stderr is shown redacted: {}", remote.stderr_tail);
        assert!(!remote.withheld.is_empty());

        let local = served_to("127.0.0.1:50000", "localhost:8765").await;
        let want = probe_body();
        assert_eq!(local.ansi_text, want.ansi_text);
        assert_eq!(local.stderr_tail, want.stderr_tail);
    }

    #[test]
    fn stderr_tail_keeps_a_rust_panic_line() {
        let mut raw = String::from("thread 'main' panicked at src/x.rs:1:1:\nboom\n");
        for i in 0..30 {
            raw.push_str(&format!("note {i}\n"));
        }
        let tail = stderr_tail(&raw);
        assert!(tail.lines().next().unwrap().contains("panicked at"), "{tail}");
    }

    #[test]
    fn doctor_times_out_inside_the_manual_floor() {
        assert!(DOCTOR_SPAWN_TIMEOUT < MANUAL_MIN_INTERVAL);
    }

    #[tokio::test]
    async fn a_timeout_does_not_erase_a_later_runs_claim() {
        let panels = PanelState::default();
        let mut spec = panel_spec("doctor").unwrap();
        spec.spawn_timeout = Duration::from_millis(50);
        let first = admit_manual_run_at(&panels, "doctor", Audience::Local, SystemTime::now() - Duration::from_secs(120)).await.unwrap();
        // A second run is admitted (the first's window long open) and claims the floor.
        let second = admit_manual_run(&panels, "doctor", Audience::Local).await.unwrap();
        assert_ne!(first, second);
        // The first run now times out: it must not release the second's claim.
        run_child(&panels, &spec, Some(first), sleeping_child()).await.unwrap_err();
        assert_eq!(admit_manual_run(&panels, "doctor", Audience::Local).await.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn one_state_serves_a_remote_caller_then_this_machine_unredacted() {
        let dir = tempfile::tempdir().unwrap();
        let roster = dir.path().join("fleet.json");
        // The child prints a line naming the roster's address.
        let child = dir.path().join("child.sh");
        std::fs::write(&child, "#!/bin/sh\necho \"peer at example-host.example:8765 role list [$DARKMUX_PANEL_AUDIENCE]\"\n").unwrap();
        std::fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // The first exec of a fresh executable is scanned: run it outside the spawn bound. Why: #2976.
        let _ = std::process::Command::new(&child).output();
        std::fs::write(
            &roster,
            r#"{"version":"2","machines":{"peerone":{"id":"peerone","address":"example-host.example:8765","added_unix_ms":1}}}"#,
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLEET_FILE").ok();
        std::env::set_var("DARKMUX_FLEET_FILE", &roster);
        let mut state = app_state();
        state.panels.child_exe = Some(child);
        let serve = |peer: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(PANEL_HEADER, "1".parse().unwrap());
            headers.insert("host", "localhost:8765".parse().unwrap());
            panel_handler(
                Path("role-list".to_string()),
                axum::extract::RawQuery(None),
                Query(HashMap::new()),
                Some(axum::extract::ConnectInfo(crate::local_peer::operator(peer.parse().unwrap()))),
                headers,
                State(state.clone()),
            )
        };
        let remote = serve("100.64.1.2:50000").await.unwrap().0;
        let local = serve("127.0.0.1:50000").await.unwrap().0;
        match prev {
            Some(v) => std::env::set_var("DARKMUX_FLEET_FILE", v),
            None => std::env::remove_var("DARKMUX_FLEET_FILE"),
        }
        assert_eq!(remote.ansi_text.trim(), "peer at (address hidden) role list [remote]");
        assert_eq!(
            local.ansi_text.trim(),
            "peer at example-host.example:8765 role list []",
            "this machine's form is cached apart from the remote one, and unfiltered"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_panel_is_cached_per_width() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child.sh");
        std::fs::write(&child, "#!/bin/sh\necho \"width $COLUMNS\"\n").unwrap();
        std::fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // The first exec of a fresh executable is scanned: run it outside the spawn bound. Why: #2976.
        let _ = std::process::Command::new(&child).output();
        let mut state = app_state();
        state.panels.child_exe = Some(child);
        let serve = |cols: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(PANEL_HEADER, "1".parse().unwrap());
            headers.insert("host", "localhost:8765".parse().unwrap());
            let params: HashMap<String, String> = [("cols".to_string(), cols.to_string())].into_iter().collect();
            panel_handler(
                Path("role-list".to_string()),
                axum::extract::RawQuery(Some(format!("cols={cols}"))),
                Query(params),
                Some(axum::extract::ConnectInfo(crate::local_peer::operator("127.0.0.1:50000".parse().unwrap()))),
                headers,
                State(state.clone()),
            )
        };
        let narrow = serve("40").await.unwrap().0;
        let wide = serve("160").await.unwrap().0;
        let narrow_again = serve("40").await.unwrap().0;
        assert_eq!((narrow.cols, narrow.ansi_text.trim()), (40, "width 40"));
        assert_eq!((wide.cols, wide.ansi_text.trim()), (160, "width 160"), "a wider caller gets its own render");
        assert_eq!(narrow_again.ansi_text.trim(), "width 40", "callers at one width share the entry");
    }

    async fn serve_at(state: &AppState, id: &str, peer: &str, cols: u16) -> Result<PanelResponse, (StatusCode, String)> {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(PANEL_HEADER, "1".parse().unwrap());
        headers.insert("host", "localhost:8765".parse().unwrap());
        let params: HashMap<String, String> = [("cols".to_string(), cols.to_string())].into_iter().collect();
        panel_handler(
            Path(id.to_string()),
            axum::extract::RawQuery(Some(format!("cols={cols}"))),
            Query(params),
            Some(axum::extract::ConnectInfo(crate::local_peer::operator(peer.parse().unwrap()))),
            headers,
            State(state.clone()),
        )
        .await
        .map(|j| j.0)
    }

    fn counting_child(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let runs = dir.join("runs.log");
        let child = dir.join("child.sh");
        std::fs::write(&child, format!("#!/bin/sh\necho run >> '{}'\necho \"width $COLUMNS [$DARKMUX_PANEL_AUDIENCE]\"\n", runs.display())).unwrap();
        std::fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // The first exec of a fresh executable is scanned: run it outside the spawn bound. Why: #2976.
        let _ = std::process::Command::new(&child).output();
        let _ = std::fs::remove_file(&runs);
        (child, runs)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_remote_caller_at_another_width_inside_the_floor_reads_the_last_remote_run() {
        let dir = tempfile::tempdir().unwrap();
        let (child, runs) = counting_child(dir.path());
        let mut state = app_state();
        state.panels.child_exe = Some(child);
        let first = serve_at(&state, "doctor", "100.64.1.2:50000", 40).await.expect("a remote caller runs doctor");
        // Another panel's newer remote run is never the fallback.
        let mut stranger = probe_body();
        stranger.ansi_text = "another panel".into();
        state.panels.cache.lock().await.insert(audience_key("role-list", true, 160), CacheEntry { body: stranger, captured: SystemTime::now() });
        let other = serve_at(&state, "doctor", "100.64.9.9:50000", 160).await.expect("a remote caller at another width is answered");
        assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1, "no new probe inside the floor");
        assert_eq!((other.cols, other.ansi_text), (first.cols, first.ansi_text), "it reads the last remote run, at that run's width");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_caller_sweeping_every_width_starts_one_render_per_width_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let (child, runs) = counting_child(dir.path());
        let mut state = app_state();
        state.panels.child_exe = Some(child);
        for cols in 36..=200u16 {
            let body = serve_at(&state, "role-list", "100.64.1.2:50000", cols).await.unwrap();
            assert!(body.cols <= cols, "rendered {} for a caller that asked for {cols}", body.cols);
            assert_eq!(body.ansi_text.trim(), format!("width {} [remote]", body.cols));
        }
        let spawned = std::fs::read_to_string(&runs).unwrap().lines().count();
        assert!(spawned <= COLS_BUCKETS.len(), "{spawned} renders for one sweep");
        assert!(state.panels.cache.lock().await.len() <= COLS_BUCKETS.len());
    }

    #[tokio::test]
    async fn keeping_a_run_drops_entries_past_the_retention() {
        for id in PANEL_IDS {
            let spec = panel_spec(id).unwrap();
            assert!(spec.cache_ttl <= PANEL_CACHE_RETAIN, "{id}: its TTL outlives the retention");
        }
        assert!(MANUAL_MIN_INTERVAL <= PANEL_CACHE_RETAIN);
        let state = app_state();
        let spec = panel_spec("role-list").unwrap();
        let old = SystemTime::now() - PANEL_CACHE_RETAIN - Duration::from_secs(1);
        let young = SystemTime::now() - Duration::from_secs(1);
        {
            let mut cache = state.panels.cache.lock().await;
            cache.insert("old".into(), CacheEntry { body: probe_body(), captured: old });
            cache.insert("young".into(), CacheEntry { body: probe_body(), captured: young });
        }
        keep_panel_run(&state, &spec, false, "new".into(), &probe_body()).await;
        let cache = state.panels.cache.lock().await;
        let mut keys: Vec<&String> = cache.keys().collect();
        keys.sort();
        assert_eq!(keys, ["new", "young"]);
    }

    /// Why: #3157.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_remote_caller_cannot_floor_this_machines_doctor_or_probe_on_demand() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs.log");
        let child = dir.path().join("child.sh");
        std::fs::write(&child, format!("#!/bin/sh\necho run >> '{}'\necho \"doctor [$DARKMUX_PANEL_AUDIENCE]\"\n", runs.display())).unwrap();
        std::fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // The first exec of a fresh executable is scanned: run it outside the spawn bound. Why: #2976.
        let _ = std::process::Command::new(&child).output();
        std::fs::remove_file(&runs).unwrap();
        let mut state = app_state();
        state.panels.child_exe = Some(child.clone());
        let serve = |peer: &'static str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(PANEL_HEADER, "1".parse().unwrap());
            headers.insert("host", "localhost:8765".parse().unwrap());
            panel_handler(
                Path("doctor".to_string()),
                axum::extract::RawQuery(None),
                Query(HashMap::new()),
                Some(axum::extract::ConnectInfo(crate::local_peer::operator(peer.parse().unwrap()))),
                headers,
                State(state.clone()),
            )
        };
        let spawned = || std::fs::read_to_string(&runs).map(|t| t.lines().count()).unwrap_or(0);
        let remote = serve("100.64.1.2:50000").await.expect("a remote caller runs doctor").0;
        assert!(remote.ansi_text.contains("doctor [remote]"), "{}", remote.ansi_text);
        let local = serve("127.0.0.1:50000").await;
        assert!(local.is_ok(), "a remote run must not floor this machine's doctor: {:?}", local.err());
        assert!(local.unwrap().0.ansi_text.contains("doctor []"));
        assert_eq!(spawned(), 2);
        let again = serve("100.64.9.9:50000").await.expect("a remote caller inside the window is answered").0;
        assert_eq!(spawned(), 2, "a remote caller inside the window does not start a probe");
        assert_eq!(again.ansi_text, remote.ansi_text, "it reads the last remote run");
        let (code, _) = serve("127.0.0.1:50000").await.expect_err("this machine's own floor still holds");
        assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    }

    /// Why: #3157.
    #[tokio::test]
    #[serial_test::serial]
    async fn every_panel_serves_a_remote_caller_its_redacted_form_and_this_machine_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let roster = dir.path().join("fleet.json");
        std::fs::write(
            &roster,
            r#"{"version":"2","machines":{"peerone":{"id":"peerone","address":"example-host.example:8765","added_unix_ms":1}}}"#,
        )
        .unwrap();
        // The child names the audience it was asked to render for, a roster
        // address, and writes a diagnostic to stderr.
        let child = dir.path().join("child.sh");
        std::fs::write(
            &child,
            "#!/bin/sh\necho \"audience=[$DARKMUX_PANEL_AUDIENCE] peer at example-host.example:8765\"\necho 'warning: something local' >&2\n",
        )
        .unwrap();
        std::fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // The first exec of a fresh executable is scanned: run it outside the spawn bound. Why: #2976.
        let _ = std::process::Command::new(&child).output();
        let saved: Vec<(&str, Option<String>)> =
            ["DARKMUX_FLEET_FILE", "DARKMUX_MACHINE_ID", panel_audience::AUDIENCE_ENV].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        std::env::set_var("DARKMUX_FLEET_FILE", &roster);
        std::env::set_var("DARKMUX_MACHINE_ID", "studio");
        // A daemon started from a shell that happened to export the audience
        // variable must still serve this machine in full.
        std::env::set_var(panel_audience::AUDIENCE_ENV, panel_audience::REMOTE);
        let serve = |id: &'static str, peer: &'static str| {
            let mut state = app_state();
            state.panels.child_exe = Some(child.clone());
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(PANEL_HEADER, "1".parse().unwrap());
            headers.insert("host", "localhost:8765".parse().unwrap());
            panel_handler(
                Path(id.to_string()),
                axum::extract::RawQuery(None),
                Query(HashMap::new()),
                Some(axum::extract::ConnectInfo(crate::local_peer::operator(peer.parse().unwrap()))),
                headers,
                State(state),
            )
        };
        let mut failures = Vec::new();
        for id in PANEL_IDS {
            let remote = match serve(id, "100.64.1.2:50000").await {
                Ok(b) => serde_json::to_value(&b.0).unwrap(),
                Err((code, msg)) => {
                    failures.push(format!("{id}: a remote caller was refused {code}: {msg}"));
                    continue;
                }
            };
            let text = remote["ansi_text"].as_str().unwrap_or_default();
            if !text.contains("audience=[remote]") {
                failures.push(format!("{id}: the child was not asked for its remote form: {text}"));
            }
            if text.contains("example-host") {
                failures.push(format!("{id}: a roster address reached a remote caller: {text}"));
            }
            if remote["stderr_tail"] != "warning: something local" {
                failures.push(format!("{id}: a remote caller did not read stderr (redacted): {}", remote["stderr_tail"]));
            }
            let notice = remote["withheld"].as_str().unwrap_or_default();
            let command = format!("darkmux {}", panel_spec(id).unwrap().argv.join(" "));
            if !(notice.contains("shown on this machine only") && notice.contains(&command) && notice.contains("studio")) {
                failures.push(format!("{id}: no notice naming `{command}` and the machine: {notice:?}"));
            }
            let local = serde_json::to_value(&serve(id, "127.0.0.1:50000").await.unwrap().0).unwrap();
            let text = local["ansi_text"].as_str().unwrap_or_default();
            if !text.contains("audience=[] peer at example-host.example:8765") {
                failures.push(format!("{id}: this machine did not get the full output: {text}"));
            }
            if local["stderr_tail"] != "warning: something local" || local["withheld"].as_str().unwrap_or_default() != "" {
                failures.push(format!("{id}: this machine lost its stderr or was told something was withheld: {local}"));
            }
        }
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Why: #3157.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_remote_caller_never_reads_a_location_rotated_inside_the_cache_ttl() {
        darkmux_types::run_in_own_process!();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dm");
        std::fs::create_dir_all(&root).unwrap();
        let profiles = |url: &str| {
            std::fs::write(
                root.join("profiles.json"),
                format!(r#"{{"profiles":{{}},"endpoints":{{"hosted":{{"url":"{url}","auth":{{"type":"bearer","key_env":"FAKE_KEY_VAR"}}}}}}}}"#),
            )
            .unwrap()
        };
        profiles("https://old-fake-endpoint.example.com/v1");
        // The child prints what `profile list` printed before the rotation.
        let out = dir.path().join("out.txt");
        std::fs::write(&out, "hosted: unmanaged @ old-fake-endpoint.example.com\n").unwrap();
        let child = dir.path().join("child.sh");
        std::fs::write(&child, format!("#!/bin/sh\ncat '{}'\n", out.display())).unwrap();
        std::fs::set_permissions(&child, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // The first exec of a fresh executable is scanned: run it outside the spawn bound. Why: #2976.
        let _ = std::process::Command::new(&child).output();
        let keys = ["DARKMUX_HOME", "HOME", "DARKMUX_FLEET_FILE", "DARKMUX_PROFILES", "DARKMUX_REDIS_URL"];
        let saved: Vec<(&str, Option<String>)> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        std::env::set_var("DARKMUX_HOME", &root);
        std::env::set_var("HOME", dir.path().join("home"));
        std::env::set_var("DARKMUX_FLEET_FILE", root.join("fleet.json"));
        std::env::remove_var("DARKMUX_PROFILES");
        std::env::remove_var("DARKMUX_REDIS_URL");
        let mut state = app_state();
        state.panels.child_exe = Some(child);
        let serve = || {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(PANEL_HEADER, "1".parse().unwrap());
            headers.insert("host", "localhost:8765".parse().unwrap());
            panel_handler(
                Path("profile-list".to_string()),
                axum::extract::RawQuery(None),
                Query(HashMap::new()),
                Some(axum::extract::ConnectInfo("100.64.1.2:50000".parse().unwrap())),
                headers,
                State(state.clone()),
            )
        };
        let first = serve().await.map(|b| b.0.ansi_text);
        profiles("https://rotated-fake-endpoint.example.com/v1");
        let second = serve().await.map(|b| (b.0.ansi_text, b.0.age_ms));
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let first = first.unwrap();
        assert!(!first.contains("old-fake-endpoint"), "{first}");
        let (second, age_ms) = second.unwrap();
        assert!(age_ms > 0 || second == first, "the second request is the cached body: {second}");
        assert!(!second.contains("old-fake-endpoint"), "a rotated location leaked from the cache: {second}");
    }


    fn real_redaction() -> Redaction {
        Redaction::from_parts(
            &[("studio", "studio.tailnet.example:8765"), ("mini", "100.64.1.2"), ("macbox", "mac.local")],
            &[],
            Some("/Users/kain".into()),
            Some("/Users/kainx/dm".into()),
        )
    }

    /// The SGR's final `m` is a word letter, so the escape must be a token boundary.
    #[test]
    fn an_address_or_path_next_to_a_color_code_is_still_redacted() {
        let r = real_redaction();
        for (input, want) in [
            ("roster: \x1b[2m/Users/kain/.darkmux/fleet.json", "roster: \x1b[2m~/.darkmux/fleet.json"),
            ("\x1b[2mstudio.tailnet.example\x1b[0m", "\x1b[2m(address hidden)\x1b[0m"),
            ("\x1b[0mstudio.tailnet.example:8765", "\x1b[0m(address hidden)"),
            ("\x1b[2m100.64.1.2", "\x1b[2m(address hidden)"),
            ("\x1b[1mmac.local", "\x1b[1m(address hidden)"),
            ("\x1b[38;5;208m/Users/kain\x1b[39m", "\x1b[38;5;208m~\x1b[39m"),
        ] {
            assert_eq!(filtered(&r, input), want, "{input:?}");
        }
    }

    #[test]
    fn a_trailing_dot_does_not_protect_an_address_or_a_path() {
        let r = real_redaction();
        for (input, want) in [
            ("is studio.tailnet.example.", "is (address hidden)."),
            ("at 100.64.1.2.", "at (address hidden)."),
            ("in /Users/kain.", "in ~."),
            ("(100.64.1.2), mac.local.\n", "((address hidden)), (address hidden).\n"),
        ] {
            assert_eq!(filtered(&r, input), want, "{input:?}");
        }
        // A dot followed by a word character still continues the name.
        assert_eq!(filtered(&r, "100.64.1.2.5 mac.local.example"), "100.64.1.2.5 mac.local.example");
    }

    #[test]
    fn an_osc8_link_to_a_hidden_target_loses_its_target_and_keeps_its_label() {
        let r = real_redaction();
        let file = "\x1b]8;;file:///Users/kain/.darkmux/fleet.json\x1b\\fleet.json\x1b]8;;\x1b\\";
        assert_eq!(filtered(&r, file), "\x1b]8;;\x1b\\fleet.json\x1b]8;;\x1b\\");
        let url = "\x1b]8;id=1;http://studio.tailnet.example:8765/#lens=runs\x07label\x1b]8;;\x07";
        assert_eq!(filtered(&r, url), "\x1b]8;;\x1b\\label\x1b]8;;\x1b\\");
        // A link that names nothing private is left alone (the board's own links).
        let own = "\x1b]8;;/#mission=m-1\x1b\\m-1\x1b]8;;\x1b\\";
        assert_eq!(filtered(&r, own), own);
        // A hidden address in the LABEL is redacted as plain text.
        assert_eq!(
            filtered(&r, "\x1b]8;;/x\x1b\\studio.tailnet.example\x1b]8;;\x1b\\"),
            "\x1b]8;;/x\x1b\\(address hidden)\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn darkmux_home_is_trimmed_and_nested_at_a_path_boundary() {
        // `/Users/kainx/dm` is not inside `/Users/kain`, so it is its own rewrite.
        let r = real_redaction();
        assert_eq!(filtered(&r, "/Users/kainx/dm/cfg /Users/kain/a"), "$DARKMUX_HOME/cfg ~/a");
        // A trailing slash on either directory does not stop the match.
        let r = Redaction::from_parts(&[], &[], Some("/Users/kain/".into()), Some("/Volumes/x/dm/".into()));
        assert_eq!(filtered(&r, "/Users/kain/a /Volumes/x/dm/b"), "~/a $DARKMUX_HOME/b");
        // Inside HOME at a boundary: covered by the HOME rewrite.
        let r = Redaction::from_parts(&[], &[], Some("/Users/kain".into()), Some("/Users/kain/dm/".into()));
        assert_eq!(filtered(&r, "/Users/kain/dm/x"), "~/dm/x");
    }

    #[test]
    fn the_earlier_over_redaction_fixtures_still_hold_with_colors() {
        let r = Redaction::from_parts(&[("peerone", "mac"), ("peertwo", "studio")], &[], Some("/Users/kain".into()), None);
        let text = "\x1b[1mdarkmux machine list\x1b[0m\nmacos aarch64 analyst lmstudio-community/x\n";
        assert_eq!(filtered(&r, text), text);
    }


    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_redacted_in_its_canonical_form_too() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap().join("real");
        std::fs::create_dir_all(real.join("fx")).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (link, real) = (link.to_string_lossy().to_string(), real.to_string_lossy().to_string());
        assert_ne!(link, real);
        // As DARKMUX_HOME (outside HOME) ...
        let r = Redaction::from_parts(&[], &[], Some("/Users/kain".into()), Some(link.clone()));
        assert_eq!(filtered(&r, &format!("{link}/a {real}/fx")), "$DARKMUX_HOME/a $DARKMUX_HOME/fx");
        // ... and as HOME.
        let r = Redaction::from_parts(&[], &[], Some(format!("{link}/")), None);
        assert_eq!(filtered(&r, &format!("{link}/a {real}/fx")), "~/a ~/fx");
    }

    #[cfg(unix)]
    #[test]
    fn a_canonical_darkmux_home_inside_home_is_not_listed_twice() {
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(home.join("dm")).unwrap();
        let (h, dm) = (home.to_string_lossy().to_string(), home.join("dm").to_string_lossy().to_string());
        let r = Redaction::from_parts(&[], &[], Some(h.clone()), Some(dm.clone()));
        assert_eq!(filtered(&r, &format!("{dm}/x")), "~/dm/x");
        assert!(r.dirs().iter().all(|(_, label)| *label == "~"), "{:?}", r.dirs());
        // A sibling that merely shares the prefix is not inside it.
        std::fs::create_dir_all(format!("{h}x/dm")).ok();
        let r = Redaction::from_parts(&[], &[], Some(h.clone()), Some(format!("{h}x/dm")));
        assert_eq!(filtered(&r, &format!("{h}x/dm/y")), "$DARKMUX_HOME/y");
        std::fs::remove_dir_all(format!("{h}x")).ok();
    }


    #[test]
    fn only_sgr_and_osc8_survive_for_a_remote_caller() {
        let r = real_redaction();
        for (input, want) in [
            // Non-8 OSC (window title, cwd report), BEL and ST terminated: dropped whole.
            ("a\x1b]0;/Users/kain/x\x07b", "ab"),
            ("a\x1b]7;file:///Users/kain\x1b\\b", "ab"),
            // Non-SGR CSI dropped; SGR kept, rebuilt from its parameters.
            ("a\x1b[2Jb\x1b[1;31mc\x1b[0m", "ab\x1b[1;31mc\x1b[0m"),
            ("\x1b[mx", "\x1b[mx"),
            // A charset designation is dropped.
            ("a\x1b(Bb", "ab"),
            // OSC 8: params stripped, target kept, terminator normalized to ST.
            ("\x1b]8;id=7;/#mission=m-1\x07m-1\x1b]8;;\x07", "\x1b]8;;/#mission=m-1\x1b\\m-1\x1b]8;;\x1b\\"),
        ] {
            assert_eq!(filtered(&r, input), want, "{input:?}");
        }
    }

    #[test]
    fn an_unterminated_or_malformed_escape_is_text_that_is_redacted() {
        let r = real_redaction();
        for (input, want) in [
            ("\x1b[/Users/kain/.darkmux", "~/.darkmux"),
            ("x \x1b]0;/Users/kain no terminator", "x 0;~ no terminator"),
            ("x \x1b]8;;http://studio.tailnet.example:8765/", "x 8;;http://(address hidden)/"),
            ("tail \x1b[", "tail "),
            ("tail \x1b", "tail "),
        ] {
            assert_eq!(filtered(&r, input), want, "{input:?}");
        }
    }

    /// U+009B is a one-character CSI: the same rules as `ESC [`.
    #[test]
    fn a_c1_csi_is_treated_as_an_escape() {
        let r = real_redaction();
        assert_eq!(filtered(&r, "a\u{9b}2Jb"), "ab");
        assert_eq!(filtered(&r, "\u{9b}1mbold"), "\x1b[1mbold");
        let got = filtered(&r, "\u{9b}/Users/kain/x");
        assert!(!got.contains("kain") && !got.contains('\u{9b}'), "{got:?}");
    }

    #[test]
    fn an_osc8_target_with_a_control_character_is_dropped() {
        let r = real_redaction();
        assert_eq!(filtered(&r, "\x1b]8;;a\x01b\x1b\\L"), "\x1b]8;;\x1b\\L");
    }
}
