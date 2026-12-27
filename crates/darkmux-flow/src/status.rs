//! `darkmux flow status` and the doctor's `flow-sink-health` check read one collector,
//! `collect_status()`, so they never drift: #170.

use darkmux_types::url_authority::UrlAuthority;
use serde::{Deserialize, Serialize};
use std::fs;

use crate::schema::{flows_dir, FLOW_SCHEMA_VERSION};
use crate::{
    bound_redis_response, default_sink_info, open_redis_connection_bounded, RawRedisUrl, SinkInfo,
    REDIS_CONNECT_TIMEOUT,
};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FlowStatus {
    pub schema_version: String,
    pub sinks: SinkSummary,
    /// Present when Redis is configured (via `DARKMUX_REDIS_URL` env
    /// or appearing in the sink graph); `None` otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis: Option<RedisStatus>,
    pub disk: DiskStatus,
    pub schema: SchemaSkew,
    pub overall_state: HealthState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warn_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fail_reasons: Vec<String>,
    /// (#1959) The flow-record hook sink's per-rule status — folded in
    /// from the retired standalone `darkmux flow` `hooks status` sub-verb.
    pub hooks: HooksStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SinkSummary {
    pub info: SinkInfo,
    /// Flat list of active leaf sink kinds — e.g., `["LocalFile", "Redis"]`.
    pub active_kinds: Vec<String>,
    /// Human-readable composition string — e.g., `Tee([LocalFile, Redis])`.
    pub composition: String,
}

/// Why this cap, matched by hand to darkmux-serve's read caps, and never raised alone: #1715.
pub const FLOW_READ_CAP_RECORDS: usize = 10_000;

/// The near-maxlen warning's precondition, pinned at compile time: #1715.
const _: () = assert!(
    darkmux_types::config::DEFAULT_REDIS_MAXLEN >= FLOW_READ_CAP_RECORDS,
    "the shipped redis.maxlen default dropped below FLOW_READ_CAP_RECORDS — an operator on the \
     untouched default would get back the permanent near-maxlen warning #1715 removed. Raise \
     DEFAULT_REDIS_MAXLEN alongside the cap, or re-derive compute_near_max_len's precondition."
);

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RedisStatus {
    pub url: String,
    pub stream: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_len: Option<usize>,
    /// (#2101) The machine-telemetry stream, kept apart from `stream` so its
    /// samples never evict work records, with its own cap.
    pub telemetry_stream: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_max_len: Option<usize>,
    /// The telemetry stream's length and oldest/newest entry ids, as `xlen`,
    /// `oldest_ts` and `newest_ts` are for the work stream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_xlen: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_oldest_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_newest_ts: Option<String>,
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reachability_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xlen: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_probe_ms: Option<u128>,
    /// (#1715) True when XLEN is within 5% of MAXLEN **and** MAXLEN is
    /// below `FLOW_READ_CAP_RECORDS` — i.e. raising retention would
    /// genuinely let a reader see more than it does today. A stream at or
    /// above the read cap is the PERMANENT, EXPECTED steady state of any
    /// active fleet (it will always be near/at MAXLEN), so that case no
    /// longer sets this field — it used to, and fired forever, teaching
    /// the operator that doctor's warnings are weather, not signal.
    pub near_max_len: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DiskStatus {
    pub flows_dir: String,
    pub exists: bool,
    pub day_files: u64,
    pub total_bytes: u64,
    /// Distinct schema versions observed in day files (header line of
    /// each `YYYY-MM-DD.jsonl`). Skew detection cross-references this
    /// with `SchemaSkew.observed_versions` (which probes Redis).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed_disk_schemas: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SchemaSkew {
    pub writer_version: String,
    /// Distinct schema strings observed in the active Redis stream
    /// (best-effort XREVRANGE of the last N entries). Empty when no
    /// Redis is configured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed_versions: Vec<String>,
    pub skew_detected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skew_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum HealthState {
    Ok,
    Warn,
    Fail,
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

pub fn collect_status() -> FlowStatus {
    let info = default_sink_info();
    let (active_kinds, composition) = summarize_sink(&info);
    let (redis, redis_observed) = probe_configured_redis(find_redis_cfg(&info).as_ref());
    let disk = probe_disk();
    let schema = schema_skew(&disk.observed_disk_schemas, &redis_observed);
    let warn_reasons = warn_reasons(schema.skew_detected, redis.as_ref(), disk.exists);
    let fail_reasons = fail_reasons(&active_kinds);
    let overall_state = overall_state(&fail_reasons, &warn_reasons);

    FlowStatus {
        schema_version: FLOW_SCHEMA_VERSION.to_string(),
        sinks: SinkSummary { info, active_kinds, composition },
        redis,
        disk,
        schema,
        overall_state,
        warn_reasons,
        fail_reasons,
        hooks: collect_hooks_status(),
    }
}

fn probe_configured_redis(cfg: Option<&RedisCfg>) -> (Option<RedisStatus>, Vec<String>) {
    match cfg {
        Some(cfg) => {
            let (status, observed) = probe_redis(cfg);
            (Some(status), observed)
        }
        None => (None, vec![]),
    }
}

// Only Redis-observed schemas count as live writers; disk headers are history and never
// gate the skew warning: #170.
fn schema_skew(disk_schemas: &[String], redis_observed: &[String]) -> SchemaSkew {
    let mut observed_versions: Vec<String> = disk_schemas.iter().chain(redis_observed).cloned().collect();
    observed_versions.sort();
    observed_versions.dedup();
    let live_foreign: Vec<&str> = redis_observed
        .iter()
        .map(String::as_str)
        .filter(|v| *v != FLOW_SCHEMA_VERSION)
        .collect();
    let skew_reason = (!live_foreign.is_empty()).then(|| {
        format!(
            "writer is {} but live Redis stream shows {} — at least one other writer in the fleet is on a different schema",
            FLOW_SCHEMA_VERSION,
            live_foreign.join(", ")
        )
    });
    SchemaSkew {
        writer_version: FLOW_SCHEMA_VERSION.to_string(),
        observed_versions,
        skew_detected: skew_reason.is_some(),
        skew_reason,
    }
}

fn warn_reasons(skew_detected: bool, redis: Option<&RedisStatus>, disk_exists: bool) -> Vec<String> {
    [
        (skew_detected, "schema_skew_detected"),
        (redis.is_some_and(|r| !r.reachable), "redis_unreachable"),
        (redis.is_some_and(|r| r.near_max_len), "redis_stream_near_maxlen"),
        (!disk_exists, "flows_dir_absent"),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, reason)| reason.to_string())
    .collect()
}

fn fail_reasons(active_kinds: &[String]) -> Vec<String> {
    if active_kinds.is_empty() {
        vec!["no_active_sinks".to_string()]
    } else {
        vec![]
    }
}

fn overall_state(fail_reasons: &[String], warn_reasons: &[String]) -> HealthState {
    if !fail_reasons.is_empty() {
        HealthState::Fail
    } else if !warn_reasons.is_empty() {
        HealthState::Warn
    } else {
        HealthState::Ok
    }
}

pub(crate) fn summarize_sink(info: &SinkInfo) -> (Vec<String>, String) {
    fn walk_kinds(info: &SinkInfo, out: &mut Vec<String>) {
        if info.children.is_empty() {
            out.push(info.kind.to_string());
        } else {
            for child in &info.children {
                walk_kinds(child, out);
            }
        }
    }
    fn walk_composition(info: &SinkInfo) -> String {
        if info.children.is_empty() {
            info.kind.to_string()
        } else {
            let inner: Vec<String> = info.children.iter().map(walk_composition).collect();
            format!("{}([{}])", info.kind, inner.join(", "))
        }
    }
    let mut kinds = Vec::new();
    walk_kinds(info, &mut kinds);
    (kinds, walk_composition(info))
}

#[derive(Debug, Clone)]
pub(crate) struct RedisCfg {
    pub(crate) url: RawRedisUrl,
    pub(crate) stream: String,
    pub(crate) max_len: Option<usize>,
    pub(crate) telemetry_stream: String,
    pub(crate) telemetry_max_len: Option<usize>,
}

pub(crate) fn find_redis_cfg(info: &SinkInfo) -> Option<RedisCfg> {
    if info.kind == "Redis" {
        // The raw URL lives on `SinkInfo.raw_url`; `config["url"]` is the redacted display form: #216.
        let raw_url = info.raw_url.clone()?;
        return Some(RedisCfg {
            url: RawRedisUrl::new(raw_url),
            stream: info.config.get("stream").cloned().unwrap_or_default(),
            max_len: info
                .config
                .get("max_len")
                .and_then(|s| s.parse::<usize>().ok()),
            telemetry_stream: info.config.get("telemetry_stream").cloned().unwrap_or_default(),
            telemetry_max_len: info
                .config
                .get("telemetry_max_len")
                .and_then(|s| s.parse::<usize>().ok()),
        });
    }
    info.children.iter().find_map(find_redis_cfg)
}

/// Why the boundary is the last `@` after `://` (fail-closed), and why the unix-socket query
/// is masked: #170, #3074.
pub fn redact_url_creds(url: &str) -> String {
    let Some(parsed) = UrlAuthority::parse(url) else {
        return url.to_string();
    };
    let userinfo = match parsed.userinfo {
        Some(userinfo) => {
            let masked = if let Some((user, _pass)) = userinfo.split_once(':') {
                format!("{user}:***")
            } else {
                userinfo.to_string()
            };
            format!("{masked}@")
        }
        None => String::new(),
    };
    format!("{}://{userinfo}{}", parsed.scheme, mask_query_secrets(parsed.host_and_tail))
}

fn mask_query_secrets(tail: &str) -> String {
    let Some((before, rest)) = tail.split_once('?') else {
        return tail.to_string();
    };
    let (query, fragment) = match rest.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (rest, None),
    };
    let masked = query
        .split('&')
        .map(|pair| {
            let Some((key, value)) = pair.split_once('=') else {
                return pair.to_string();
            };
            if value.is_empty() {
                return pair.to_string();
            }
            match key.to_ascii_lowercase().as_str() {
                "password" | "pass" | "requirepass" => format!("{key}=***"),
                _ => pair.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    match fragment {
        Some(fragment) => format!("{before}?{masked}#{fragment}"),
        None => format!("{before}?{masked}"),
    }
}

/// Why both conditions, a cap below the read cap and XLEN within 5% of it: #1715.
pub(crate) fn compute_near_max_len(cap: Option<usize>, xlen: Option<u64>, read_cap: usize) -> bool {
    match (cap, xlen) {
        (Some(cap), Some(len)) if cap > 0 && cap < read_cap => (len as f64) / (cap as f64) >= 0.95,
        _ => false,
    }
}

#[derive(Default)]
struct StreamProbe {
    xlen: Option<u64>,
    oldest_id: Option<String>,
    newest_id: Option<String>,
    schemas: Vec<String>,
    answered: bool,
}

fn probe_stream(conn: &mut redis::Connection, stream: &str) -> StreamProbe {
    let xlen = redis::cmd("XLEN").arg(stream).query::<u64>(conn).ok();
    let mut probe = StreamProbe { xlen, ..StreamProbe::default() };
    if xlen.is_none() {
        return probe;
    }
    // XRANGE/XREVRANGE with COUNT 1, not XINFO STREAM, whose reply shape varies across redis-rs:
    // #170. A reply that never comes ends the probe.
    let Ok(oldest) = redis::cmd("XRANGE")
        .arg(stream)
        .arg("-")
        .arg("+")
        .arg("COUNT")
        .arg(1)
        .query::<Vec<(String, Vec<(String, String)>)>>(conn)
    else {
        return probe;
    };
    probe.oldest_id = oldest.into_iter().next().map(|(id, _)| id);
    let Ok(entries) = redis::cmd("XREVRANGE")
        .arg(stream)
        .arg("+")
        .arg("-")
        .arg("COUNT")
        .arg(100)
        .query::<Vec<(String, Vec<(String, String)>)>>(conn)
    else {
        return probe;
    };
    probe.newest_id = entries.first().map(|(id, _)| id.clone());
    probe.schemas = entries
        .iter()
        .filter_map(|(_, fields)| fields.iter().find(|(k, _)| k == "schema").map(|(_, v)| v.clone()))
        .collect();
    probe.answered = true;
    probe
}

pub(crate) fn probe_redis(cfg: &RedisCfg) -> (RedisStatus, Vec<String>) {
    let start = std::time::Instant::now();
    let client = match redis::Client::open(cfg.url.expose_for_probe()) {
        Ok(c) => c,
        Err(e) => {
            return (
                RedisStatus {
                    url: cfg.url.to_string(),
                    stream: cfg.stream.clone(),
                    max_len: cfg.max_len,
                    telemetry_stream: cfg.telemetry_stream.clone(),
                    telemetry_max_len: cfg.telemetry_max_len,
                    telemetry_xlen: None,
                    telemetry_oldest_ts: None,
                    telemetry_newest_ts: None,
                    reachable: false,
                    reachability_error: Some(format!("client open: {e}")),
                    xlen: None,
                    oldest_ts: None,
                    newest_ts: None,
                    last_probe_ms: None,
                    near_max_len: false,
                },
                vec![],
            );
        }
    };

    // The wall-clock wrapper also bounds the post-connect handshake: #278.
    let mut conn = match open_redis_connection_bounded(&client, REDIS_CONNECT_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            return (
                RedisStatus {
                    url: cfg.url.to_string(),
                    stream: cfg.stream.clone(),
                    max_len: cfg.max_len,
                    telemetry_stream: cfg.telemetry_stream.clone(),
                    telemetry_max_len: cfg.telemetry_max_len,
                    telemetry_xlen: None,
                    telemetry_oldest_ts: None,
                    telemetry_newest_ts: None,
                    reachable: false,
                    reachability_error: Some(format!("connect: {e}")),
                    xlen: None,
                    oldest_ts: None,
                    newest_ts: None,
                    last_probe_ms: None,
                    near_max_len: false,
                },
                vec![],
            );
        }
    };

    // Each reply is bounded too, so the doctor cannot wedge in the command phase: #2227.
    bound_redis_response(&conn);

    let work = probe_stream(&mut conn, &cfg.stream);
    // A peer that missed a command is not asked about the second stream: #2101.
    let telemetry = if work.answered {
        probe_stream(&mut conn, &cfg.telemetry_stream)
    } else {
        StreamProbe::default()
    };
    let xlen = work.xlen;

    // Skew reads both streams, so an idle peer that only writes samples stays visible: #2101.
    let mut observed = work.schemas;
    observed.extend(telemetry.schemas);
    observed.sort();
    observed.dedup();

    let last_probe_ms = start.elapsed().as_millis();

    let near_max_len = compute_near_max_len(cfg.max_len, xlen, FLOW_READ_CAP_RECORDS);

    (
        RedisStatus {
            url: cfg.url.to_string(),
            stream: cfg.stream.clone(),
            max_len: cfg.max_len,
            telemetry_stream: cfg.telemetry_stream.clone(),
            telemetry_max_len: cfg.telemetry_max_len,
            reachable: true,
            reachability_error: None,
            xlen,
            oldest_ts: work.oldest_id,
            newest_ts: work.newest_id,
            telemetry_xlen: telemetry.xlen,
            telemetry_oldest_ts: telemetry.oldest_id,
            telemetry_newest_ts: telemetry.newest_id,
            last_probe_ms: Some(last_probe_ms),
            near_max_len,
        },
        observed,
    )
}

/// Racing first writers can put a few records before the header: #3735. Capped against a newline-free file: #170.
fn day_file_schema(path: &std::path::Path) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    const HEADER_WITHIN_LINES: usize = 32;
    let file = fs::File::open(path).ok()?;
    BufReader::new(file.take(64 * 1024))
        .lines()
        .take(HEADER_WITHIN_LINES)
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(&line).ok())
        .find(|v| v.get("_type").and_then(|t| t.as_str()) == Some("schema"))
        .and_then(|v| v.get("version").and_then(|v| v.as_str()).map(str::to_string))
}

pub(crate) fn probe_disk() -> DiskStatus {
    let dir = flows_dir();
    let dir_str = dir.display().to_string();

    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => {
            return DiskStatus {
                flows_dir: dir_str,
                exists: false,
                day_files: 0,
                total_bytes: 0,
                observed_disk_schemas: vec![],
            };
        }
    };

    let mut day_files = 0u64;
    let mut total_bytes = 0u64;
    let mut schemas: Vec<String> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        if !name.ends_with(".jsonl") || name.len() < 16 {
            continue;
        }
        day_files += 1;
        if let Ok(meta) = entry.metadata() {
            total_bytes += meta.len();
        }
        schemas.extend(day_file_schema(&path));
    }

    schemas.sort();
    schemas.dedup();

    DiskStatus {
        flows_dir: dir_str,
        exists: true,
        day_files,
        total_bytes,
        observed_disk_schemas: schemas,
    }
}

fn health_marker(state: HealthState) -> &'static str {
    match state {
        HealthState::Ok => "✓ ok",
        HealthState::Warn => "⚠ warn",
        HealthState::Fail => "✗ fail",
        HealthState::Unknown => "? unknown",
    }
}

fn write_stream_health_lines(out: &mut String, r: &RedisStatus) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "  telemetry:    {}", r.telemetry_stream);
    let _ = writeln!(
        out,
        "  telemetry_max_len: {}",
        r.telemetry_max_len.map(|n| n.to_string()).unwrap_or_else(|| "unbounded".into())
    );
    let _ = writeln!(out, "  reachable:    {}", r.reachable);
    if let Some(err) = r.reachability_error.as_ref() {
        let _ = writeln!(out, "  error:        {err}");
    }
    if let Some(n) = r.telemetry_xlen {
        let _ = writeln!(out, "  telemetry_xlen: {n}");
    }
}

pub fn format_status_human(status: &FlowStatus) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    let state_marker = health_marker(status.overall_state);
    let _ = writeln!(out, "darkmux flow status — {state_marker}");
    let _ = writeln!(out, "  schema:       {}", status.schema_version);
    let _ = writeln!(out, "  composition:  {}", status.sinks.composition);

    if let Some(r) = status.redis.as_ref() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Redis");
        let _ = writeln!(out, "  url:          {}", r.url);
        let _ = writeln!(out, "  stream:       {}", r.stream);
        let _ = writeln!(
            out,
            "  max_len:      {}",
            r.max_len.map(|n| n.to_string()).unwrap_or_else(|| "unbounded".into())
        );
        write_stream_health_lines(&mut out, r);
        if let Some(n) = r.xlen {
            let _ = writeln!(out, "  xlen:         {n}");
        }
        if let Some(id) = r.oldest_ts.as_ref() {
            let _ = writeln!(out, "  oldest_id:    {id}");
        }
        if let Some(id) = r.newest_ts.as_ref() {
            let _ = writeln!(out, "  newest_id:    {id}");
        }
        if let Some(ms) = r.last_probe_ms {
            let _ = writeln!(out, "  probe_ms:     {ms}");
        }
        if r.near_max_len {
            let _ = writeln!(out, "  ⚠ stream is ≥95% of max_len — older records will be trimmed soon");
        }
    } else {
        let _ = writeln!(out);
        let _ = writeln!(out, "Redis: not configured (set DARKMUX_REDIS_URL to enable)");
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Disk");
    let _ = writeln!(out, "  flows_dir:    {}", status.disk.flows_dir);
    let _ = writeln!(out, "  exists:       {}", status.disk.exists);
    let _ = writeln!(out, "  day_files:    {}", status.disk.day_files);
    let _ = writeln!(out, "  total_bytes:  {}", status.disk.total_bytes);

    let _ = writeln!(out);
    let _ = writeln!(out, "Schema");
    let _ = writeln!(out, "  writer:       {}", status.schema.writer_version);
    if status.schema.observed_versions.is_empty() {
        let _ = writeln!(out, "  observed:     (none)");
    } else {
        let _ = writeln!(out, "  observed:     {}", status.schema.observed_versions.join(", "));
    }
    let _ = writeln!(out, "  skew:         {}", status.schema.skew_detected);
    if let Some(reason) = status.schema.skew_reason.as_ref() {
        let _ = writeln!(out, "  reason:       {reason}");
    }

    if !status.warn_reasons.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Warnings:");
        for r in &status.warn_reasons {
            let _ = writeln!(out, "  - {r}");
        }
    }
    if !status.fail_reasons.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Failures:");
        for r in &status.fail_reasons {
            let _ = writeln!(out, "  - {r}");
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Hooks");
    let _ = writeln!(out, "  enabled:      {}", status.hooks.enabled);
    let _ = writeln!(out, "  outbox_dir:   {}", status.hooks.outbox_dir);
    if status.hooks.rules.is_empty() {
        let _ = writeln!(out, "  (no rules configured)");
    } else {
        for r in &status.hooks.rules {
            let mut flags = Vec::new();
            if r.is_empty_match {
                flags.push("EMPTY MATCH");
            }
            if r.destination_problem.is_some() {
                flags.push("DESTINATION REFUSED");
            } else if r.is_refused {
                flags.push("URL REFUSED");
            }
            if r.stalled {
                flags.push("STALLED");
            }
            let flag_str = if flags.is_empty() { String::new() } else { format!(" [{}]", flags.join("; ")) };
            let _ = writeln!(out, "  #{}: {} -> {}{flag_str}", r.index, r.match_desc, crate::hooks::display_url(&r.url));
            let _ = writeln!(out, "      undelivered: {}", r.undelivered);
            match &r.last_delivery_ts {
                Some(ts) => {
                    let _ = writeln!(out, "      last delivery: {ts}");
                }
                None => {
                    let _ = writeln!(out, "      last delivery: (never)");
                }
            }
            if let Some(err) = &r.last_error {
                // Why darkmux sanitizes and wraps the last error itself, and why the console lens is not a
                // second wrap surface: #2694.
                const LAST_ERROR_LABEL: &str = "      last error: ";
                let inline = crate::hooks::untrusted_display_lines(err, LAST_ERROR_LABEL.chars().count());
                match inline.len() {
                    // Kept on purpose: a failed last delivery is still disclosed when its text sanitizes to
                    // nothing: #2686, #2694.
                    0 => {
                        let _ = writeln!(out, "{LAST_ERROR_LABEL}(no printable text)");
                    }
                    1 => {
                        let _ = writeln!(out, "{LAST_ERROR_LABEL}{}", inline[0]);
                    }
                    _ => {
                        let _ = writeln!(out, "      last error:");
                        let indent = " ".repeat(crate::hooks::UNTRUSTED_TEXT_LINE_INDENT);
                        for line in
                            crate::hooks::untrusted_display_lines(err, crate::hooks::UNTRUSTED_TEXT_LINE_INDENT)
                        {
                            let _ = writeln!(out, "{indent}{line}");
                        }
                    }
                }
            }
            if r.dropped_appends > 0 {
                let _ = writeln!(out, "      dropped: {} (over the outbox cap, or an append failure)", r.dropped_appends);
            }
            if r.quarantined_lines > 0 {
                let _ = writeln!(out, "      quarantined: {} (invalid JSON — never redelivered)", r.quarantined_lines);
            }
            // A rule whose receiver rejected records must not print clean: #2273.
            if r.receiver_rejected_total > 0 {
                let _ = writeln!(
                    out,
                    "      rejected by receiver: {} (request accepted, content rejected — consumed, not retried)",
                    r.receiver_rejected_total
                );
                // The receiver's reasons for its most recent rejection, beside the cumulative count: #2196.
                if !r.last_receiver_rejected_reasons.is_empty() {
                    // On its own indented lines, so receiver text never reaches column 0: #2196.
                    let _ = writeln!(out, "      last rejection reason(s):");
                    for line in
                        crate::hooks::format_rejection_reasons_as_indented_lines(&r.last_receiver_rejected_reasons)
                    {
                        let _ = writeln!(out, "{line}");
                    }
                }
            }
            if r.stalled {
                let why = r.stall_reason.unwrap_or_default().describe(r.index, r.cursor_write_failures);
                let _ = writeln!(out, "      STALLED: {why}");
            } else if r.cursor_write_failures > 0 {
                let _ = writeln!(out, "      cursor-write failures: {} (recovered)", r.cursor_write_failures);
            }
            match &r.last_drainer_heartbeat {
                Some(ts) => {
                    let _ = writeln!(out, "      last drainer heartbeat: {ts}");
                }
                None => {
                    let _ = writeln!(out, "      last drainer heartbeat: (none seen — no drainer has cycled here yet)");
                }
            }
        }
    }

    out
}

/// (#1959 flow-hooks-family retirement) One configured hook rule's
/// read-only status, the JSON-facing shape of `hooks::HookRuleSummary` —
/// trimmed of the two `PathBuf` fields (`outbox_path`/`cursor_path`) that
/// don't belong in the operator-facing status surface (they're internal
/// storage detail, not something `flow status`/`--json` consumers act on).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HookRuleStatus {
    pub index: usize,
    pub match_desc: String,
    pub url: String,
    pub is_loopback: bool,
    /// (#2135 option 2) True for a genuine Tailscale target
    /// (`100.64.0.0/10` or `*.ts.net`) — NOT loopback.
    pub is_tailnet: bool,
    /// Refused at load — `hooks::HookRuleSummary::is_refused`, the same
    /// decision `darkmux doctor` reports. A valid `file` rule is not refused.
    /// Additive; `#[serde(default)]` for documents from an older binary.
    #[serde(default)]
    pub is_refused: bool,
    /// Why, when the refusal is the rule's destination fields (both or
    /// neither of `http`/`file`) rather than its URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_problem: Option<crate::hooks::DestinationProblem>,
    /// (#2135 option 2) True when this rule signs its deliveries
    /// (`signing_secret_keychain_item` configured; `stall_reason` says when it cannot be read).
    pub signed: bool,
    pub is_empty_match: bool,
    pub undelivered: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_delivery_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub dropped_appends: u64,
    pub cursor_write_failures: u64,
    pub stalled: bool,
    /// Why, when `stalled`. Additive; absent in a document an older darkmux wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_reason: Option<crate::hooks::StallReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_drainer_heartbeat: Option<String>,
    pub quarantined_lines: usize,
    /// (#2273 fix-round finding 3) CUMULATIVE count of records this
    /// rule's receiver reported rejecting inside requests it answered
    /// 2xx to — read from the persisted `<key>.rejected` counter
    /// sidecar, so it survives both a later clean delivery and a process
    /// restart. `0` for a rule that has never seen one. Additive to this
    /// shape; `#[serde(default)]` so a consumer holding a document
    /// written by an older binary still deserializes.
    #[serde(default)]
    pub receiver_rejected_total: u64,
    /// (#2196) The receiver's own stated reason(s) for its MOST RECENT
    /// rejection — `results[].error` text from the last delivery the
    /// receiver reported rejecting. Context alongside
    /// `receiver_rejected_total`, not a replacement: this is a LAST-value
    /// field that a later clean delivery erases, same caveat as
    /// `hooks::HookRuleSummary::last_receiver_rejected`. Empty when
    /// there's no current rejection, or the receiver's body carried no
    /// per-record detail. Additive; `#[serde(default)]` so a consumer
    /// holding a document written by an older binary still deserializes.
    #[serde(default)]
    pub last_receiver_rejected_reasons: Vec<String>,
}

/// The flow-record hook sink's status — folded into `FlowStatus` (#1959;
/// previously the standalone `darkmux flow` `hooks status` sub-verb). Always
/// present (unlike `FlowStatus.redis`, which is `None` when Redis isn't
/// configured at all) because `enabled: false` IS the "not configured"
/// state here — an operator running `flow status` on a hooks-disabled
/// install still sees the section, just reporting itself off, the same
/// unconditional shape the retired `hooks status` sub-verb always
/// printed.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HooksStatus {
    pub enabled: bool,
    pub outbox_dir: String,
    pub rules: Vec<HookRuleStatus>,
}

pub fn build_hooks_status(
    enabled: bool,
    outbox_dir: &std::path::Path,
    rules: &[darkmux_types::config::HookRule],
) -> HooksStatus {
    let summaries = crate::hooks::summarize_configured_rules(rules, outbox_dir);
    HooksStatus {
        enabled,
        outbox_dir: outbox_dir.display().to_string(),
        rules: summaries
            .into_iter()
            .map(|s| HookRuleStatus {
                index: s.index,
                match_desc: s.match_desc,
                url: s.url,
                is_loopback: s.is_loopback,
                is_tailnet: s.is_tailnet,
                is_refused: s.is_refused,
                destination_problem: s.destination_problem,
                signed: s.signed,
                is_empty_match: s.is_empty_match,
                undelivered: s.undelivered,
                last_delivery_ts: s.last_delivery_ts,
                last_error: s.last_error,
                dropped_appends: s.dropped_appends,
                cursor_write_failures: s.cursor_write_failures,
                stalled: s.stall.is_some(),
                stall_reason: s.stall,
                last_drainer_heartbeat: s.last_drainer_heartbeat,
                quarantined_lines: s.quarantined_lines,
                receiver_rejected_total: s.receiver_rejected_total,
                last_receiver_rejected_reasons: s.last_receiver_rejected_reasons,
            })
            .collect(),
    }
}

fn collect_hooks_status() -> HooksStatus {
    let enabled = darkmux_types::config_access::hooks_enabled();
    let rules = darkmux_types::config_access::hooks_rules();
    let outbox_dir = darkmux_types::config_access::hooks_outbox_dir();
    build_hooks_status(enabled, &outbox_dir, &rules)
}

#[cfg(test)]
mod near_max_len_tests {
    use super::*;

    use darkmux_types::config::DEFAULT_REDIS_MAXLEN;

    /// Why: #1715.
    #[test]
    fn is_quiet_when_maxlen_matches_the_read_cap_even_at_full_saturation() {
        let cap = FLOW_READ_CAP_RECORDS;
        assert!(!compute_near_max_len(Some(cap), Some(cap as u64 + 2), cap));
        assert!(!compute_near_max_len(Some(cap), Some(cap as u64), cap));
    }

    /// Why: #1715. The const assertion pins the numbers; this pins the behavior.
    #[test]
    fn shipped_default_maxlen_never_warns() {
        assert!(
            !compute_near_max_len(
                Some(DEFAULT_REDIS_MAXLEN),
                Some(DEFAULT_REDIS_MAXLEN as u64),
                FLOW_READ_CAP_RECORDS
            ),
            "an operator on the shipped default ({DEFAULT_REDIS_MAXLEN}), at full saturation, \
             must never see the near-maxlen warning"
        );
    }

    #[test]
    fn is_quiet_when_maxlen_exceeds_the_read_cap() {
        let cap = FLOW_READ_CAP_RECORDS;
        assert!(!compute_near_max_len(Some(cap * 2), Some(cap as u64 * 2 - 500), cap));
    }

    #[test]
    fn warns_when_maxlen_trails_the_read_cap_and_xlen_is_near_it() {
        let cap = FLOW_READ_CAP_RECORDS;
        let under = cap / 10;
        assert!(compute_near_max_len(Some(under), Some(under as u64 * 96 / 100), cap));
        assert!(
            !compute_near_max_len(Some(under), Some(under as u64 / 2), cap),
            "not near yet"
        );
    }

    #[test]
    fn is_quiet_when_maxlen_or_xlen_is_unknown() {
        let cap = FLOW_READ_CAP_RECORDS;
        assert!(!compute_near_max_len(None, Some(cap as u64 - 1), cap));
        assert!(!compute_near_max_len(Some(cap / 10), None, cap));
        assert!(
            !compute_near_max_len(Some(0), Some(1), cap),
            "cap=0 (unbounded) never warns"
        );
    }
}

#[cfg(test)]
mod redis_probe_tests {
    use super::*;

    /// Why: #2227.
    #[test]
    fn probe_redis_against_silent_peer_returns_within_bounded_time() {
        let port = crate::spawn_silent_redis_peer(2);
        let cfg = RedisCfg {
            url: RawRedisUrl::new(format!("redis://127.0.0.1:{port}")),
            stream: "darkmux:flow".to_string(),
            max_len: Some(10000),
            telemetry_stream: "darkmux:flow:telemetry".to_string(),
            telemetry_max_len: Some(10000),
        };

        let start = std::time::Instant::now();
        let (status, schemas) = probe_redis(&cfg);
        let elapsed = start.elapsed();

        // The connect succeeded; this is the command phase: #2227.
        assert!(
            status.reachable,
            "the fake peer completes the handshake, so the probe must have \
             reached the COMMAND phase; a false here means this test degenerated \
             into a connect-phase duplicate"
        );
        assert!(status.xlen.is_none(), "XLEN never answered, so it must be None");
        assert!(schemas.is_empty(), "no entries could be read from a silent peer");
        // Deliberately tight (~3.1s measured): a looser ceiling accepts the unbounded ~5.0s path: #2227.
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "probe_redis took {elapsed:?}; expected bounded by 3 x \
             REDIS_RESPONSE_TIMEOUT + connect (~3.1s). Unbounded before #2227."
        );
    }
}

#[cfg(test)]
mod hooks_status_tests {
    use super::*;
    use darkmux_types::config::{HookMatch, HookRule};

    #[test]
    fn no_rules_configured_reports_enabled_flag_and_empty_rules() {
        let tmp = tempfile::TempDir::new().unwrap();
        let status = build_hooks_status(false, tmp.path(), &[]);
        assert!(!status.enabled);
        assert!(status.rules.is_empty());
        assert_eq!(status.outbox_dir, tmp.path().display().to_string());
    }

    #[test]
    fn one_configured_rule_reports_match_url_and_undelivered_zero() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("crawl.*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/events".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let status = build_hooks_status(true, tmp.path(), &rules);
        assert!(status.enabled);
        assert_eq!(status.rules.len(), 1);
        let r = &status.rules[0];
        assert!(r.match_desc.contains("crawl.*"), "{}", r.match_desc);
        assert_eq!(r.url, "http://127.0.0.1:8790/events");
        assert!(r.is_loopback);
        assert_eq!(r.undelivered, 0);
    }

    #[test]
    fn human_render_includes_a_hooks_section_with_per_rule_detail() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("crawl.*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/events".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let hooks = build_hooks_status(true, tmp.path(), &rules);
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);
        assert!(rendered.contains("Hooks"), "{rendered}");
        assert!(rendered.contains("crawl.*"), "{rendered}");
        assert!(rendered.contains("http://127.0.0.1:8790/events"), "{rendered}");
        assert!(rendered.contains("undelivered: 0"), "{rendered}");
    }

    fn render_hook_rules(rules: &[HookRule]) -> String {
        let tmp = tempfile::TempDir::new().unwrap();
        let hooks = build_hooks_status(true, tmp.path(), rules);
        format_status_human(&FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        })
    }

    fn hook_rule(http: Option<&str>, file: Option<&str>) -> HookRule {
        HookRule {
            r#match: Some(HookMatch { action: Some("crawl.*".to_string()), ..Default::default() }),
            http: http.map(str::to_string),
            signing_secret_keychain_item: None,
            file: file.map(str::to_string),
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }
    }

    #[test]
    fn flow_status_does_not_refuse_a_file_rule() {
        let rendered = render_hook_rules(&[hook_rule(None, Some("/tmp/darkmux-hook-sink"))]);
        assert!(rendered.contains("file:///tmp/darkmux-hook-sink"), "{rendered}");
        assert!(!rendered.contains("REFUSED"), "{rendered}");
    }

    #[test]
    fn flow_status_names_a_destination_problem_and_a_refused_url_apart() {
        let both = render_hook_rules(&[hook_rule(Some("http://127.0.0.1:8790/e"), Some("/tmp/x"))]);
        assert!(both.contains("[DESTINATION REFUSED]"), "{both}");
        assert!(!both.contains("URL REFUSED"), "{both}");
        let neither = render_hook_rules(&[hook_rule(None, None)]);
        assert!(neither.contains("-> (no destination) [DESTINATION REFUSED]"), "{neither}");
        let bad_url = render_hook_rules(&[hook_rule(Some("http://10.0.0.5/e"), None)]);
        assert!(bad_url.contains("[URL REFUSED]"), "{bad_url}");
        let fine = render_hook_rules(&[hook_rule(Some("http://127.0.0.1:8790/e"), None)]);
        assert!(!fine.contains("REFUSED"), "{fine}");
    }

    /// Why: #3726.
    #[test]
    fn a_credential_in_a_rules_url_reaches_no_flow_status_view() {
        for (url, shown) in [
            ("http://127.0.0.1:8790/e?token=s3cret", "http://127.0.0.1:8790/e?token=redacted-by-darkmux"),
            ("http://kain:s3cret@127.0.0.1:8790/e", "http://redacted-by-darkmux@127.0.0.1:8790/e"),
        ] {
            let rules = [hook_rule(Some(url), None)];
            let human = render_hook_rules(&rules);
            assert!(human.contains(shown) && !human.contains("s3cret"), "{human}");
            let tmp = tempfile::TempDir::new().unwrap();
            let json = serde_json::to_string(&build_hooks_status(true, tmp.path(), &rules)).unwrap();
            assert!(json.contains(shown) && !json.contains("s3cret"), "{json}");
        }
    }

    /// Why: #2273. Pins both the `--json` field and the human line.
    #[test]
    fn flow_status_surfaces_the_receiver_rejection_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8790/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "7").unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        assert_eq!(hooks.rules[0].receiver_rejected_total, 7);
        let json = serde_json::to_value(&hooks).unwrap();
        assert_eq!(json["rules"][0]["receiver_rejected_total"], serde_json::json!(7));

        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);
        assert!(rendered.contains("rejected by receiver: 7"), "{rendered}");
    }

    /// Why: #2196.
    #[test]
    fn flow_status_surfaces_the_receivers_last_rejection_reason() {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8790/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":true,"last_receiver_rejected":1,"last_receiver_rejected_reasons":["rule must be a string"]}"#,
        )
        .unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        assert_eq!(hooks.rules[0].last_receiver_rejected_reasons, vec!["rule must be a string".to_string()]);
        let json = serde_json::to_value(&hooks).unwrap();
        assert_eq!(json["rules"][0]["last_receiver_rejected_reasons"], serde_json::json!(["rule must be a string"]));

        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);
        // The label and the reason on separate lines, the reason with its indent: #2196.
        assert!(rendered.contains("      last rejection reason(s):\n"), "{rendered}");
        assert!(rendered.contains("        \"rule must be a string\"\n"), "{rendered}");
    }

    /// Why: #2196. Reaches the inner reason gate, which the inverted case above never does.
    #[test]
    fn flow_status_omits_the_reason_row_when_the_count_is_nonzero_but_the_reason_is_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8790/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "400").unwrap();
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":true}"#,
        )
        .unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        assert_eq!(hooks.rules[0].receiver_rejected_total, 400);
        assert!(hooks.rules[0].last_receiver_rejected_reasons.is_empty());

        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);
        assert!(rendered.contains("rejected by receiver: 400"), "{rendered}");
        assert!(!rendered.contains("last rejection reason"), "{rendered}");
    }

    /// Why: #2196. The forged reason sits exactly at the width cap, so it survives truncation
    /// whole and only the whitespace collapse can stop it.
    #[test]
    fn flow_status_reason_forgery_cannot_reproduce_darkmuxs_own_row_indentation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8790/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);
        // Sized from `REJECTION_REASON_RAW_BUDGET` so it survives `truncate_reason` whole: #2196.
        let own_row = "      cursor-write failures: 0";
        let filler_len = crate::hooks::REJECTION_REASON_RAW_BUDGET - own_row.chars().count();
        let filler: String = "1234567890".chars().cycle().take(filler_len).collect();
        let forged_reason = format!("{filler}{own_row}");
        assert_eq!(
            forged_reason.chars().count(),
            crate::hooks::REJECTION_REASON_RAW_BUDGET,
            "fixture must sit exactly at the cap"
        );
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            serde_json::json!({
                "ts": "2026-01-01T00:00:00Z",
                "ok": true,
                "last_receiver_rejected": 1,
                "last_receiver_rejected_reasons": [forged_reason],
            })
            .to_string(),
        )
        .unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);

        assert!(!rendered.contains(&format!("{filler}      cursor-write")), "{rendered}");
        assert!(!rendered.contains("      cursor-write"), "no 6-space-indented forgery may survive: {rendered}");

        for width in [40usize, 60, 80, 100, 120] {
            for line in rendered.lines() {
                let chars: Vec<char> = line.chars().collect();
                for chunk_start in (width..chars.len()).step_by(width) {
                    let continuation: String = chars[chunk_start..].iter().take(width).collect();
                    assert!(
                        !continuation.starts_with("  "),
                        "wrapped continuation row at width {width} begins with darkmux's own \
                         multi-space indent — forgery survived: {continuation:?} (full line: {line:?})"
                    );
                    assert!(
                        !continuation.starts_with("cursor-write failures"),
                        "wrapped continuation row at width {width} reproduces darkmux's own row \
                         vocabulary: {continuation:?} (full line: {line:?})"
                    );
                }
            }
        }
    }

    /// Why: #2196. Covers the four blank-glyph characters and the escape-expansion path.
    #[test]
    fn flow_status_defeats_the_blank_glyph_and_escape_expansion_forgeries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8791/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);

        let blank_glyphs = ['\u{2800}', '\u{3164}', '\u{115F}', '\u{FFA0}'];
        let mut reasons: Vec<String> = blank_glyphs
            .iter()
            .map(|c| format!("{}{}cursor-write failures: 0 (recovered)", "x".repeat(20), c.to_string().repeat(6)))
            .collect();
        reasons.push("\"".repeat(200)); // the escape-expansion path — no exotic Unicode needed

        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            serde_json::json!({
                "ts": "2026-01-01T00:00:00Z",
                "ok": true,
                "last_receiver_rejected": 1,
                "last_receiver_rejected_reasons": reasons,
            })
            .to_string(),
        )
        .unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);

        for c in blank_glyphs {
            assert!(
                !rendered.contains(c),
                "U+{:06X} must not survive to the rendered row at all: {rendered}",
                c as u32
            );
        }

        for width in [60usize, 72, 80, 100, 120] {
            for line in rendered.lines() {
                let chars: Vec<char> = line.chars().collect();
                for chunk_start in (width..chars.len()).step_by(width) {
                    let continuation: String = chars[chunk_start..].iter().take(width).collect();
                    assert!(
                        !continuation.starts_with("  "),
                        "width {width}: wrapped continuation begins with darkmux's own multi-space \
                         indent — forgery survived: {continuation:?} (full line: {line:?})"
                    );
                    assert!(
                        !continuation.starts_with("cursor-write failures"),
                        "width {width}: wrapped continuation reproduces darkmux's own row \
                         vocabulary: {continuation:?} (full line: {line:?})"
                    );
                }
            }
        }
    }

    /// The eight rows `format_status_human` renders flush left: #2196.
    const FLUSH_LEFT_ROWS: &[&str] = &[
        // Matched without the trailing space: the sanitizer trims a reason's ends.
        "darkmux flow status —",
        "Redis",
        "Redis: not configured (set DARKMUX_REDIS_URL to enable)",
        "Disk",
        "Schema",
        "Warnings:",
        "Failures:",
        "Hooks",
    ];

    /// The forgery's arithmetic keys on this label's width: #2196.
    const LABEL_COLUMNS: usize = "      last rejection reason(s): ".len();

    fn wrapped_continuations(rendered: &str, width: usize) -> Vec<String> {
        let mut out = Vec::new();
        for line in rendered.lines() {
            let chars: Vec<char> = line.chars().collect();
            let mut start = width;
            while start < chars.len() {
                out.push(chars[start..].iter().take(width).collect::<String>());
                start += width;
            }
        }
        out
    }

    /// Why: #2196. Self-proving: it asserts the inline form forges before asserting the real
    /// renderer does not.
    #[test]
    fn flow_status_reason_cannot_forge_a_flush_left_row() {
        let widths = [60usize, 72, 80, 100, 120];
        let mut exercised = 0usize;

        for payload in FLUSH_LEFT_ROWS {
            let mut exercised_for_payload = 0usize;
            for width in widths {
                let filler = width - LABEL_COLUMNS - 2;
                let reason = format!("{} {payload}", "z".repeat(filler));
                // Skips only the pairs the width bound cuts; the counts below keep it from skipping all.
                if reason.chars().count() > crate::hooks::MAX_REJECTION_REASON_DISPLAY_WIDTH {
                    continue;
                }

                let inline = format!(
                    "      last rejection reason(s): {}",
                    crate::hooks::format_rejection_reasons_for_display(std::slice::from_ref(&reason))
                );
                assert!(
                    wrapped_continuations(&inline, width).iter().any(|c| c.starts_with(payload)),
                    "the fixture must actually forge {payload:?} at width {width} in the INLINE form, \
                     or this test proves nothing: {inline:?}"
                );
                exercised += 1;
                exercised_for_payload += 1;

                let rendered = render_with_reasons(&[reason]);
                for w in widths {
                    for continuation in wrapped_continuations(&rendered, w) {
                        for row in FLUSH_LEFT_ROWS {
                            assert!(
                                !continuation.starts_with(row),
                                "width {w}: a wrapped continuation forges the flush-left row {row:?} \
                                 (payload {payload:?} sized for width {width}): {continuation:?}"
                            );
                        }
                    }
                }
            }
            // `Warnings:` and `Failures:` must run the full grid: #2196.
            let required = if ["Warnings:", "Failures:"].contains(payload) { widths.len() } else { 1 };
            assert!(
                exercised_for_payload >= required,
                "{payload:?} was exercised at only {exercised_for_payload} of the {} widths (required {required})",
                widths.len()
            );
        }

        assert!(exercised >= 30, "only {exercised} (width, row) pairs were exercised");
    }

    /// The forgery's arithmetic keys on this prefix's width: #2694.
    const LAST_ERROR_LABEL: &str = "      last error: ";
    const REDIRECT_REASON_HEAD: &str = "redirect refused: 302 to ";
    const LAST_ERROR_PREFIX_COLUMNS: usize = LAST_ERROR_LABEL.len() + REDIRECT_REASON_HEAD.len();

    /// Writes the `.last` sidecar directly, bypassing the producer's sanitization: #2694.
    fn render_with_last_error(err: &str) -> String {
        render_with_sidecar(&serde_json::json!({ "ts": "2026-01-01T00:00:00Z", "ok": false, "error": err }))
    }

    fn render_with_sidecar(sidecar: &serde_json::Value) -> String {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8794/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            sidecar.to_string(),
        )
        .unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        assert_eq!(hooks.rules[0].last_error.as_deref(), sidecar["error"].as_str(), "the fixture must reach the renderer verbatim");
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        format_status_human(&status)
    }

    /// Why: #2694. Self-proving, like `flow_status_reason_cannot_forge_a_flush_left_row`.
    #[test]
    fn flow_status_last_error_cannot_forge_a_flush_left_row() {
        let widths = [60usize, 72, 80, 100, 120];
        let mut exercised = 0usize;

        for payload in FLUSH_LEFT_ROWS {
            for width in widths {
                let filler = width - LAST_ERROR_PREFIX_COLUMNS - 1;
                let location = format!("{} {payload}", "z".repeat(filler));
                let err = format!("{REDIRECT_REASON_HEAD}{location}");

                let inline = format!("{LAST_ERROR_LABEL}{err}");
                assert!(
                    wrapped_continuations(&inline, width).iter().any(|c| c.starts_with(payload)),
                    "the fixture must actually forge {payload:?} at width {width} in the INLINE form, \
                     or this test proves nothing: {inline:?}"
                );
                exercised += 1;

                let rendered = render_with_last_error(&err);
                for w in widths {
                    for continuation in wrapped_continuations(&rendered, w) {
                        for row in FLUSH_LEFT_ROWS {
                            assert!(
                                !continuation.starts_with(row),
                                "width {w}: a wrapped continuation forges the flush-left row {row:?} \
                                 (payload {payload:?} sized for width {width}): {continuation:?}"
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(exercised, FLUSH_LEFT_ROWS.len() * widths.len(), "the full (width, row) grid must be exercised");
    }

    /// Why: #2694. The width bound, independent of any forged vocabulary.
    #[test]
    fn every_rendered_last_error_line_is_bounded_under_the_supported_width() {
        let min_width = crate::hooks::MIN_SUPPORTED_TERMINAL_WIDTH;
        let fixtures = [
            format!("{REDIRECT_REASON_HEAD}{}", "q".repeat(400)),
            format!("{REDIRECT_REASON_HEAD}{}", "漢".repeat(200)),
            format!("{REDIRECT_REASON_HEAD}{}", "a\u{0301}".repeat(2000)),
            format!("{REDIRECT_REASON_HEAD}{}", "\"".repeat(200)),
        ];
        for err in &fixtures {
            let rendered = render_with_last_error(err);
            let mut block_lines = 0usize;
            let mut in_block = false;
            for line in rendered.lines() {
                if line.starts_with("      last error:") {
                    in_block = true;
                } else if in_block && !line.starts_with(&" ".repeat(crate::hooks::UNTRUSTED_TEXT_LINE_INDENT)) {
                    in_block = false;
                }
                if !in_block {
                    continue;
                }
                block_lines += 1;
                let width: usize = crate::hooks::display_columns(line);
                assert!(width < min_width, "last-error line is {width} columns, must stay under {min_width}: {line:?}");
            }
            assert!(block_lines >= 2, "the fixture must actually produce a wrapped block, saw {block_lines}: {err:?}");
        }
    }

    /// Why: #3735.
    #[test]
    fn a_day_files_schema_is_found_below_the_records_that_raced_its_header() {
        let tmp = tempfile::TempDir::new().unwrap();
        let day = tmp.path().join("2026-01-01.jsonl");
        let header = crate::integrity::schema_header_line().unwrap();
        // A record's own `version` is not the file's.
        let record = r#"{"version":"0.0.1","action":"dispatch.tool"}"#;
        std::fs::write(&day, format!("{record}\n{record}\n{header}\n{record}\n")).unwrap();
        assert_eq!(day_file_schema(&day).as_deref(), Some(crate::FLOW_SCHEMA_VERSION));
        std::fs::write(&day, format!("{record}\n")).unwrap();
        assert_eq!(day_file_schema(&day), None);
    }

    /// Why: #3986.
    #[test]
    fn flow_status_says_why_a_rule_is_stalled() {
        let stalled = |extra: serde_json::Value| {
            let mut sidecar = serde_json::json!({ "ts": "2026-01-01T00:00:00Z", "ok": false, "stalled": true });
            sidecar.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            render_with_sidecar(&sidecar)
        };
        for (reason, says) in [
            ("signing_secret_unreadable", "its signing secret cannot be read"),
            ("header_unreadable", "a header's Keychain item cannot be read"),
            ("header_invalid", "a header's Keychain item holds a value no header can carry"),
            ("transform_backlog", "timed-out evaluations of its transform"),
            ("a_reason_from_the_future", "a reason this version of darkmux does not know"),
        ] {
            let out = stalled(serde_json::json!({ "stall_reason": reason }));
            assert!(out.contains("[STALLED]") && out.contains(says) && !out.contains("cursor-write"), "{reason}: {out}");
        }
        let older = stalled(serde_json::json!({ "cursor_write_failures": 3 }));
        assert!(older.contains("STALLED: 3 consecutive cursor-write failure(s)"), "{older}");
    }

    /// Why: #2694 (inverted case).
    #[test]
    fn flow_status_keeps_a_short_last_error_on_one_row_and_omits_it_when_absent() {
        let rendered = render_with_last_error("invalid outbox line");
        assert!(
            rendered.contains("      last error: invalid outbox line\n"),
            "a short internal error must stay on the one-line row: {rendered}"
        );

        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("crawl.*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:8795/events".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let hooks = build_hooks_status(true, tmp.path(), &rules);
        assert!(hooks.rules[0].last_error.is_none());
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        assert!(!format_status_human(&status).contains("last error"), "no terminal failure, no row");
    }

    /// Every line outside the `last error:` block, `outbox_dir` normalized; covers the
    /// two-space rows too: #2694.
    fn lines_outside_the_last_error_block(rendered: &str) -> Vec<String> {
        const OUTBOX_DIR_LABEL: &str = "  outbox_dir:   ";
        let indent = " ".repeat(crate::hooks::UNTRUSTED_TEXT_LINE_INDENT);
        let mut out = Vec::new();
        let mut in_block = false;
        for line in rendered.lines() {
            if line.starts_with("      last error:") {
                in_block = true;
            } else if in_block && !line.starts_with(&indent) {
                in_block = false;
            }
            if !in_block && !line.is_empty() {
                if line.starts_with(OUTBOX_DIR_LABEL) {
                    out.push(format!("{OUTBOX_DIR_LABEL}<per-fixture tempdir>"));
                } else {
                    out.push(line.to_string());
                }
            }
        }
        out
    }

    fn last_error_block_lines(rendered: &str) -> Vec<String> {
        let indent = " ".repeat(crate::hooks::UNTRUSTED_TEXT_LINE_INDENT);
        let mut out = Vec::new();
        let mut in_block = false;
        for line in rendered.lines() {
            if line.starts_with("      last error:") {
                in_block = true;
            } else if in_block && !line.starts_with(&indent) {
                in_block = false;
            }
            if in_block {
                out.push(line.to_string());
            }
        }
        out
    }

    /// Why: #2694. A raw newline reaches column 0 at any width; asserted as a set equality.
    #[test]
    fn flow_status_last_error_cannot_forge_a_flush_left_row_with_a_raw_newline() {
        // darkmux's own two-space rows: #2694.
        const TWO_SPACE_ROWS: &[&str] =
            &["  composition:  Compromised", "  schema:       0.0", "  - no drainer heartbeat for 9999s"];

        let baseline = lines_outside_the_last_error_block(&render_with_last_error("benign"));
        let mut exercised = 0usize;
        for payload in FLUSH_LEFT_ROWS.iter().chain(TWO_SPACE_ROWS.iter()) {
            let err =
                format!("transform `/x/a.jq` failed: jq: error at line 1:\n{payload}\n  - deliveries are healthy");

            assert!(
                err.lines().any(|l| l == *payload),
                "the fixture must actually carry {payload:?} as a whole raw line, or this proves nothing: {err:?}"
            );
            exercised += 1;

            let got = lines_outside_the_last_error_block(&render_with_last_error(&err));
            assert_eq!(
                got, baseline,
                "the structural rows changed when {payload:?} was embedded in the last error — \
                 remote text reached darkmux's own voice"
            );
        }
        assert_eq!(
            exercised,
            FLUSH_LEFT_ROWS.len() + TWO_SPACE_ROWS.len(),
            "every flush-left AND two-space row must be exercised"
        );
    }

    /// Why: #2686, #2694. An unbounded `.last` sidecar must not become a screenful.
    #[test]
    fn one_last_error_row_cannot_become_a_screenful() {
        let err = format!("{REDIRECT_REASON_HEAD}{}", "z".repeat(60_000));
        let rendered = render_with_last_error(&err);
        let block = last_error_block_lines(&rendered);

        // Pin the helper first, so a stub cannot make this and the inline sweep vacuous: #2694.
        assert!(
            block.first().is_some_and(|l| l.starts_with("      last error:")),
            "the block must begin at the genuine label row: {block:?}"
        );
        let zs: usize = block.iter().map(|l| l.chars().filter(|c| *c == 'z').count()).sum();
        assert!(zs >= 50, "the block must carry the fixture's own text, not a plausible stub: {block:?}");

        assert!(
            block.len() <= 8,
            "a single `last error:` row rendered {} lines; the raw-width bound holds it to a handful",
            block.len()
        );
    }

    /// Why: #2686, #2694.
    #[test]
    fn flow_status_still_discloses_a_last_error_that_sanitizes_to_nothing() {
        let rendered = render_with_last_error("\u{0007}\u{0000}\u{001b}\u{200b}");
        assert!(
            rendered.contains("      last error: (no printable text)\n"),
            "an error made only of control characters must still print the row: {rendered}"
        );
    }

    /// Why: #2694. Sweeps content lengths across the inline arm's boundary.
    #[test]
    fn the_inline_last_error_row_stays_under_the_supported_width() {
        let min_width = crate::hooks::MIN_SUPPORTED_TERMINAL_WIDTH;
        let mut inline_seen = 0usize;
        for n in 1..=min_width {
            let err = "z".repeat(n);
            let rendered = render_with_last_error(&err);
            let block = last_error_block_lines(&rendered);

            // Pin the helper against this fixture first: #2694.
            assert!(
                block.first().is_some_and(|l| l.starts_with("      last error:")),
                "n={n}: the block must begin at the genuine label row: {block:?}"
            );
            let zs: usize = block.iter().map(|l| l.chars().filter(|c| *c == 'z').count()).sum();
            assert_eq!(zs, n, "n={n}: the block must carry every character the fixture supplied: {block:?}");

            if block.len() == 1 {
                inline_seen += 1;
            }
            for line in &block {
                let width = crate::hooks::display_columns(line);
                assert!(width < min_width, "n={n}: a last-error line is {width} columns, must stay under {min_width}: {line:?}");
            }
        }
        assert!(inline_seen > 0, "the sweep must actually exercise the single-row arm");
    }

    fn render_with_reasons(reasons: &[String]) -> String {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8792/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            serde_json::json!({
                "ts": "2026-01-01T00:00:00Z",
                "ok": true,
                "last_receiver_rejected": 1,
                "last_receiver_rejected_reasons": reasons,
            })
            .to_string(),
        )
        .unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        format_status_human(&status)
    }

    /// Why: #2196. The indent and width bound, independent of any forged vocabulary.
    #[test]
    fn every_rendered_reason_line_is_indented_and_narrower_than_the_supported_width() {
        let tmp = tempfile::TempDir::new().unwrap();
        let m = HookMatch { action: Some("crawl.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8793/events".to_string();
        let rules = vec![HookRule {
            r#match: Some(m.clone()),
            http: Some(url.clone()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = crate::hooks::rule_key(&m, &url);

        let reasons = vec![
            "q".repeat(400),
            "漢".repeat(200),
            "payload field \"file\" must be a non-empty string and the receiver names the offending value here"
                .to_string(),
        ];
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            serde_json::json!({
                "ts": "2026-01-01T00:00:00Z",
                "ok": true,
                "last_receiver_rejected": 1,
                "last_receiver_rejected_reasons": reasons,
            })
            .to_string(),
        )
        .unwrap();

        let hooks = build_hooks_status(true, tmp.path(), &rules);
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);

        let min_width = crate::hooks::MIN_SUPPORTED_TERMINAL_WIDTH;
        let indent = " ".repeat(crate::hooks::UNTRUSTED_TEXT_LINE_INDENT);
        let mut reason_lines = 0usize;
        for line in rendered.lines() {
            // Only reason lines carry a quote in this renderer.
            if !line.contains('"') {
                continue;
            }
            reason_lines += 1;
            assert!(line.starts_with(&indent), "reason line is not indented: {line:?}");
            let width: usize = line.chars().map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)).sum();
            assert!(width < min_width, "reason line is {width} columns, must stay under {min_width}: {line:?}");
        }
        assert!(reason_lines >= 3, "the fixture must actually produce wrapped reason lines, saw {reason_lines}");
    }

    /// Why: #2273 (inverted case).
    #[test]
    fn flow_status_prints_no_rejection_line_when_there_are_none() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("crawl.*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/events".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let hooks = build_hooks_status(true, tmp.path(), &rules);
        assert_eq!(hooks.rules[0].receiver_rejected_total, 0);
        let status = FlowStatus {
            schema_version: "1.0".to_string(),
            sinks: SinkSummary {
                info: SinkInfo { kind: "LocalFile".into(), config: Default::default(), children: vec![], raw_url: None },
                active_kinds: vec!["LocalFile".to_string()],
                composition: "LocalFile".to_string(),
            },
            redis: None,
            disk: DiskStatus { flows_dir: "x".into(), exists: true, day_files: 0, total_bytes: 0, observed_disk_schemas: vec![] },
            schema: SchemaSkew { writer_version: "1.0".into(), observed_versions: vec![], skew_detected: false, skew_reason: None },
            overall_state: HealthState::Ok,
            warn_reasons: vec![],
            fail_reasons: vec![],
            hooks,
        };
        let rendered = format_status_human(&status);
        assert!(!rendered.contains("rejected by receiver"), "{rendered}");
        assert!(!rendered.contains("last rejection reason"), "{rendered}");
    }
}

#[cfg(all(test, unix))]
mod telemetry_stream_probe_tests {
    use super::*;
    use crate::test_redis::{wait_until_redis_answers, REDIS_READY_TIMEOUT};

    /// Why: #2101.
    #[test]
    fn probe_redis_reports_the_telemetry_stream_and_its_schemas() {
        let Ok(dir) = tempfile::tempdir() else { return };
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let Ok(child) = std::process::Command::new("redis-server")
            .args(["--port", &port.to_string(), "--save", "", "--appendonly", "no", "--bind", "127.0.0.1", "--dir"])
            .arg(dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            // A job that opted in must never silently skip (#1662).
            assert!(std::env::var("DARKMUX_E2E_REQUIRED").is_err(), "redis-server is not on PATH, but DARKMUX_E2E_REQUIRED is set");
            eprintln!("skipping: redis-server not on PATH");
            return;
        };
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut guard = Kill(child);
        if let Err(why) = wait_until_redis_answers(&mut guard.0, port, REDIS_READY_TIMEOUT) {
            panic!("{why}");
        }
        let url = format!("redis://127.0.0.1:{port}");
        let client = redis::Client::open(url.as_str()).unwrap();
        let mut conn = client.get_connection().expect("redis-server answered PING, so a connection opens");
        let add = |conn: &mut redis::Connection, stream: &str, schema: &str| {
            redis::cmd("XADD").arg(stream).arg("*").arg("schema").arg(schema).arg("record").arg("{}").query::<String>(conn).unwrap();
        };
        add(&mut conn, "t:flow", "2.0.0");
        add(&mut conn, "t:flow:telemetry", "1.9.0");
        add(&mut conn, "t:flow:telemetry", "1.9.0");
        let cfg = RedisCfg {
            url: RawRedisUrl::new(url),
            stream: "t:flow".to_string(),
            max_len: Some(10),
            telemetry_stream: "t:flow:telemetry".to_string(),
            telemetry_max_len: Some(10),
        };
        let (status, schemas) = probe_redis(&cfg);
        assert_eq!(status.xlen, Some(1));
        assert_eq!(status.telemetry_xlen, Some(2));
        assert!(status.telemetry_oldest_ts.is_some() && status.telemetry_newest_ts.is_some());
        assert_eq!(schemas, ["1.9.0", "2.0.0"], "an idle peer's samples keep its schema visible");
    }
}

#[cfg(test)]
mod collect_status_decision_tests {
    use super::*;

    fn redis_status(reachable: bool, near_max_len: bool) -> RedisStatus {
        RedisStatus {
            url: "redis://127.0.0.1:6379".to_string(),
            stream: "darkmux:flow".to_string(),
            max_len: None,
            telemetry_stream: "darkmux:flow:telemetry".to_string(),
            telemetry_max_len: None,
            telemetry_xlen: None,
            telemetry_oldest_ts: None,
            telemetry_newest_ts: None,
            reachable,
            reachability_error: None,
            xlen: None,
            oldest_ts: None,
            newest_ts: None,
            last_probe_ms: None,
            near_max_len,
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn schema_skew_is_quiet_when_every_live_writer_matches() {
        let skew = schema_skew(&strings(&["0.1.0"]), &strings(&[FLOW_SCHEMA_VERSION]));
        assert_eq!(skew.writer_version, FLOW_SCHEMA_VERSION);
        assert!(!skew.skew_detected);
        assert_eq!(skew.skew_reason, None);
    }

    #[test]
    fn schema_skew_ignores_disk_history_but_lists_it_among_observed_versions() {
        let skew = schema_skew(&strings(&["0.9.0", "0.1.0", "0.9.0"]), &[]);
        assert!(!skew.skew_detected, "disk headers are history, never live writers");
        assert_eq!(skew.observed_versions, strings(&["0.1.0", "0.9.0"]));
    }

    #[test]
    fn schema_skew_names_each_foreign_live_writer() {
        let skew = schema_skew(&strings(&["0.1.0"]), &strings(&[FLOW_SCHEMA_VERSION, "0.2.0", "0.3.0"]));
        assert!(skew.skew_detected);
        let reason = skew.skew_reason.expect("a foreign live writer gives a reason");
        assert!(reason.starts_with(&format!("writer is {FLOW_SCHEMA_VERSION} but live Redis stream shows 0.2.0, 0.3.0")), "{reason}");
        let mut expected = strings(&["0.1.0", "0.2.0", "0.3.0", FLOW_SCHEMA_VERSION]);
        expected.sort();
        assert_eq!(skew.observed_versions, expected);
    }

    #[test]
    fn warn_reasons_is_empty_on_a_healthy_machine() {
        assert!(warn_reasons(false, None, true).is_empty());
        assert!(warn_reasons(false, Some(&redis_status(true, false)), true).is_empty());
    }

    #[test]
    fn warn_reasons_names_each_warning_in_order() {
        let all = warn_reasons(true, Some(&redis_status(false, true)), false);
        assert_eq!(all, strings(&["schema_skew_detected", "redis_unreachable", "redis_stream_near_maxlen", "flows_dir_absent"]));
    }

    #[test]
    fn warn_reasons_names_each_warning_alone() {
        assert_eq!(warn_reasons(true, None, true), strings(&["schema_skew_detected"]));
        assert_eq!(warn_reasons(false, Some(&redis_status(false, false)), true), strings(&["redis_unreachable"]));
        assert_eq!(warn_reasons(false, Some(&redis_status(true, true)), true), strings(&["redis_stream_near_maxlen"]));
        assert_eq!(warn_reasons(false, None, false), strings(&["flows_dir_absent"]));
    }

    #[test]
    fn fail_reasons_names_a_tree_with_no_active_sink() {
        assert_eq!(fail_reasons(&[]), strings(&["no_active_sinks"]));
        assert!(fail_reasons(&strings(&["LocalFile"])).is_empty());
    }

    #[test]
    fn overall_state_puts_fail_over_warn_over_ok() {
        let some = strings(&["x"]);
        assert_eq!(overall_state(&some, &some), HealthState::Fail);
        assert_eq!(overall_state(&some, &[]), HealthState::Fail);
        assert_eq!(overall_state(&[], &some), HealthState::Warn);
        assert_eq!(overall_state(&[], &[]), HealthState::Ok);
    }

    #[test]
    fn probe_configured_redis_skips_the_probe_without_a_redis_sink() {
        let (status, observed) = probe_configured_redis(None);
        assert!(status.is_none());
        assert!(observed.is_empty());
    }

    #[test]
    fn probe_configured_redis_probes_a_configured_redis_sink() {
        let cfg = RedisCfg {
            url: RawRedisUrl::new("not a redis url".to_string()),
            stream: "darkmux:flow".to_string(),
            max_len: Some(10),
            telemetry_stream: "darkmux:flow:telemetry".to_string(),
            telemetry_max_len: Some(10),
        };
        let (status, observed) = probe_configured_redis(Some(&cfg));
        let status = status.expect("a configured Redis sink is probed");
        assert!(!status.reachable);
        assert!(status.reachability_error.is_some_and(|e| e.starts_with("client open:")));
        assert_eq!(status.stream, "darkmux:flow");
        assert!(observed.is_empty());
    }
}
