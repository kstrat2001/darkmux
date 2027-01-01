//! `darkmux lab submit`: lab runs as a darkmux evals bundle. The site is the authority; this side refuses early
//! what it would, and leaves what it cannot vouch for as of the run null. Why: #3342.

pub use darkmux_types::sha256;
pub(crate) mod content;
pub mod isolation;
pub mod ran;
mod started;
pub mod unshared;
pub mod upload;

use crate::lab::ending::{EndRecord, Ending};
use crate::lab::ran_with::RunHardware;
pub use darkmux_profiles::engine::model_folder::{is_model_file, model_files, mtime_ms, rel_path};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const BUNDLE_FORMAT: &str = "darkmux-evals-bundle";
/// Each format is written only when a run carries what it added, so an older site keeps taking the rest.
/// Why: #3350 (4), #3361 (5), #3386 (6), #3397 (7), #3832 (8), #3395 (10). 9 added `notGraded`.
pub const BUNDLE_FORMAT_VERSION: u64 = ran::RAN_SINCE;
const BUNDLE_FORMAT_VERSION_NOT_GRADED: u64 = 9;
const NOT_GRADED: &str = "notGraded";
const BUNDLE_FORMAT_VERSION_HARDWARE: u64 = 7;
const BUNDLE_FORMAT_VERSION_CRITERIA: u64 = 6;
const BUNDLE_FORMAT_VERSION_WORKLOAD: u64 = 5;
const BUNDLE_FORMAT_VERSION_FIELDS: u64 = 4;
const BUNDLE_FORMAT_VERSION_BEFORE_FIELDS: u64 = 3;
pub const DEFAULT_SITE: &str = "https://evals.darkmux.com";

/// A figure outside the site's bounds is left out, so a run is never refused for it.
const MAX_COUNT: f64 = 1e9;
const MAX_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
const MAX_STATES: usize = 8;

/// The site's `looksLikePath`: the two must agree. Why: #3342.
pub fn looks_like_path(value: &str) -> bool {
    static PATTERNS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            // `(?-u:\b)`: an ASCII word boundary, as in the site's JavaScript.
            r"(?i)/(?:users|home|root|private|var|tmp|opt|volumes|mnt|media|srv)(?:/|(?-u:\b))",
            // `/Library` is also every official image's registry namespace (`docker.io/library/node`). Why: #3860.
            r"(?i)(?:^|[^A-Za-z0-9._-])/library(?:/|(?-u:\b))",
            r"(?i)(?-u:\b)file:",
            r"~[A-Za-z0-9._-]*/",
            r"(?:^|[^A-Za-z0-9])[A-Za-z]:[\\/]",
            r"\\\\",
        ]
        .iter()
        .map(|p| regex::Regex::new(p).expect("valid pattern"))
        .collect()
    });
    let decoded = percent_decode(value);
    patterns.iter().any(|re| re.is_match(value) || decoded.as_deref().is_some_and(|d| re.is_match(d)))
}

/// Free text holding one is not shared. Why: #3346.
pub fn looks_personal(value: &str) -> bool {
    static PATTERNS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}",
            r"(?-u:\b)(?:\d{1,3}\.){3}\d{1,3}(?-u:\b)",
            r"(?i)(?-u:\b)[0-9a-f]{2}(?::[0-9a-f]{2}){5}(?-u:\b)",
            r"(?i)(?-u:\b)[0-9a-f]{2}(?:-[0-9a-f]{2}){5}(?-u:\b)",
            r"(?i)(?-u:\b)(?:[0-9a-f]{1,4}:){7}[0-9a-f]{1,4}(?-u:\b)",
            r"(?i)(?-u:\b)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?-u:\b)",
        ]
        .iter()
        .map(|p| regex::Regex::new(p).expect("valid pattern"))
        .collect()
    });
    patterns.iter().any(|re| re.is_match(value))
}

/// A name under three characters is too common to judge by. Why: #3346.
pub fn names_any(value: &str, names: &[String]) -> bool {
    let fold = |t: &str| t.to_lowercase().replace('\u{2019}', "'");
    let hay = fold(value);
    names.iter().filter(|n| n.chars().count() >= 3).any(|n| {
        let needle = fold(n);
        hay.match_indices(&needle).any(|(at, m)| {
            let before = hay[..at].chars().next_back();
            let after = hay[at + m.len()..].chars().next();
            !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
        })
    })
}

pub fn names_in(v: &Value, at: &str, names: &[String], found: &mut Vec<String>) {
    match v {
        Value::String(s) if names_any(s, names) => found.push(at.to_string()),
        Value::Array(items) => items.iter().enumerate().for_each(|(i, x)| names_in(x, &format!("{at}[{i}]"), names, found)),
        Value::Object(map) => {
            for (k, x) in map {
                if names_any(k, names) {
                    found.push(format!("{at}.{k}"));
                }
                names_in(x, &format!("{at}.{k}"), names, found);
            }
        }
        _ => {}
    }
}

/// `decodeURIComponent`, or `None` where it would throw.
fn percent_decode(value: &str) -> Option<String> {
    let b = value.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = value.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn paths_in(v: &Value, at: &str, found: &mut Vec<String>) {
    match v {
        Value::String(s) if looks_like_path(s) => found.push(at.to_string()),
        Value::Array(items) => items.iter().enumerate().for_each(|(i, x)| paths_in(x, &format!("{at}[{i}]"), found)),
        Value::Object(map) => {
            for (k, x) in map {
                if looks_like_path(k) {
                    found.push(format!("{at}.{k}"));
                }
                paths_in(x, &format!("{at}.{k}"), found);
            }
        }
        _ => {}
    }
}

/// The id without darkmux's namespace (contract 4).
pub fn model_id_from(dispatched: Option<&str>) -> Option<String> {
    let id = dispatched?.strip_prefix("darkmux:").unwrap_or(dispatched?);
    (!id.is_empty()).then(|| id.to_string())
}

pub fn repo_from_remote(url: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"github\.com[:/]([A-Za-z0-9-]+)/([A-Za-z0-9._-]+?)(?:\.git)?/?$").expect("valid pattern")
    });
    let c = re.captures(url.trim())?;
    Some(format!("{}/{}", &c[1], &c[2]))
}

/// Only `passed: true` is a pass. Why: #2833.
pub fn passed_from(manifest: &Value) -> bool {
    manifest.get("verify").and_then(|v| v.get("passed")) == Some(&Value::Bool(true))
}

/// Only a run that reached a model and ended by what the model did is shared. Why: #3342, #3999.
fn end_refusal(ending: &Ending, manifest: &Value, stats: &Value) -> Option<String> {
    if stats.get("model").and_then(Value::as_str).is_none_or(str::is_empty) {
        return Some("it never reached a model".to_string());
    }
    // What the model broke is a fail whatever a verify or a grader says, so it needs no verdict of theirs.
    if ending.is_graded() {
        return refusal_for(manifest, stats).map(str::to_string);
    }
    ending.refusal()
}

/// Only a gated verdict is shared. Why: #3342.
pub fn refusal_for(manifest: &Value, stats: &Value) -> Option<&'static str> {
    if !manifest.get("verify").and_then(|v| v.get("passed")).is_some_and(Value::is_boolean) {
        return Some("it has no verdict to share");
    }
    if stats.get("verify_ungated") == Some(&Value::Bool(true)) {
        return Some("it passed before the work gate existed");
    }
    if grader_did_not_finish(manifest) {
        return Some("it was not graded: its grader did not finish");
    }
    None
}

/// Its eval's page shows one grader, and this verdict is not that one's. Why: #3776.
fn regraded_by_another(manifest: &Value) -> Option<String> {
    let why = manifest.pointer("/verify/grade/regraded_because")?.as_str().unwrap_or_default();
    Some(format!(
        "its verdict is another grader's than the run's own (recorded with `lab grade --regrade`: {why}). Record its own \
         grader's again (`darkmux lab grade <run> --record --fixture <the eval at the run's commit>`), or publish the \
         changed eval as a new version and run that"
    ))
}

/// Why: #3775.
fn loop_changed(manifest: &Value) -> Option<String> {
    let mark = manifest.get(crate::lab::manifest::LOOP_CHANGES).filter(|v| !v.is_null())?;
    let names: Vec<&str> = mark.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if mark.as_array().is_some_and(Vec::is_empty) {
        return None;
    }
    let what = if names.is_empty() { "settings".to_string() } else { names.join(", ") };
    Some(format!(
        "`darkmux lab loop` changed its {what}, so it is not a run of the eval as its author wrote it. \
         Run it with `darkmux lab run` and share that run"
    ))
}

fn grader_of(manifest: &Value) -> Option<&str> {
    manifest.pointer("/verify/grade/grader_sha256").and_then(Value::as_str).filter(|s| ran::is_sha256(s))
}

/// `own` are the run's document as its checkout and as the commit hold it. Why: #3776.
fn graded_by_another_document(manifest: &Value, own: [&str; 2]) -> Option<&'static str> {
    grader_of(manifest).filter(|grader| !own.contains(grader)).map(|_| {
        "was graded by another document than the one it ran. Record its own grader's verdict again \
         (`darkmux lab grade <run> --record --fixture <the eval at the run's commit>`) and share that"
    })
}

/// The `grader` row is written for nothing else. Why: #3774.
fn grader_did_not_finish(manifest: &Value) -> bool {
    let checks = manifest.pointer("/verify/grade/checks").and_then(Value::as_array);
    checks.into_iter().flatten().any(|c| c.get("id").and_then(Value::as_str) == Some(crate::lab::grade::GRADER_CHECK))
}

/// A run with no grade was never graded, however its verify reads. Why: #3774.
pub fn ungraded_refusal(doc: &[u8], manifest: &Value, ending: &Ending) -> Option<&'static str> {
    let doc: Value = serde_json::from_slice(doc).ok()?;
    let declares = doc.pointer("/workload/verify/grade").is_some_and(|g| !g.is_null());
    let graded = manifest.pointer("/verify/grade").is_some_and(|g| !g.is_null());
    if declares && !graded && ending.is_graded() {
        return Some("declares a grader, but it was not graded");
    }
    let recorded = criterion_ids(manifest, "/verify/grade/criteria");
    // A regrade by a later grader could be recorded before darkmux refused it. Why: #3776.
    (!recorded.is_empty() && recorded != criterion_ids(&doc, "/workload/verify/grade/criteria"))
        .then_some("was graded by another version of its grader: the grade's criteria are not the ones it declares. \
            Run it again from a clean clone of the eval and share that run")
}

fn criterion_ids<'a>(v: &'a Value, at: &str) -> BTreeSet<&'a str> {
    let list = v.pointer(at).and_then(Value::as_array);
    list.into_iter().flatten().filter_map(|c| c.get("id")?.as_str()).collect()
}

/// Read from the reflog: a committer date says when a commit was made, not checked out. Why: #3953.
pub fn commit_at_time(reflog: &str, first_start_ms: u64, last_start_ms: u64) -> std::result::Result<String, String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"^([0-9a-f]{40}) \S*@\{(\d+)\}").expect("valid pattern"));
    let entries: Vec<(String, u64)> = reflog
        .lines()
        .filter_map(|l| re.captures(l.trim()))
        .filter_map(|c| Some((c[1].to_string(), c[2].parse::<u64>().ok()? * 1000)))
        .collect();
    let Some(first) = entries.iter().position(|(_, when)| *when <= first_start_ms) else {
        return Err("the reflog does not reach back to these runs; pass --commit <sha>".into());
    };
    // A checkout away and back leaves the ends agreeing and a middle run elsewhere. Why: #3356.
    let last = entries.iter().position(|(_, when)| *when <= last_start_ms).unwrap_or(first);
    let sha = &entries[first].0;
    if entries[last.min(first)..=first].iter().any(|(s, _)| s != sha) {
        return Err("the fixture checkout moved between these runs; submit them separately".into());
    }
    Ok(sha.clone())
}

/// The site's `weightsHashOf`: the two must agree. Why: #3342.
pub fn weights_hash_of(files: &[(String, String)]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut sorted: Vec<&(String, String)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut h = sha256::Sha256::default();
    for (path, sum) in sorted {
        h.update(format!("{path}\0{sum}\n").as_bytes());
    }
    Some(h.hex())
}

/// A fact read now holds for a run only if it last changed before the run began. Why: #3342.
pub fn as_of_run<T>(value: Option<T>, changed_at_ms: Option<u64>, run_start_ms: Option<u64>) -> Option<T> {
    match (value, changed_at_ms, run_start_ms) {
        (Some(v), Some(changed), Some(start)) if changed <= start => Some(v),
        _ => None,
    }
}

fn count(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_f64) {
        Some(n) if n.fract() == 0.0 && (0.0..=MAX_COUNT).contains(&n) => json!(n as u64),
        _ => Value::Null,
    }
}

fn measure(v: Option<&Value>, max: f64) -> Value {
    match v.and_then(Value::as_f64) {
        Some(n) if n.is_finite() && (0.0..=max).contains(&n) => json!((n * 10.0).round() / 10.0),
        _ => Value::Null,
    }
}

fn seconds(ms: Option<&Value>) -> Value {
    match ms.and_then(Value::as_f64) {
        Some(n) if n.is_finite() && n >= 0.0 => {
            let s = (n / 100.0).round() / 10.0;
            if s <= MAX_SECONDS { json!(s) } else { Value::Null }
        }
        _ => Value::Null,
    }
}

fn flag(v: Option<&Value>) -> Value {
    v.filter(|b| b.is_boolean()).cloned().unwrap_or(Value::Null)
}

fn shareable(v: Option<&Value>, max: usize, names: &[String]) -> Value {
    let Some(t) = v.and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) else {
        return Value::Null;
    };
    // Judged before any cut: half a name would no longer read as one. Why: #3346.
    if looks_like_path(t) || looks_personal(t) || names_any(t, names) {
        return Value::Null;
    }
    // The site counts UTF-16 units.
    if t.encode_utf16().count() > max {
        let mut cut = String::new();
        for c in t.chars() {
            if cut.encode_utf16().count() + c.len_utf16() > max - 1 {
                break;
            }
            cut.push(c);
        }
        return json!(format!("{cut}\u{2026}"));
    }
    json!(t)
}

pub fn verify_detail_from(manifest: &Value, names: &[String]) -> Value {
    let Some(v) = manifest.get("verify").filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let empty = Value::Object(Map::new());
    let g = v.get("work_gate").filter(|g| g.is_object()).unwrap_or(&empty);
    let added = g.get("tests_added").and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && n.abs() <= MAX_COUNT);
    let (fields_correct, fields_expected, fields_missed) = fields_count(v);
    json!({
        "summary": shareable(v.get("details"), 500, names),
        "forcedFailureReason": shareable(g.get("forced_failure_reason"), 500, names),
        "baselineTests": count(g.get("baseline_test_count")),
        "testsTotal": count(g.get("tests_total")),
        "testsPassed": count(g.get("tests_passed")),
        "testsAdded": added.map_or(Value::Null, |n| json!(n as i64)),
        "testsFailed": count(g.get("tests_failed")),
        "sandboxChanged": flag(g.get("sandbox_changed")),
        "coveragePct": measure(g.get("coverage_pct"), 100.0),
        "coverageMinPct": measure(g.get("coverage_min_pct"), 100.0),
        "commandPassed": flag(g.get("command_passed")),
        "fieldsCorrect": fields_correct,
        "fieldsExpected": fields_expected,
        "fieldsMissed": fields_missed,
    })
}

/// All three, or all three null when they do not add up: the site's own rule. Why: #3350.
fn fields_count(v: &Value) -> (Value, Value, Value) {
    static NAME: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let name = NAME.get_or_init(|| regex::Regex::new(r"^[A-Za-z0-9_.-]{1,60}$").expect("valid pattern"));
    let none = (Value::Null, Value::Null, Value::Null);
    let (Some(correct), Some(expected)) = (count(v.get("fields_correct")).as_u64(), count(v.get("fields_expected")).as_u64())
    else {
        return none;
    };
    let Some(missed) = v.get("fields_missed").and_then(Value::as_array) else { return none };
    let names: Vec<&str> = missed.iter().filter_map(Value::as_str).filter(|n| name.is_match(n)).collect();
    let distinct = names.iter().collect::<BTreeSet<_>>().len();
    if expected < 1 || correct > expected || names.len() != missed.len() || distinct != names.len() || names.len() as u64 != expected - correct {
        return none;
    }
    (json!(correct), json!(expected), json!(names))
}

/// A rate over only some of the generation is not quoted.
fn all_streams_billed(stats: &Value) -> bool {
    stats.get("checks").and_then(|c| c.get("all_streams_billed")) != Some(&Value::Bool(false))
}

/// Host figures are null for a run another machine served, whatever this one's telemetry read. Why: #3644.
pub fn detail_from(manifest: &Value, stats: &Value, names: &[String], hardware: darkmux_types::Hardware) -> Value {
    let served_here = hardware == darkmux_types::Hardware::SubmittingMachine;
    let sampled = served_here && stats.get("samples_busy").and_then(Value::as_u64).is_some_and(|n| n > 0);
    let host = |v: Value| if sampled { v } else { Value::Null };
    let thermal = stats.get("thermal_states_busy").and_then(Value::as_object).map(|states| {
        let mut kept: Vec<(&String, u64)> = states
            .iter()
            .filter(|(k, _)| {
                let b = k.as_bytes();
                !b.is_empty() && b.len() <= 20 && b[0].is_ascii_lowercase() && b.iter().all(|c| c.is_ascii_lowercase() || *c == b'_')
            })
            .filter_map(|(k, n)| count(Some(n)).as_u64().map(|n| (k, n)))
            .collect();
        kept.sort_by_key(|k| std::cmp::Reverse(k.1));
        kept.truncate(MAX_STATES);
        kept.into_iter().map(|(k, n)| (k.clone(), json!(n))).collect::<Map<String, Value>>()
    });
    let s = |k: &str| stats.get(k);
    json!({
        "wallSeconds": seconds(s("wall_ms")),
        "restSeconds": seconds(s("rest_ms")),
        "turns": count(s("turns")),
        "toolCalls": count(s("tool_calls_total")),
        "toolCallsFailed": count(s("tool_calls_failed")),
        "completionTokens": count(s("completion_tokens")),
        "reasoningTokens": count(s("reasoning_tokens")),
        "packageWatts": host(measure(s("pkg_w_busy"), 10_000.0)),
        "cpuWatts": host(measure(s("cpu_w_busy"), 10_000.0)),
        "gpuWatts": host(measure(s("gpu_w_busy"), 10_000.0)),
        "gpuBusyPct": host(measure(s("gpu_duty_pct"), 100.0)),
        "joulesPer1kTokens": host(measure(s("pkg_j_per_1k_tokens"), 1e7)),
        "memoryPressureMaxPct": host(measure(s("mem_pct_busy_max"), 100.0)),
        "thermalStates": host(thermal.filter(|t| !t.is_empty()).map_or(Value::Null, Value::Object)),
        "cpuSpeedLimitMinPct": host(count(s("cpu_speed_limit_min"))),
        "throttledSamples": host(count(s("throttled_samples"))),
        // `site_refusals` does not catch a site too old to take these. Why: #3352.
        "compactions": count(s("compactions")),
        "contextPeakTokens": count(s("context_peak_tokens")),
        "firstTokenMsMedian": count(s("first_token_ms_median")),
        "firstTokenMsMax": count(s("first_token_ms_max")),
        "decodeTokensPerSecond": if all_streams_billed(stats) { measure(s("decode_tok_per_s"), 100_000.0) } else { Value::Null },
        "verify": verify_detail_from(manifest, names),
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RanBy {
    pub version: Option<String>,
    pub commit: Option<String>,
    pub build: Option<String>,
}

/// No `Default`: which machine served a run is never assumed. Why: #3397.
#[derive(Debug, Clone, PartialEq)]
pub struct Stack {
    /// `None`: the run recorded its machine, and that had no name for its chip.
    pub chip: Option<String>,
    pub ram_gb: Option<u64>,
    pub accelerator: Option<String>,
    pub os: Option<String>,
    pub engine: Option<String>,
    pub engine_backend: Option<String>,
    pub engine_version: Option<String>,
    pub model: Option<String>,
    pub weights_hash: Option<String>,
    pub quant: Option<String>,
    pub context_length: Option<u64>,
    pub cpu_cores: Vec<(String, u32)>,
    pub gpu_cores: Option<u32>,
    pub model_id: Option<String>,
    /// Why: #3397.
    pub hardware: darkmux_types::Hardware,
    /// As the endpoint said, not as darkmux asked. Why: #3397.
    pub served_model: Option<String>,
    pub effort: Option<String>,
}

/// What format 7 adds. Why: #3397.
const HARDWARE_KEYS: [&str; 3] = ["hardware", "servedModel", "effort"];
const MAX_EFFORT: usize = 20;
const MAX_MODEL_NAME: usize = 200;

impl Stack {
    fn to_json(&self) -> Value {
        json!({
            "chip": self.chip,
            "ramGb": self.ram_gb,
            "accelerator": self.accelerator,
            "os": self.os,
            "engine": self.engine,
            "engineBackend": self.engine_backend,
            "engineVersion": self.engine_version,
            "model": self.model,
            "weightsHash": self.weights_hash,
            "quant": self.quant,
            "contextLength": self.context_length,
            "kvCacheDtype": null,
            "cpuCores": (!self.cpu_cores.is_empty()).then(|| {
                self.cpu_cores.iter().map(|(cluster, cores)| json!({ "cluster": cluster, "cores": cores })).collect::<Vec<_>>()
            }),
            "gpuCores": self.gpu_cores,
            "modelId": self.model_id,
            "hardware": self.hardware.as_str(),
            "servedModel": self.served_model,
            "effort": self.effort,
        })
    }

    pub fn unreported(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for (name, missing) in [
            ("chip", self.chip.is_none()),
            ("ramGb", self.ram_gb.is_none()),
            ("accelerator", self.accelerator.is_none()),
            ("os", self.os.is_none()),
            ("engine", self.engine.is_none()),
            ("engineBackend", self.engine_backend.is_none()),
            ("engineVersion", self.engine_version.is_none()),
            ("weightsHash", self.weights_hash.is_none()),
            ("quant", self.quant.is_none()),
            ("contextLength", self.context_length.is_none()),
            ("cpuCores", self.cpu_cores.is_empty()),
            ("gpuCores", self.gpu_cores.is_none()),
            ("modelId", self.model_id.is_none()),
        ] {
            if missing {
                out.push(name);
            }
        }
        out.push("kvCacheDtype");
        out
    }
}

pub fn bundle_run(run_id: &str, manifest: &Value, stats: &Value, ran_by: &RanBy, stack: &Stack, names: &[String]) -> Value {
    let active = stats.get("active_ms").and_then(Value::as_f64).filter(|n| *n > 0.0);
    let all_billed = all_streams_billed(stats);
    let started = stats.get("started_at_unix_ms").and_then(Value::as_u64);
    json!({
        "key": sha256::hex(run_id.as_bytes()),
        "darkmuxVersion": ran_by.version,
        "darkmuxCommit": ran_by.commit,
        "darkmuxBuild": ran_by.build,
        "passed": passed_from(manifest),
        "activeSeconds": active.map(|ms| (ms / 100.0).round() / 10.0),
        // Quoted only with its share, never alone.
        "tokensPerSecond": stats.get("tok_per_s").and_then(Value::as_f64).filter(|_| all_billed),
        // darkmux reports machine-wide memory pressure, not the run's own peak.
        "peakMemoryGb": null,
        "startedAt": started.map(iso_utc),
        "stack": with_reply_cap(stack.to_json(), manifest),
        "detail": detail_from(manifest, stats, names, stack.hardware),
        "criteria": criteria_from(manifest),
        ran::NETWORK: ran::network_from(manifest),
        ran::GRADER: grader_of(manifest),
    })
}

/// Why: #3386.
pub fn criteria_from(manifest: &Value) -> Value {
    let Some(list) = manifest.pointer("/verify/grade/criteria").and_then(Value::as_array) else {
        return Value::Null;
    };
    let results: Option<Vec<Value>> = list
        .iter()
        .map(|c| {
            let id = c.get("id").and_then(Value::as_str)?;
            let passed = c.get("passed").and_then(Value::as_bool)?;
            let mut result = json!({ "id": id, "passed": passed });
            if !passed && c.get("not_graded") == Some(&Value::Bool(true)) {
                result[NOT_GRADED] = json!(true);
            }
            Some(result)
        })
        .collect();
    match results {
        Some(r) if !r.is_empty() => Value::Array(r),
        _ => Value::Null,
    }
}

/// Why: #3994.
fn ungraded_criteria_note(run_id: &str, criteria: &Value) -> Option<String> {
    let ids: Vec<&str> = criteria.as_array()?.iter().filter(|c| c[NOT_GRADED] == true).filter_map(|c| c["id"].as_str()).collect();
    let were = match ids.len() {
        0 => return None,
        1 => "criterion was",
        _ => "criteria were",
    };
    Some(format!("{run_id}: {} {were} not graded ({})", ids.len(), ids.join(", ")))
}

/// The site takes every criterion the workload declares or none, so those a broken run never got graded are said to
/// be that. Why: #3999, #3994.
fn say_what_was_not_graded(run: &mut Value, doc: &Value) {
    if !run["criteria"].is_null() {
        return;
    }
    let declared = doc.pointer("/workload/verify/grade/criteria").and_then(Value::as_array);
    let ids: Vec<Value> = declared.into_iter().flatten().filter_map(|c| c.get("id").filter(|id| id.is_string()).cloned()).collect();
    if !ids.is_empty() {
        run["criteria"] = ids.into_iter().map(|id| json!({ "id": id, "passed": false, NOT_GRADED: true })).collect();
    }
}

fn with_reply_cap(mut stack: Value, manifest: &Value) -> Value {
    stack["maxCompletionTokens"] = count(manifest.get("max_completion_tokens"));
    stack
}

/// As JavaScript's `toISOString`.
pub fn iso_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

pub fn assemble(repo: &str, commit_sha: &str, fixture_manifest: &Value, runs: Vec<Value>) -> Result<Value> {
    let name = fixture_manifest
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| anyhow!("the fixture's .fixture.json has no name"))?;
    // A fixture with no version is 1.0; a number reads as JavaScript writes it (2.0 is "2").
    let version = match fixture_manifest.get("version") {
        None | Some(Value::Null) => "1.0".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Some(other) => other.to_string(),
    };
    let (version_number, runs) = format_for(runs);
    Ok(json!({
        "format": BUNDLE_FORMAT,
        "formatVersion": version_number,
        "fixture": { "repo": repo, "commitSha": commit_sha, "name": name, "version": version, "manifest": fixture_manifest },
        "runs": runs,
    }))
}

/// The oldest format that carries what the runs do, so an older site keeps taking them. Why: #3397, #3832.
fn format_for(runs: Vec<Value>) -> (u64, Vec<Value>) {
    match ran::without_ran_with(runs) {
        Err(runs) => (BUNDLE_FORMAT_VERSION, runs),
        Ok(runs) => format_before_ran_with(runs),
    }
}

/// Why: #3994.
fn has_not_graded(runs: &[Value]) -> bool {
    runs.iter().filter_map(|r| r["criteria"].as_array()).flatten().any(|c| c[NOT_GRADED] == true)
}

fn format_before_ran_with(runs: Vec<Value>) -> (u64, Vec<Value>) {
    if has_not_graded(&runs) {
        return (BUNDLE_FORMAT_VERSION_NOT_GRADED, runs);
    }
    match without_isolation(runs) {
        Err(runs) => (isolation::ISOLATION_SINCE, runs),
        Ok(runs) => format_before_isolation(runs),
    }
}

/// `Err` hands the runs back as they are: format 8. Why: #3832.
fn without_isolation(mut runs: Vec<Value>) -> std::result::Result<Vec<Value>, Vec<Value>> {
    if runs.iter().any(|r| r.get("isolation").is_some_and(|v| !v.is_null())) {
        return Err(runs);
    }
    for run in runs.iter_mut().filter_map(Value::as_object_mut) {
        run.remove("isolation");
    }
    Ok(runs)
}

fn format_before_isolation(runs: Vec<Value>) -> (u64, Vec<Value>) {
    match without_hardware(runs) {
        Err(runs) => (BUNDLE_FORMAT_VERSION_HARDWARE, runs),
        Ok(runs) => match without_criteria(runs) {
            Ok(runs) => format_before_criteria(runs),
            Err(runs) => (BUNDLE_FORMAT_VERSION_CRITERIA, runs),
        },
    }
}

/// `Err` hands the runs back as they are: format 7. Why: #3397.
fn without_hardware(mut runs: Vec<Value>) -> std::result::Result<Vec<Value>, Vec<Value>> {
    let unknown = darkmux_types::Hardware::Unknown.as_str();
    let says = |stack: &Value| stack["hardware"] == unknown || !stack["servedModel"].is_null() || !stack["effort"].is_null();
    if runs.iter().any(|r| says(&r["stack"])) {
        return Err(runs);
    }
    for stack in runs.iter_mut().filter_map(|r| r.get_mut("stack").and_then(Value::as_object_mut)) {
        for k in HARDWARE_KEYS {
            stack.remove(k);
        }
    }
    Ok(runs)
}

fn format_before_criteria(mut runs: Vec<Value>) -> (u64, Vec<Value>) {
    if runs.iter().any(|r| r.get("workloadSha256").is_some_and(|v| !v.is_null())) {
        return (BUNDLE_FORMAT_VERSION_WORKLOAD, runs);
    }
    let carries = |r: &Value| {
        !r["stack"]["maxCompletionTokens"].is_null()
            || ["fieldsCorrect", "fieldsExpected", "fieldsMissed"].iter().any(|k| !r["detail"]["verify"][*k].is_null())
    };
    if runs.iter().any(carries) {
        return (BUNDLE_FORMAT_VERSION_FIELDS, runs);
    }
    for r in &mut runs {
        if let Some(stack) = r.get_mut("stack").and_then(Value::as_object_mut) {
            stack.remove("maxCompletionTokens");
        }
        if let Some(v) = r.pointer_mut("/detail/verify").and_then(Value::as_object_mut) {
            for k in ["fieldsCorrect", "fieldsExpected", "fieldsMissed"] {
                v.remove(k);
            }
        }
    }
    (BUNDLE_FORMAT_VERSION_BEFORE_FIELDS, runs)
}

/// `Err` hands the runs back as they are: format 6. Why: #3386.
fn without_criteria(mut runs: Vec<Value>) -> std::result::Result<Vec<Value>, Vec<Value>> {
    if runs.iter().any(|r| r.get("criteria").is_some_and(|v| !v.is_null())) {
        return Err(runs);
    }
    for run in runs.iter_mut().filter_map(Value::as_object_mut) {
        run.remove("criteria");
    }
    Ok(runs)
}

/// What the site's `parseBundle` would refuse, by where. The site stays the authority. Why: #3342.
pub fn site_refusals(bundle: &Value) -> Vec<String> {
    let forms = Forms::new();
    let mut r = Refusals::default();
    let f = &bundle["fixture"];
    r.text(&f["repo"], "fixture.repo", 200, Some(&forms.repo), false);
    r.text(&f["commitSha"], "fixture.commitSha", 200, Some(&forms.hex40), false);
    r.text(&f["name"], "fixture.name", 60, None, false);
    r.text(&f["version"], "fixture.version", 200, Some(&forms.semverish), false);
    let version = bundle["formatVersion"].as_u64().filter(|v| (1..=BUNDLE_FORMAT_VERSION).contains(v));
    if version.is_none() {
        r.errs.push(format!("formatVersion: the site reads versions 1 to {BUNDLE_FORMAT_VERSION}"));
    }
    match (bundle.get(unshared::UNSHARED).is_some(), version.unwrap_or(BUNDLE_FORMAT_VERSION) >= ran::RAN_SINCE) {
        (true, false) => r.errs.push(format!("unshared: unknown key below format {}", ran::RAN_SINCE)),
        (false, true) => r.errs.push("unshared: missing (use null when not counted)".to_string()),
        _ => {}
    }
    let runs = bundle["runs"].as_array().cloned().unwrap_or_default();
    let mut keys = BTreeSet::new();
    for (i, run) in runs.iter().enumerate() {
        if !keys.insert(run["key"].as_str().unwrap_or_default().to_string()) {
            r.numbers.push(format!("runs[{i}]: the same run twice"));
        }
        r.run(i, run, version.unwrap_or(BUNDLE_FORMAT_VERSION), &forms);
        r.hardware(i, &run["stack"], version.unwrap_or(BUNDLE_FORMAT_VERSION), &forms);
        r.isolation(i, run, version.unwrap_or(BUNDLE_FORMAT_VERSION), &forms);
        r.ran(i, run, version.unwrap_or(BUNDLE_FORMAT_VERSION));
    }
    let mut errs = r.errs;
    errs.extend(r.numbers);
    if runs.is_empty() || runs.len() > 500 {
        errs.push("runs: 1 to 500 runs a bundle".to_string());
    }
    if serde_json::to_string(&f["manifest"]).map_or(0, |t| t.len()) > 64 * 1024 {
        errs.push("fixture.manifest: larger than 64 KB".to_string());
    }
    errs
}

struct Forms {
    semverish: regex::Regex,
    hex64: regex::Regex,
    hex40: regex::Regex,
    commit: regex::Regex,
    repo: regex::Regex,
    apple: regex::Regex,
    os: regex::Regex,
    model_id: regex::Regex,
    cluster: regex::Regex,
    /// The site's `STACK_TEXT`; its no-double-space lookahead is a space one allowed character must follow.
    stack_text: regex::Regex,
    /// The site's `noLinks`. Why: #3399.
    link: regex::Regex,
}

impl Forms {
    fn new() -> Self {
        let re = |p: &str| regex::Regex::new(p).expect("valid pattern");
        Forms {
            semverish: re(r"^[0-9A-Za-z.+-]{1,40}$"),
            hex64: re(r"^[0-9a-f]{64}$"),
            hex40: re(r"^[0-9a-f]{40}$"),
            commit: re(r"^[0-9a-f]{7,40}$"),
            repo: re(r"^[A-Za-z0-9-]{1,39}/[A-Za-z0-9._-]{1,100}$"),
            apple: re(r"^Apple M\d{1,2}(?: (?:Pro|Max|Ultra))?$"),
            os: re(r"^(?:macOS \d[0-9.]*|Omarchy\b[^\n]*)$"),
            model_id: re(r"^[A-Za-z]{1,20}\d{1,3},\d{1,3}$"),
            cluster: re(r"^[A-Z][A-Za-z]{0,19}$"),
            stack_text: re(r"^[A-Za-z0-9](?:[A-Za-z0-9._:/@()+,-]| [A-Za-z0-9._:/@()+,-])*$"),
            link: re(r"(?i)://|(?-u:\b)www\.|[^\s@]+@[^\s@]+\.[A-Za-z]{2,}"),
        }
    }
}

#[derive(Default)]
struct Refusals {
    errs: Vec<String>,
    numbers: Vec<String>,
}

impl Refusals {
    /// The site's `hardwareFields`: every run carries all three from 7 on, none below. Why: #3397.
    fn hardware(&mut self, i: usize, stack: &Value, version: u64, forms: &Forms) {
        let st = |k: &str| format!("runs[{i}].stack.{k}");
        if version < BUNDLE_FORMAT_VERSION_HARDWARE {
            for k in HARDWARE_KEYS.iter().filter(|k| stack.get(**k).is_some()) {
                self.errs.push(format!("{}: unknown key below format {BUNDLE_FORMAT_VERSION_HARDWARE}", st(k)));
            }
            return;
        }
        let tokens = <darkmux_types::Hardware as darkmux_types::config_enum::ConfigEnum>::TOKENS;
        match stack.get("hardware") {
            Some(Value::String(h)) if tokens.contains(&h.as_str()) => {}
            _ => self.errs.push(format!(
                "{}: expected {}",
                st("hardware"),
                tokens.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(" or ")
            )),
        }
        for (k, max) in [("servedModel", 200), ("effort", MAX_EFFORT)] {
            match stack.get(k) {
                None => self.errs.push(format!("{}: missing (use null when not reported)", st(k))),
                Some(v) => self.stack_text(v, &st(k), max, Some(&forms.stack_text), forms),
            }
        }
    }

    /// The site's `stackText`. Why: #3399.
    fn stack_text(&mut self, v: &Value, at: &str, max: usize, form: Option<&regex::Regex>, forms: &Forms) {
        let before = self.errs.len();
        self.text(v, at, max, form, true);
        if self.errs.len() == before && v.as_str().is_some_and(|s| forms.link.is_match(s)) {
            self.errs.push(format!("{at}: looks like a link or an email address; leave them out"));
        }
    }

    fn text(&mut self, v: &Value, at: &str, max: usize, form: Option<&regex::Regex>, nullable: bool) {
        match v {
            Value::Null if nullable => {}
            Value::String(s) if !s.trim().is_empty() => {
                if s.encode_utf16().count() > max {
                    self.errs.push(format!("{at}: longer than {max}"));
                } else if form.is_some_and(|f| !f.is_match(s)) {
                    self.errs.push(format!("{at}: not in the form the site takes ({s})"));
                }
            }
            _ => self.errs.push(format!("{at}: expected a string{}", if nullable { " or null" } else { "" })),
        }
    }

    fn run(&mut self, i: usize, r: &Value, version: u64, forms: &Forms) {
        let at = |k: &str| format!("runs[{i}].{k}");
        self.text(&r["darkmuxVersion"], &at("darkmuxVersion"), 200, Some(&forms.semverish), true);
        self.text(&r["darkmuxCommit"], &at("darkmuxCommit"), 200, Some(&forms.commit), true);
        let s = &r["stack"];
        let st = |k: &str| format!("runs[{i}].stack.{k}");
        self.text(&s["chip"], &st("chip"), 200, Some(&forms.apple), version >= ran::RAN_SINCE);
        self.stack_text(&s["accelerator"], &st("accelerator"), 32, None, forms);
        self.text(&s["os"], &st("os"), 80, Some(&forms.os), true);
        for k in ["engine", "engineBackend"] {
            self.stack_text(&s[k], &st(k), 80, None, forms);
        }
        self.text(&s["engineVersion"], &st("engineVersion"), 80, None, true);
        self.stack_text(&s["model"], &st("model"), 200, None, forms);
        self.text(&s["weightsHash"], &st("weightsHash"), 200, Some(&forms.hex64), true);
        self.stack_text(&s["quant"], &st("quant"), 40, None, forms);
        self.text(&s["modelId"], &st("modelId"), 40, Some(&forms.model_id), true);
        if let Some(clusters) = s["cpuCores"].as_array() {
            if !(1..=4).contains(&clusters.len()) {
                self.errs.push(format!("{}: expected 1 to 4 CPU clusters, or null", st("cpuCores")));
            }
            for (j, c) in clusters.iter().enumerate() {
                self.text(&c["cluster"], &st(&format!("cpuCores[{j}].cluster")), 20, Some(&forms.cluster), false);
                if c["cores"].as_u64().is_none_or(|n| n > 1000) {
                    self.numbers.push(format!("{}: outside 0 to 1000", st(&format!("cpuCores[{j}].cores"))));
                }
            }
        }
        if s["gpuCores"].as_u64().is_some_and(|n| n > 1000) {
            self.numbers.push(format!("{}: outside 0 to 1000", st("gpuCores")));
        }
        for (k, max) in [("activeSeconds", MAX_SECONDS), ("tokensPerSecond", 100_000.0)] {
            if r[k].as_f64().is_some_and(|n| !(0.0..=max).contains(&n)) {
                self.numbers.push(format!("{}: outside 0 to {max}", at(k)));
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Stated {
    pub engine: Option<String>,
    pub engine_backend: Option<String>,
    pub engine_version: Option<String>,
    pub quant: Option<String>,
    pub weights_dir: Option<PathBuf>,
    /// Only to refuse it with the reason. Why: #1257.
    pub darkmux_version: Option<String>,
    pub commit: Option<String>,
    /// For a run whose recorded hardware is missing or wrong. Why: #3397.
    pub hardware: Option<darkmux_types::Hardware>,
}

#[derive(Debug)]
pub struct Built {
    pub bundle: Value,
    pub notes: Vec<String>,
    /// `owner/repo@sha7 (name version)`.
    pub fixture: String,
}

/// `site` is where the bundle goes: the runs it already has are not counted as left out.
pub fn gather(runs: &[String], stated: &Stated, site: &str, progress: &mut dyn FnMut(&str)) -> Result<Built> {
    gather_on(&Machine::here(site)?, runs, stated, &darkmux_types::config_access::flows_dir(), progress)
}

pub fn gather_on(machine: &Machine, runs: &[String], stated: &Stated, flows_dir: &Path, progress: &mut dyn FnMut(&str)) -> Result<Built> {
    refuse_repeats(runs)?;
    let inputs = read_runs(runs, flows_dir)?;
    let source = one_fixture(&inputs)?;
    let served = machine.served_all(&inputs, stated)?;
    let Bundled { runs: mut bundled, mut notes, starts } = bundle_all(machine, &inputs, &served, stated, progress)?;
    let (repo, commit_sha, fixture_manifest) = fixture_at(&source, &starts, stated.commit.as_deref())?;
    let (workloads, proved) = proven_workloads(&source, &commit_sha, &fixture_manifest, &inputs)?;
    notes.extend(proved);
    name_eval_workloads(&mut bundled, &workloads);
    notes.extend(share_criteria(&mut bundled, &inputs, &workloads));
    notes.extend(share_isolation(&mut bundled, &inputs, &workloads));
    let marks: Vec<Vec<String>> = bundled.iter().map(ran::marks_of).collect();
    let mut bundle = assemble(&repo, &commit_sha, &fixture_manifest, bundled)?;
    notes.extend(mark_notes(&bundle, &inputs, &marks));
    notes.extend(unshared::add(&mut bundle, unshared::count(&machine.ledger, flows_dir, &inputs)));
    refuse_unshareable_bundle(&bundle, &machine.identifying)?;
    notes.extend(format_note(&bundle));
    Ok(Built { fixture: fixture_label(&repo, &commit_sha, &bundle), bundle, notes })
}

/// A mark an older format has no key for is said to the submitter only. Why: #1257.
fn mark_notes(bundle: &Value, inputs: &[Input], marks: &[Vec<String>]) -> Vec<String> {
    let said = match bundle["formatVersion"].as_u64().unwrap_or_default() {
        ran::RAN_SINCE => "the bundle marks that".to_string(),
        version => format!("a format {version} bundle has no mark for that"),
    };
    let of_run = |(input, marks): (&Input, &Vec<String>)| {
        (!marks.is_empty()).then(|| format!("{}: {}: {said}", input.run_id, marks.join("; ")))
    };
    inputs.iter().zip(marks).filter_map(of_run).collect()
}

fn format_note(bundle: &Value) -> Option<String> {
    let (version, why) = match bundle["formatVersion"].as_u64()? {
        BUNDLE_FORMAT_VERSION => (BUNDLE_FORMAT_VERSION, "it says what each run ran with"),
        BUNDLE_FORMAT_VERSION_NOT_GRADED => (BUNDLE_FORMAT_VERSION_NOT_GRADED, "a criterion was not graded"),
        isolation::ISOLATION_SINCE => (isolation::ISOLATION_SINCE, "it records where each run's work ran (its sandbox and runtimes)"),
        BUNDLE_FORMAT_VERSION_HARDWARE => (BUNDLE_FORMAT_VERSION_HARDWARE, "a run names the model that answered it, its effort, or unknown hardware"),
        _ => return None,
    };
    Some(format!("the bundle is format {version}, since {why}: a site that reads formats up to {} refuses it", version - 1))
}

fn refuse_unshareable_bundle(bundle: &Value, identifying: &[String]) -> Result<()> {
    refuse_identifying(bundle, identifying)?;
    refuse_unshareable(bundle)
}

fn fixture_label(repo: &str, commit_sha: &str, bundle: &Value) -> String {
    let f = &bundle["fixture"];
    format!(
        "{repo}@{} ({} {})",
        &commit_sha[..7],
        f["name"].as_str().unwrap_or_default(),
        f["version"].as_str().unwrap_or_default()
    )
}

struct Bundled {
    runs: Vec<Value>,
    notes: Vec<String>,
    starts: Vec<Option<u64>>,
}

fn bundle_all(
    machine: &Machine,
    inputs: &[Input],
    served: &[ServedBy],
    stated: &Stated,
    progress: &mut dyn FnMut(&str),
) -> Result<Bundled> {
    let mut caches = Caches::default();
    let mut out = Bundled { runs: Vec::new(), notes: Vec::new(), starts: Vec::new() };
    for (input, by) in inputs.iter().zip(served) {
        let (run, note) = machine.bundle_one(input, by, stated, &mut caches, progress)?;
        out.starts.push(input.started());
        out.runs.push(run);
        out.notes.push(note);
        // Said for the submitter to weigh, never refused. Why: #3397.
        if let Some(check) = hardware_check(by.hardware, &input.stats) {
            out.notes.push(format!("{}: check the hardware: {check}", input.run_id));
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServedBy {
    pub hardware: darkmux_types::Hardware,
    pub provider: Option<String>,
    pub lmstudio: bool,
    /// The snapshot's value, when `--hardware` corrected it.
    pub corrected: Option<darkmux_types::Hardware>,
    /// The run recorded no answer, and today's profile gave this one.
    pub as_of_now: bool,
}

impl ServedBy {
    fn fixed(hardware: darkmux_types::Hardware, provider: Option<String>, lmstudio: bool) -> Self {
        ServedBy { hardware, provider, lmstudio, corrected: None, as_of_now: false }
    }
}

/// THE precedence for one run's hardware: what darkmux knows itself, then `--hardware`, then the snapshot.
/// `dispatched` keeps its namespace, which picks the entries. `current` are today's for a run from before the
/// snapshot. Why: #3397, #3644.
pub fn served_by(
    run_id: &str,
    dispatched: &str,
    snapshot: Option<&[crate::lab::manifest::ModelHardware]>,
    current: &[darkmux_types::ProfileModel],
    flag: Option<darkmux_types::Hardware>,
) -> std::result::Result<ServedBy, String> {
    let model_id = model_id_from(Some(dispatched)).unwrap_or_default();
    let entries = snapshot.map(|s| crate::lab::manifest::snapshot_matches(s, dispatched)).unwrap_or_default();
    let known: Vec<Known> = match (entries.is_empty(), current.is_empty()) {
        (false, _) => entries.iter().map(|e| known_from_snapshot(e)).collect(),
        (true, _) if loaded_by_this_darkmux(dispatched, current) => vec![Known::AsOfNow(loaded_by_darkmux())],
        (true, false) => current.iter().map(known_from_today).collect(),
        (true, true) => vec![Known::Unlisted],
    };
    let answers = known.into_iter().map(|k| served_by_entry(run_id, &model_id, k, flag)).collect();
    one_answer(run_id, &model_id, answers, flag.is_some())
}

/// A run that recorded which engine darkmux managed for it needs nobody else's word. Why: #3397.
fn served_by_recorded_engine(run_id: &str, dispatched: &str, flag: Option<darkmux_types::Hardware>) -> std::result::Result<ServedBy, String> {
    fixed_against_flag(run_id, &model_id_from(Some(dispatched)).unwrap_or_default(), loaded_by_darkmux(), flag)
}

/// darkmux's own name for a model it loaded, unless the profile has an endpoint's model of that whole name: another
/// Mac's darkmux names its own the same way, so this is never more than today's answer. Why: #3397.
fn loaded_by_this_darkmux(dispatched: &str, current: &[darkmux_types::ProfileModel]) -> bool {
    let whole = |m: &darkmux_types::ProfileModel| !m.is_managed() && (m.id == dispatched || m.identifier.as_deref() == Some(dispatched));
    dispatched.starts_with("darkmux:") && !current.iter().any(whole)
}

/// The same rule as the run's snapshot, so the two pick the same entry. Why: #3644.
pub fn profile_models_named(models: &[darkmux_types::ProfileModel], dispatched: &str) -> Vec<darkmux_types::ProfileModel> {
    let managed = |m: &darkmux_types::ProfileModel| m.is_managed();
    // A managed Flint server answers to `flint` whatever its model's id.
    let flint = |m: &darkmux_types::ProfileModel| {
        m.endpoint.as_ref().is_some_and(|e| {
            e.kind() == Ok(darkmux_types::EndpointKind::Managed(darkmux_types::ManagedBackend::Flint))
        })
    };
    let names = |m: &darkmux_types::ProfileModel, id: &str| {
        m.id == id || m.identifier.as_deref() == Some(id) || (id == darkmux_profiles::engine::flint::SERVED_NAME && flint(m))
    };
    crate::lab::manifest::by_wire_name(models, dispatched, names, managed)
        .into_iter()
        .cloned()
        .collect()
}

/// With a flag, the models it does not contradict decide; without one, all must agree. Why: #3644.
fn one_answer(
    run_id: &str,
    model_id: &str,
    mut answers: Vec<std::result::Result<ServedBy, String>>,
    flagged: bool,
) -> std::result::Result<ServedBy, String> {
    if answers.len() == 1 {
        return answers.remove(0);
    }
    let mut ok = Vec::new();
    let mut first_refusal = None;
    for answer in answers {
        match answer {
            Ok(by) => ok.push(by),
            Err(why) => {
                first_refusal.get_or_insert(why);
            }
        }
    }
    match first_refusal {
        Some(why) if ok.is_empty() => Err(why),
        Some(_) if !flagged => Err(ambiguous(run_id, model_id)),
        _ => merged(&ok).ok_or_else(|| ambiguous(run_id, model_id)),
    }
}

/// LM Studio's provenance only when every one is a managed model. Why: #3644.
fn merged(answers: &[ServedBy]) -> Option<ServedBy> {
    let first = answers.first()?;
    let all = |same: &dyn Fn(&ServedBy) -> bool| answers.iter().all(same);
    all(&|a| a.hardware == first.hardware).then(|| ServedBy {
        hardware: first.hardware,
        provider: all(&|a| a.provider == first.provider).then(|| first.provider.clone()).flatten(),
        lmstudio: all(&|a| a.lmstudio),
        corrected: all(&|a| a.corrected == first.corrected).then_some(first.corrected).flatten(),
        as_of_now: answers.iter().any(|a| a.as_of_now),
    })
}

fn ambiguous(run_id: &str, model_id: &str) -> String {
    format!(
        "{run_id}: {model_id} names more than one model of the run's profile, and they do not agree on which machine \
         served it. Pass --hardware submitting-machine (this machine served it) or --hardware unknown (another \
         machine did); --hardware applies to every run of a submit, so submit this run in a `lab submit` of its own"
    )
}

fn served_by_entry(
    run_id: &str,
    model_id: &str,
    known: Known,
    flag: Option<darkmux_types::Hardware>,
) -> std::result::Result<ServedBy, String> {
    match known {
        Known::Fixed(fixed) => fixed_against_flag(run_id, model_id, fixed, flag),
        Known::AsOfNow(by) => Ok(match flag {
            Some(f) if f != by.hardware => ServedBy::fixed(f, None, false),
            told => ServedBy { as_of_now: told.is_none(), ..by },
        }),
        Known::Endpoint { recorded, endpoint } => endpoint_hardware(run_id, model_id, recorded, endpoint, flag),
        Known::Unlisted => flag.map(|f| ServedBy::fixed(f, None, false)).ok_or_else(|| unlisted(run_id, model_id)),
    }
}

fn unlisted(run_id: &str, model_id: &str) -> String {
    format!(
        "{run_id}: nothing says which machine served {model_id}: the run did not record it, and the run's profile does \
         not list that model today. Pass --hardware submitting-machine (this machine served it) or --hardware unknown \
         (another machine did); --hardware applies to every run of a submit"
    )
}

enum Known {
    /// Not the operator's to change. Why: #3397.
    Fixed(ServedBy),
    /// Today's answer, which the operator can overrule.
    AsOfNow(ServedBy),
    Endpoint { recorded: Option<darkmux_types::Hardware>, endpoint: Option<String> },
    /// Only the operator can say. Why: #3397.
    Unlisted,
}

fn known_from_snapshot(e: &crate::lab::manifest::ModelHardware) -> Known {
    use crate::lab::manifest::HardwareFrom;
    use darkmux_types::Hardware;
    match e.from {
        HardwareFrom::Managed => Known::Fixed(ServedBy::fixed(Hardware::SubmittingMachine, None, true)),
        HardwareFrom::Provider => Known::Fixed(ServedBy::fixed(Hardware::Unknown, e.provider.clone(), false)),
        HardwareFrom::Endpoint => Known::Endpoint { recorded: e.hardware, endpoint: e.endpoint.clone() },
    }
}

fn loaded_by_darkmux() -> ServedBy {
    ServedBy::fixed(darkmux_types::Hardware::SubmittingMachine, None, true)
}

/// For a run from before the snapshot, as darkmux 5.16 did. An endpoint's declaration today was not the run's.
/// Why: #3397, #3999.
fn known_from_today(current: &darkmux_types::ProfileModel) -> Known {
    use darkmux_types::{Hardware, HardwareBasis};
    let endpoint = current.endpoint.as_ref();
    match endpoint.map_or(HardwareBasis::Managed, |e| e.hardware_basis()) {
        HardwareBasis::Managed => Known::AsOfNow(loaded_by_darkmux()),
        HardwareBasis::Provider(p) => {
            let hosted = ServedBy::fixed(Hardware::Unknown, Some(p.name.to_string()), false);
            Known::Fixed(ServedBy { as_of_now: true, ..hosted })
        }
        _ => Known::Endpoint { recorded: None, endpoint: endpoint.and_then(|e| e.named_id()).map(str::to_string) },
    }
}

fn fixed_against_flag(
    run_id: &str,
    model_id: &str,
    fixed: ServedBy,
    flag: Option<darkmux_types::Hardware>,
) -> std::result::Result<ServedBy, String> {
    match flag {
        Some(f) if f != fixed.hardware => Err(format!(
            "{run_id}: --hardware {} contradicts what darkmux knows: {} served {model_id}, so its hardware is {}. \
             --hardware applies to every run of a submit: submit the runs that need it in one `lab submit`, and \
             this run in another without it",
            f.as_str(),
            fixed.provider.as_deref().unwrap_or("LM Studio on the submitting machine"),
            fixed.hardware.as_str()
        )),
        _ => Ok(fixed),
    }
}

/// The flag never downgrades a recorded `unknown` to `submitting-machine`. Why: #3399.
fn endpoint_hardware(
    run_id: &str,
    model_id: &str,
    recorded: Option<darkmux_types::Hardware>,
    endpoint: Option<String>,
    flag: Option<darkmux_types::Hardware>,
) -> std::result::Result<ServedBy, String> {
    use darkmux_types::Hardware::{SubmittingMachine, Unknown};
    let id = endpoint.unwrap_or_else(|| "<id>".to_string());
    match (flag, recorded) {
        (Some(SubmittingMachine), Some(Unknown)) => Err(format!(
            "{run_id}: --hardware submitting-machine contradicts the run's own record: endpoint `{id}` said another \
             machine served {model_id} (`unknown`) when the run started. The flag may mark a run as served elsewhere, \
             never the reverse; submit this run in another `lab submit` without --hardware"
        )),
        (Some(f), r) => Ok(ServedBy { corrected: r.filter(|r| *r != f), ..ServedBy::fixed(f, None, false) }),
        (None, Some(r)) => Ok(ServedBy::fixed(r, None, false)),
        (None, None) => {
            Err(format!(
                "{run_id}: {model_id} was served by endpoint `{id}`, and the run did not record which machine served it \
                 (it ran before darkmux recorded that, or the endpoint declared none). Pass --hardware submitting-machine \
                 (this machine served it) or --hardware unknown (another machine did); for later runs, set \
                 \"hardware\" on endpoints.{id} in profiles.json"
            ))
        }
    }
}

/// A note, never a refusal (#3402). The reading is the whole machine's, so a hosted run that overlapped a
/// local one can misfire. Why: #3953.
pub fn hardware_check(hardware: darkmux_types::Hardware, stats: &Value) -> Option<String> {
    let duty = machine_reading(stats, "gpu_duty_pct")?;
    let busy = stats.get("samples_busy").and_then(Value::as_u64)?;
    let watts = |key: &str| machine_reading(stats, key);
    let (line, idle_w) = (crate::lab::stats::BUSY_GPU_PCT, crate::lab::stats::IDLE_GPU_W);
    match hardware {
        darkmux_types::Hardware::SubmittingMachine if busy == 0 && watts("gpu_w_max").is_some_and(|w| w <= idle_w) => Some(format!(
            "stated as served on the submitting machine (submitting-machine), but this machine's GPU stayed idle through the run (no sample at or above {line}% GPU or above {idle_w} W)"
        )),
        darkmux_types::Hardware::Unknown => watts("gpu_w_busy").filter(|w| *w > idle_w).map(|w| {
            format!("stated as served elsewhere (unknown), but this machine's GPU was busy for {duty}% of the run, at {w} W")
        }),
        _ => None,
    }
}

/// `this_machine` is where `run stats` keeps it for a run another machine served. Why: #3644.
fn machine_reading(stats: &Value, key: &str) -> Option<f64> {
    stats.pointer(&format!("/this_machine/{key}")).and_then(Value::as_f64).or_else(|| stats.get(key).and_then(Value::as_f64))
}

/// Why: #3361.
fn name_eval_workloads(bundled: &mut [Value], workloads: &[EvalWorkload]) {
    for (run, w) in bundled.iter_mut().zip(workloads) {
        run["workloadPath"] = json!(w.path);
        run["workloadSha256"] = json!(w.sha256);
        // The same document, whatever line ends the grader read.
        if !run[ran::GRADER].is_null() {
            run[ran::GRADER] = json!(w.sha256);
        }
    }
}

/// Why: #3994.
fn share_criteria(bundled: &mut [Value], inputs: &[Input], workloads: &[EvalWorkload]) -> Vec<String> {
    let mut notes = Vec::new();
    for ((run, input), w) in bundled.iter_mut().zip(inputs).zip(workloads) {
        say_what_was_not_graded(run, &serde_json::from_slice(&w.doc).unwrap_or_default());
        notes.extend(ungraded_criteria_note(&input.run_id, &run["criteria"]));
    }
    notes
}

/// Why: #3832.
fn share_isolation(bundled: &mut [Value], inputs: &[Input], workloads: &[EvalWorkload]) -> Vec<String> {
    let mut notes = Vec::new();
    for ((run, input), w) in bundled.iter_mut().zip(inputs).zip(workloads) {
        let doc: Option<Value> = serde_json::from_slice(&w.doc).ok();
        let mut why = Vec::new();
        run["isolation"] = isolation::isolation_from(&input.manifest, doc.as_ref(), &mut why);
        if !why.is_empty() {
            notes.push(format!("{}: {}", input.run_id, why.join("; ")));
        }
    }
    notes
}

/// Proven to be the eval's own at the fixture commit. Why: #3361.
struct EvalWorkload {
    path: String,
    sha256: String,
    doc: Vec<u8>,
}

fn refuse_repeats(runs: &[String]) -> Result<()> {
    if runs.is_empty() {
        bail!("name at least one lab run");
    }
    if let Some(twice) = runs.iter().enumerate().find_map(|(i, r)| runs[..i].contains(r).then_some(r)) {
        bail!("{twice} is named twice");
    }
    Ok(())
}

/// The fixture is a public repo's, so it is left out. The refusal says where, never what. Why: #3346.
fn refuse_identifying(bundle: &Value, names: &[String]) -> Result<()> {
    let mut found = Vec::new();
    names_in(&bundle["runs"], "bundle.runs", names, &mut found);
    if !found.is_empty() {
        bail!(
            "the bundle would carry something that identifies this machine or you (its serial, hardware id, host or user name), which is never shared; found at {}",
            found.join(", ")
        );
    }
    Ok(())
}

fn refuse_unshareable(bundle: &Value) -> Result<()> {
    let mut paths = Vec::new();
    paths_in(bundle, "bundle", &mut paths);
    if !paths.is_empty() {
        bail!("the bundle would carry a file path, which is never shared; found at {}", paths.join(", "));
    }
    let refused = site_refusals(bundle);
    if !refused.is_empty() {
        bail!("the site would refuse this bundle:\n  {}", refused.join("\n  "));
    }
    Ok(())
}

struct Input {
    run_id: String,
    dir: PathBuf,
    /// What its dispatches recorded of the role. Why: #3775.
    roles: Vec<darkmux_flow::payload::DispatchRoleInputs>,
    manifest: Value,
    stats: Value,
    ending: Ending,
    broken_replies: u32,
}

impl Input {
    /// Why: #3999.
    fn passed(&self) -> bool {
        self.ending.is_graded() && passed_from(&self.manifest)
    }

    /// Every model its replies named, a withheld one as `None`; nothing when none did. Why: #3397.
    fn answered(&self, why: &mut Vec<String>) -> Option<Vec<Option<String>>> {
        let trajectory = std::fs::read_to_string(self.dir.join(darkmux_trajectory::TRAJECTORY_FILE)).unwrap_or_default();
        let mut names = crate::lab::manifest::served_models_in(&trajectory);
        names.extend(self.manifest.get("served_model").and_then(Value::as_str).map(str::to_string));
        let ids: BTreeSet<String> = names.iter().filter_map(|n| model_id_from(Some(n))).collect();
        let mut names: Vec<Option<String>> = ids.into_iter().map(|n| model_name("servedModel", Some(n), why)).collect();
        names.sort();
        if names.len() > 1 {
            let list = names.iter().map(|n| n.as_deref().unwrap_or(ran::WITHHELD)).collect::<Vec<_>>().join(", ");
            why.push(format!("MORE THAN ONE MODEL answered this run: {list}"));
        }
        (!names.is_empty()).then_some(names)
    }

    fn completed(&self) -> bool {
        self.manifest.get("ok") == Some(&Value::Bool(true))
    }

    fn started(&self) -> Option<u64> {
        self.stats.get("started_at_unix_ms").and_then(Value::as_u64)
    }

    /// As the run recorded it: one darkmux manages. Why: #1257.
    fn engine(&self) -> Option<darkmux_types::ManagedBackend> {
        ran::recorded_ran_with(&self.manifest)?.engine
    }

    /// What it recorded of the server darkmux started for its model. Why: #1257.
    fn server(&self) -> Option<darkmux_profiles::engine::model_folder::ServedModel> {
        ran::recorded_ran_with(&self.manifest)?.served
    }

    fn model_id(&self) -> Option<String> {
        model_id_from(self.stats.get("model").and_then(Value::as_str))
    }
}

/// Every run is checked first, so a refusal names them all.
fn read_runs(runs: &[String], flows_dir: &Path) -> Result<Vec<Input>> {
    let mut inputs = Vec::new();
    let mut refused = Vec::new();
    for run in runs {
        match read_run(run, flows_dir)? {
            Ok(input) => inputs.push(input),
            Err(why) => refused.push(why),
        }
    }
    if !refused.is_empty() {
        bail!("not submitted:\n  {}", refused.join("\n  "));
    }
    Ok(inputs)
}

struct Stats {
    roles: Vec<darkmux_flow::payload::DispatchRoleInputs>,
    value: Value,
}

fn stats_of(dir: &Path, flows_dir: &Path) -> Result<Stats> {
    let stats = crate::lab::stats::compute_from_dir(dir, flows_dir)?;
    Ok(Stats { roles: stats.roles.clone(), value: serde_json::to_value(stats)? })
}

/// Why a run cannot be shared, whatever else is in its bundle.
fn refusal_of(ending: &Ending, manifest: &Value, stats: &Value) -> Option<String> {
    end_refusal(ending, manifest, stats)
        .or_else(|| loop_changed(manifest))
        .or_else(|| regraded_by_another(manifest))
        // A verdict a regrade reached elsewhere is not the run's. Why: #3832.
        .or_else(|| isolation::regrade_moved(manifest))
}

fn read_run(run: &str, flows_dir: &Path) -> Result<std::result::Result<Input, String>> {
    let dir = crate::lab::inspect::resolve_run_dir(run);
    let run_id = dir.file_name().map_or_else(|| run.to_string(), |n| n.to_string_lossy().into_owned());
    let Ok(text) = std::fs::read_to_string(dir.join(crate::lab::manifest::MANIFEST_FILE)) else {
        let error = crate::lab::lifecycle::read(&dir).and_then(|l| l.error).map_or_else(String::new, |e| format!(": {e}"));
        return Ok(Err(format!("{run_id}: no manifest.json, so it ended before the eval ran{error}")));
    };
    let manifest: Value = serde_json::from_str(&text).with_context(|| format!("{run_id}: reading manifest.json"))?;
    let Stats { roles, value: stats } = match stats_of(&dir, flows_dir) {
        Ok(s) => s,
        Err(e) => return Ok(Err(format!("{run_id}: its numbers cannot be read ({e:#})"))),
    };
    let end = EndRecord::read(&dir, &manifest, stats.get("result").and_then(Value::as_str));
    let (ending, broken_replies) = (Ending::of(&end), end.broken_replies);
    Ok(match refusal_of(&ending, &manifest, &stats) {
        Some(why) => Err(format!("{run_id}: {why}")),
        None => Ok(Input { run_id, dir, roles, manifest, stats, ending, broken_replies }),
    })
}

fn one_fixture(inputs: &[Input]) -> Result<PathBuf> {
    let sources: BTreeSet<Option<String>> = inputs.iter().map(|i| fixture_field(&i.manifest, "source_path")).collect();
    let source = match sources.iter().next() {
        Some(Some(s)) if sources.len() == 1 => PathBuf::from(s),
        _ => bail!("submit runs of one fixture checkout at a time (each run's manifest names it)"),
    };
    Ok(source)
}

/// The site checks the version against its tag's commit, which nobody can state for a run. Why: #1257.
fn refuse_stated_version(stated: &Stated) -> Result<()> {
    if stated.darkmux_version.is_some() {
        bail!(
            "not submitted: --darkmux-version cannot make a run shareable: the evals site takes only a run that recorded \
             the tagged release that ran it, with its commit, and a typed version has none. Run it again with \
             darkmux 5.4 or later, which records this, and share that run"
        );
    }
    Ok(())
}

/// Why: #1257.
fn refuse_contradictions(inputs: &[Input], stated: &Stated) -> Result<()> {
    let refused: Vec<String> = inputs.iter().flat_map(|i| started::contradictions(i, stated)).collect();
    if !refused.is_empty() {
        bail!("not submitted:\n  {}", refused.join("\n  "));
    }
    Ok(())
}

/// Whatever its case and punctuation. Flint is the model `rec-mlx serve` runs, and goes by both names.
fn names_engine(typed: &str, engine: darkmux_types::ManagedBackend) -> bool {
    let plain = |name: &str| name.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
    let typed = plain(typed);
    let also: &[&str] = match engine {
        darkmux_types::ManagedBackend::Flint => &["rec", "recmlx"],
        other if other.starts_servers() => &[],
        _ => &["lms"],
    };
    typed == plain(engine.display()) || also.contains(&typed.as_str())
}

fn recorded_build(manifest: &Value) -> Option<darkmux_types::BuildInfo> {
    serde_json::from_value(manifest.get("darkmux")?.clone()).ok()
}

/// A provider's run takes none of these flags, so it does not count as a second model. Why: #3402.
fn refuse_stated_model(inputs: &[Input], served: &[ServedBy], stated: &Stated) -> Result<()> {
    if !stated.describes_a_model() {
        return Ok(());
    }
    let models: BTreeSet<Option<String>> =
        inputs.iter().zip(served).filter(|(_, by)| by.provider.is_none()).map(|(i, _)| i.model_id()).collect();
    if models.len() > 1 {
        bail!(
            "--engine, --engine-backend, --engine-version, --quant and --weights-dir describe one model; these runs used {}",
            models.iter().flatten().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    if models.is_empty() {
        let refused: Vec<String> = inputs.iter().zip(served).filter_map(|(i, by)| Some(provider_refusal(i, by.provider.as_deref()?))).collect();
        bail!("not submitted:\n  {}", refused.join("\n  "));
    }
    Ok(())
}

fn provider_refusal(input: &Input, provider: &str) -> String {
    format!(
        "{}: {provider} served {}, and darkmux names it itself: --engine, --engine-backend, --engine-version, --quant and --weights-dir describe a model this machine served; drop them",
        input.run_id,
        input.model_id().unwrap_or_default()
    )
}

impl Stated {
    fn describes_a_model(&self) -> bool {
        [
            self.engine.is_some(),
            self.engine_backend.is_some(),
            self.engine_version.is_some(),
            self.quant.is_some(),
            self.weights_dir.is_some(),
        ]
        .contains(&true)
    }
}

pub type ProvenanceOf = Box<dyn Fn(&str) -> Option<darkmux_profiles::engine::ModelProvenance>>;

pub struct Machine {
    /// Stands in for a run that recorded no machine, as no format before 10 can leave it out. Why: #1257.
    pub here: RunHardware,
    /// Today's profiles, for a run that recorded nothing of who served it.
    pub registry: Option<darkmux_types::ProfileRegistry>,
    pub provenance: ProvenanceOf,
    /// Where an engine darkmux starts finds a model now, for a run that did not record it. Why: #1257.
    pub folder_of: started::FolderOf,
    /// Read only to check the bundle against, never sent. Why: #3346.
    pub identifying: Vec<String>,
    pub ledger: unshared::Ledger,
}

/// Each name also counts by its own words: "Kain’s MacBook Pro" is named by "Kain" too. Why: #3346.
pub fn identifying_here(
    platform: Vec<String>,
    user: Option<String>,
    logname: Option<String>,
    home: Option<PathBuf>,
    real_name: Option<String>,
) -> Vec<String> {
    let home = home.and_then(|h| h.file_name().map(|n| n.to_string_lossy().into_owned()));
    let mut out = Vec::new();
    let whole = platform
        .into_iter()
        .chain([user, logname, home, real_name].into_iter().flatten());
    for name in whole.filter(|n| !n.trim().is_empty()) {
        for one in std::iter::once(name.trim().to_string()).chain(name_words(&name)) {
            if !out.contains(&one) {
                out.push(one);
            }
        }
    }
    out
}

/// Less the words Apple names its machines with, which name no person. Why: #3346.
fn name_words(name: &str) -> Vec<String> {
    const PRODUCT: [&str; 10] = [
        "macbook", "pro", "air", "max", "mac", "mini", "studio", "imac", "ultra", "local",
    ];
    name.split(|c: char| c.is_whitespace() || matches!(c, '-' | '_' | '.'))
        .map(|w| w.trim_end_matches("'s").trim_end_matches("\u{2019}s"))
        .filter(|w| {
            w.chars().count() >= 3
                && w.chars().any(char::is_alphabetic)
                && !PRODUCT.contains(&w.to_lowercase().as_str())
        })
        .map(str::to_string)
        .collect()
}

fn git_user_name() -> Option<String> {
    git_user_name_in(&std::env::current_dir().ok()?)
}

fn git_user_name_in(here: &std::path::Path) -> Option<String> {
    let out = darkmux_types::host_git::HostGit::trusted(here).output(&["config", "--get", "user.name"]).ok()?;
    user_name_from(out.status.success(), &out.stdout)
}

fn user_name_from(success: bool, stdout: &[u8]) -> Option<String> {
    let name = String::from_utf8_lossy(stdout).trim().to_string();
    (success && !name.is_empty()).then_some(name)
}

/// Apple Silicon results are the only ones the site takes.
pub fn refuse_other_chip(run_id: &str, chip: Option<&str>) -> Result<()> {
    match chip {
        Some(chip) if !chip.starts_with("Apple M") => bail!(
            "{run_id}: darkmux evals take Apple Silicon results only (macOS, or Omarchy Linux); this run ran on {chip}"
        ),
        _ => Ok(()),
    }
}

impl Machine {
    fn here(site: &str) -> Result<Self> {
        let platform = darkmux_platform::current();
        let lmstudio = darkmux_profiles::engine::lmstudio();
        Ok(Machine {
            here: RunHardware::of(platform),
            registry: darkmux_profiles::profiles::load_registry_quiet(None).ok().map(|l| l.registry),
            provenance: Box::new(move |model| lmstudio.provenance(model).ok().flatten()),
            folder_of: Box::new(|engine, id| started::folder_today(&darkmux_profiles::engine::flint::Rec::installed(), engine, id)),
            identifying: identifying_here(
                platform.identifying_strings(),
                std::env::var("USER").ok(),
                std::env::var("LOGNAME").ok(),
                dirs::home_dir(),
                git_user_name(),
            ),
            ledger: unshared::Ledger {
                runs_dir: darkmux_types::config_access::lab_dir(),
                site: upload::Origin::of(site)?.to_string(),
            },
        })
    }

    fn served_all(&self, inputs: &[Input], stated: &Stated) -> Result<Vec<ServedBy>> {
        refuse_stated_version(stated)?;
        refuse_contradictions(inputs, stated)?;
        let mut served = Vec::new();
        let mut refused = Vec::new();
        for input in inputs {
            match self.served_one(input, stated) {
                Ok(by) => served.push(by),
                Err(why) => refused.push(why),
            }
        }
        if !refused.is_empty() {
            bail!("not submitted:\n  {}", refused.join("\n  "));
        }
        refuse_stated_model(inputs, &served, stated)?;
        Ok(served)
    }

    fn served_one(&self, input: &Input, stated: &Stated) -> std::result::Result<ServedBy, String> {
        let dispatched = input.stats.get("model").and_then(Value::as_str).unwrap_or_default();
        if input.engine().is_some() {
            return served_by_recorded_engine(&input.run_id, dispatched, stated.hardware);
        }
        let snapshot = input
            .manifest
            .get("model_hardware")
            .and_then(|v| serde_json::from_value::<Vec<crate::lab::manifest::ModelHardware>>(v.clone()).ok());
        let current = self.profile_models(&input.manifest, dispatched);
        served_by(&input.run_id, dispatched, snapshot.as_deref(), &current, stated.hardware)
    }

    fn profile_models(&self, manifest: &Value, dispatched: &str) -> Vec<darkmux_types::ProfileModel> {
        let Some(profile) = self.registry.as_ref().and_then(|r| r.profiles.get(manifest.get("profile").and_then(Value::as_str)?)) else {
            return Vec::new();
        };
        profile_models_named(&profile.models, dispatched)
    }

    fn bundle_one(
        &self,
        input: &Input,
        served: &ServedBy,
        stated: &Stated,
        caches: &mut Caches,
        progress: &mut dyn FnMut(&str),
    ) -> Result<(Value, String)> {
        let mut why = Vec::new();
        let model_id = input.model_id().unwrap_or_default();
        let hardware = ran::recorded_hardware(&input.manifest).unwrap_or_else(|| self.here.clone());
        refuse_other_chip(&input.run_id, hardware.chip.as_deref())?;
        if let Some(was) = served.corrected {
            why.push(format!("--hardware {} corrects the recorded {}", served.hardware.as_str(), was.as_str()));
        }
        if served.as_of_now {
            why.push("the run did not record it, so which machine served it is as of today's profile".to_string());
        }
        // A provider's model has nothing on this machine to read or hash. Why: #3397.
        if let Some(p) = &served.provider {
            why.push(format!("hardware unknown: served by {p}"));
        }
        let EngineRead { engine, weights_hash } = match &served.provider {
            Some(p) => EngineRead { engine: EngineFields { engine: Some(p.clone()), ..Default::default() }, weights_hash: None },
            None => self.model_on_this_side(input, served, stated, caches, &model_id, &mut why, progress)?,
        };
        let ran_by = ran_by(&input.manifest, &mut why);
        let os = recorded_os(&input.manifest, &mut why);
        let answered = input.answered(&mut why);
        let stack = Stack {
            chip: hardware.chip,
            ram_gb: hardware.ram_gb,
            accelerator: hardware.accelerator,
            os,
            engine: engine.engine,
            engine_backend: engine.backend,
            engine_version: engine.version,
            model: model_name("model", (!model_id.is_empty()).then(|| model_id.clone()), &mut why),
            weights_hash,
            quant: engine.quant,
            context_length: recorded_n_ctx(&input.manifest, &mut why),
            cpu_cores: hardware.cpu_cores.into_iter().map(|c| (c.cluster, c.cores)).collect(),
            gpu_cores: hardware.gpu_cores,
            model_id: hardware.model_id,
            hardware: served.hardware,
            served_model: answered.as_ref().filter(|names| names.len() == 1).and_then(|names| names[0].clone()),
            effort: stack_string(
                "effort",
                input.manifest.get("effort").and_then(Value::as_str).map(str::to_string),
                MAX_EFFORT,
                &mut why,
            ),
        };
        let ran_with = ran::ran_with_from(&input.manifest, &self.identifying, &mut why);
        let mut run = bundle_run(&input.run_id, &input.manifest, &input.stats, &ran_by, &stack, &self.identifying);
        run["passed"] = json!(input.passed());
        run[ran::ENDING] = ran::ending_json(&input.ending, !ran_with.is_null(), input.completed());
        run[ran::BROKEN_REPLIES] = json!((!ran_with.is_null()).then_some(input.broken_replies));
        why.extend((input.broken_replies > 0).then(|| format!("the model server broke off {} of its replies, and the run went on", input.broken_replies)));
        run[ran::RAN_WITH] = ran_with;
        run[ran::SERVED_MODELS] = json!(answered);
        run[ran::STATED] = json!(said_by_the_user(input, served, stated));
        run[ran::READ_AT_SUBMIT] = json!(read_at_submit(input, served, stated, &stack));
        Ok((run, note_for(input, &model_id, &stack, &why)))
    }

    fn lmstudio_listing(
        &self,
        served: &ServedBy,
        stated: &Stated,
        caches: &mut Caches,
        model_id: &str,
        why: &mut Vec<String>,
    ) -> Option<darkmux_profiles::engine::ModelProvenance> {
        if stated.engine.is_some() {
            return None;
        }
        let provenance = served.lmstudio.then(|| caches.provenance(&self.provenance, model_id)).flatten();
        if provenance.is_none() {
            why.push("LM Studio does not list this model (pass --engine)".to_string());
        }
        provenance
    }

    /// Tensorfold and Flint are managed too, and LM Studio can list a model of the same name. Why: #1257.
    #[allow(clippy::too_many_arguments)]
    fn model_on_this_side(
        &self,
        input: &Input,
        served: &ServedBy,
        stated: &Stated,
        caches: &mut Caches,
        model_id: &str,
        why: &mut Vec<String>,
        progress: &mut dyn FnMut(&str),
    ) -> Result<EngineRead> {
        match self.server_of(input, served, stated) {
            started::Server::Started(server) => self.started_facts(server, input, stated, caches, model_id, why, progress),
            started::Server::LmStudio => self.lmstudio_facts(input, served, stated, caches, model_id, why, progress),
            started::Server::Unplaced => {
                why.push("the endpoint the run names is not in today's profiles, so its engine is unknown (pass --engine)".to_string());
                let nowhere = ServedBy { lmstudio: false, ..served.clone() };
                self.lmstudio_facts(input, &nowhere, stated, caches, model_id, why, progress)
            }
        }
    }

    /// Only a managed model's provenance is read (contract 1). Why: #3342.
    #[allow(clippy::too_many_arguments)]
    fn lmstudio_facts(
        &self,
        input: &Input,
        served: &ServedBy,
        stated: &Stated,
        caches: &mut Caches,
        model_id: &str,
        why: &mut Vec<String>,
        progress: &mut dyn FnMut(&str),
    ) -> Result<EngineRead> {
        let provenance = self.lmstudio_listing(served, stated, caches, model_id, why);
        let weights_path = stated.weights_dir.clone().or_else(|| provenance.as_ref().and_then(|p| p.weights_path.clone()));
        let (weights_hash, weights_changed) = match &weights_path {
            Some(path) => {
                let read = caches.weights(path, &input.run_id, model_id, input.started(), why, progress);
                read_or_unknown(read, stated, why)?
            }
            None => {
                why.push("weights unknown (pass --weights-dir)".to_string());
                (None, None)
            }
        };
        Ok(EngineRead { engine: engine_of(input.engine(), stated, provenance.as_ref(), weights_changed, input.started(), why), weights_hash })
    }
}

fn ran_by(manifest: &Value, why: &mut Vec<String>) -> RanBy {
    let Some(b) = recorded_build(manifest) else {
        why.push("the run did not record which darkmux ran it, and the evals site takes only a run that names its tagged release".to_string());
        return RanBy::default();
    };
    RanBy { version: Some(b.version), commit: b.commit, build: b.build.map(build_word) }
}

/// Why: #3367.
fn recorded_os(manifest: &Value, why: &mut Vec<String>) -> Option<String> {
    let Some(name) = manifest.get("os").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        why.push("the run did not record its OS".to_string());
        return None;
    };
    os_the_site_takes(name, why)
}

/// A value the site refuses would fail the whole bundle; null is allowed. Why: #3399.
fn stack_string(key: &str, value: Option<String>, max: usize, why: &mut Vec<String>) -> Option<String> {
    let v = value?;
    let forms = Forms::new();
    let ok = v.encode_utf16().count() <= max && forms.stack_text.is_match(&v) && !forms.link.is_match(&v) && !looks_like_path(&v);
    if !ok {
        why.push(format!("{key} is not in the form the site takes ({v})"));
    }
    ok.then_some(v)
}

/// An endpoint can name its model by its own address, or by a key. The value is not repeated to the terminal.
/// Why: #3395.
fn model_name(key: &str, value: Option<String>, why: &mut Vec<String>) -> Option<String> {
    let value = value?;
    if names_a_machine_or_key(&value) {
        why.push(format!("{key} withheld: the model's name reads as an address or a key"));
        return None;
    }
    stack_string(key, Some(value), MAX_MODEL_NAME, why)
}

/// The evals site holds the same patterns, so they use only what its regular expressions read the same way.
fn names_a_machine_or_key(name: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    const FORMS: [&str; 10] = [
        r"://",
        r"(?:^|[^0-9a-z.-])(?:[0-9a-z-]+\.)+[a-z][0-9a-z-]*:(?:80|443|\d{4,5})(?:$|[^0-9a-z])",
        r"(?:^|[^0-9a-z.-])(?:localhost|(?:[0-9a-z-]+\.)+(?:local|localdomain|lan|internal|ts\.net))(?:[/:]|$)",
        r"(?:^|@)[a-z][0-9a-z-]*:\d{2,5}/",
        r"^[a-z_]+@[a-z]{5,}[0-9a-z]*(?:$|[/:])|@[a-z]{3,}(?:-[0-9a-z]+)+(?:$|[/:])|@(?:[0-9a-z-]+\.)+[a-z]{2,}(?:$|[/:])",
        r"(?:^|[^0-9.])\d{1,3}(?:\.\d{1,3}){3}(?:$|[^0-9.])",
        r"(?:^|[^0-9a-z])(?:[0-9a-f:]*::[0-9a-f:]*|(?:[0-9a-f]{1,4}:){7}[0-9a-f]{1,4})(?:$|[^0-9a-z])",
        r"(?:^|[^a-z0-9])sk-(?:(?:ant|proj|svcacct|admin|or-v1)-[a-z0-9_-]{8}|[a-z0-9_-]*[a-z0-9]{16})",
        r"(?:^|[^a-z0-9])(?:(?:hf|gh[opsur]|gsk|sk_live|sk_test)_[a-z0-9]{16}|github_pat_[a-z0-9_]{16}|akia[a-z0-9]{16}|aiza[a-z0-9_-]{30}|xox[abeprs]-[a-z0-9-]{10}|bearer [a-z0-9._-]{16})",
        r"(?:^|[^a-z0-9])eyj[a-z0-9_-]{8,}\.[a-z0-9_-]{8,}\.",
    ];
    RE.get_or_init(|| regex::Regex::new(&format!("(?i){}", FORMS.join("|"))).expect("valid pattern")).is_match(name)
}

/// The window the model was served with, else the one a single call planned by. Why: #1257.
fn recorded_n_ctx(manifest: &Value, why: &mut Vec<String>) -> Option<u64> {
    let served = ran::recorded_ran_with(manifest).and_then(|r| r.n_ctx_of(darkmux_crew::dispatch_record::ModelSeat::Primary));
    let n_ctx = served.or_else(|| manifest.get("n_ctx").and_then(Value::as_u64)).filter(|n| *n > 0);
    if n_ctx.is_none() {
        why.push("the run did not record its context window".to_string());
    }
    n_ctx
}

/// A name the site refuses would fail the whole bundle; null is allowed. Why: #3372.
fn os_the_site_takes(name: &str, why: &mut Vec<String>) -> Option<String> {
    let name = name.trim();
    if Forms::new().os.is_match(name) {
        Some(name.to_string())
    } else {
        why.push(format!("os is not in the form the site takes ({name})"));
        None
    }
}

/// The bundle's keys whose value the user typed, where the run or this machine could have said it. Why: #1257.
fn said_by_the_user(input: &Input, served: &ServedBy, stated: &Stated) -> Vec<&'static str> {
    let here = served.provider.is_none();
    let machine = ran::recorded_hardware(&input.manifest).is_none() && stated.hardware == Some(darkmux_types::Hardware::SubmittingMachine);
    [
        ("machine", machine),
        ("hardware", here && !served.lmstudio && stated.hardware.is_some()),
        ("engine", here && stated.engine.is_some()),
        ("engineBackend", here && stated.engine_backend.is_some()),
        ("engineVersion", here && stated.engine_version.is_some()),
        ("quant", here && stated.quant.is_some()),
        ("weightsHash", here && stated.weights_dir.is_some()),
    ]
    .into_iter()
    .filter_map(|(key, by_user)| by_user.then_some(key))
    .collect()
}

/// The keys whose value this submit read off this machine, as the run recorded none and nobody typed it. Why: #1257.
fn read_at_submit(input: &Input, served: &ServedBy, stated: &Stated, stack: &Stack) -> Vec<&'static str> {
    let machine = ran::recorded_hardware(&input.manifest).is_none() && stated.hardware != Some(darkmux_types::Hardware::SubmittingMachine);
    let engine = stated.engine.is_none() && input.engine().is_none() && (served.provider.is_none() || served.as_of_now);
    let recorded = input.server().unwrap_or_default();
    let read = |typed: &Option<String>, recorded: &Option<String>, sent: &Option<String>| typed.is_none() && recorded.is_none() && sent.is_some();
    [
        ("machine", machine),
        ("engine", engine && stack.engine.is_some()),
        ("engineBackend", read(&stated.engine_backend, &None, &stack.engine_backend)),
        ("engineVersion", read(&stated.engine_version, &recorded.engine_version, &stack.engine_version)),
        ("quant", read(&stated.quant, &recorded.quant, &stack.quant)),
        ("weightsHash", stated.weights_dir.is_none() && stack.weights_hash.is_some()),
    ]
    .into_iter()
    .filter_map(|(key, read)| read.then_some(key))
    .collect()
}

fn how_it_ended(input: &Input) -> String {
    let verdict = if input.passed() { "passed" } else { "failed" };
    match &input.ending {
        Ending::Broke { says, .. } => format!("{verdict} ({says})"),
        _ => verdict.to_string(),
    }
}

fn note_for(input: &Input, model_id: &str, stack: &Stack, why: &[String]) -> String {
    format!(
        "{}: {}, {model_id}; not reported: {}{}",
        input.run_id,
        how_it_ended(input),
        stack.unreported().join(", "),
        if why.is_empty() { String::new() } else { format!(" ({})", why.join("; ")) }
    )
}

struct EngineRead {
    engine: EngineFields,
    weights_hash: Option<String>,
}

#[derive(Default)]
struct EngineFields {
    engine: Option<String>,
    backend: Option<String>,
    version: Option<String>,
    quant: Option<String>,
}

fn engine_of(
    recorded: Option<darkmux_types::ManagedBackend>,
    stated: &Stated,
    provenance: Option<&darkmux_profiles::engine::ModelProvenance>,
    weights_changed: Option<u64>,
    started: Option<u64>,
    why: &mut Vec<String>,
) -> EngineFields {
    if stated.engine.is_some() {
        return EngineFields {
            engine: stated.engine.clone(),
            backend: stated.engine_backend.clone(),
            version: stated.engine_version.clone(),
            quant: stated.quant.clone(),
        };
    }
    let Some(p) = provenance else {
        return EngineFields { engine: recorded.map(|e| e.display().to_string()), ..Default::default() };
    };
    let version = as_of_run(p.runtime.clone(), p.runtime_installed_at_ms, started);
    if let (Some(r), None) = (&p.runtime, &version) {
        why.push(format!("{r} may not be the runtime that ran it"));
    }
    EngineFields {
        engine: Some("LM Studio".to_string()),
        backend: p.backend.clone(),
        version,
        // The quant is the weights': it holds for the run when they do.
        quant: as_of_run(p.quant.clone().filter(|q| !q.trim().is_empty()), weights_changed, started),
    }
}

#[derive(Default)]
struct Caches {
    provenance: BTreeMap<String, Option<darkmux_profiles::engine::ModelProvenance>>,
    weights: BTreeMap<PathBuf, (Option<String>, Option<u64>)>,
}

impl Caches {
    fn provenance(&mut self, of: &ProvenanceOf, model_id: &str) -> Option<darkmux_profiles::engine::ModelProvenance> {
        self.provenance.entry(model_id.to_string()).or_insert_with(|| of(model_id)).clone()
    }

    /// The hash and the newest file's modification time.
    fn hashed(&mut self, path: &Path, run_id: &str, model_id: &str, progress: &mut dyn FnMut(&str)) -> Result<(Option<String>, Option<u64>)> {
        if !self.weights.contains_key(path) {
            let hashed = hash_weights(path, run_id, model_id, progress)?;
            self.weights.insert(path.to_path_buf(), hashed);
        }
        Ok(self.weights[path].clone())
    }

    /// `None` for the hash when the weights changed after the run.
    fn weights(
        &mut self,
        path: &Path,
        run_id: &str,
        model_id: &str,
        started: Option<u64>,
        why: &mut Vec<String>,
        progress: &mut dyn FnMut(&str),
    ) -> Result<(Option<String>, Option<u64>)> {
        let (hash, changed) = self.hashed(path, run_id, model_id, progress)?;
        let held = as_of_run(hash, changed, started);
        if held.is_none() {
            why.push("the weights changed after the run".to_string());
        }
        Ok((held, changed))
    }
}

/// Weights nobody typed cost a run its hash when they cannot be read, never the submit. Why: #1257.
fn read_or_unknown<T: Default>(read: Result<T>, stated: &Stated, why: &mut Vec<String>) -> Result<T> {
    if read.is_ok() || stated.weights_dir.is_some() {
        return read;
    }
    why.push("the weights could not be read, so their hash is unknown (pass --weights-dir <the model's folder>)".to_string());
    Ok(T::default())
}

fn hash_weights(path: &Path, run_id: &str, model_id: &str, progress: &mut dyn FnMut(&str)) -> Result<(Option<String>, Option<u64>)> {
    let files = model_files(path)
        .filter(|f| !f.is_empty())
        .ok_or_else(|| anyhow!("{run_id}: no weights found for {model_id}, or not all can be read. Pass --weights-dir <the model's folder>"))?;
    progress(&format!("Hashing {} file(s) of {model_id} (a minute for a large model)…", files.len()));
    let mut hashed = Vec::new();
    let mut newest = Some(0u64);
    for f in &files {
        hashed.push((rel_path(path, f), sha256::file_hex(f).with_context(|| format!("hashing {}", f.display()))?));
        newest = newest.zip(mtime_ms(f)).map(|(a, b)| a.max(b));
    }
    Ok((weights_hash_of(&hashed), newest))
}

/// The commit is the one checked out through the runs, not the one there now. Why: #3356.
pub fn fixture_at(source: &Path, starts: &[Option<u64>], stated_commit: Option<&str>) -> Result<(String, String, Value)> {
    let host = darkmux_types::host_git::HostGit::trusted(source);
    let git = |args: &[&str]| -> Option<String> {
        let out = host.output(args).ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    content::refuse_changed_checkout(source)?;
    let commit_sha = match stated_commit {
        Some(c) => c.to_string(),
        None => commit_through(&git(&["reflog", "show", "--date=unix", "--format=%H %gd", "HEAD"]).unwrap_or_default(), starts)?,
    };
    let commit_sha = git(&["rev-parse", "--verify", "--quiet", &format!("{commit_sha}^{{commit}}")])
        .map(|s| s.trim().to_string())
        .ok_or_else(|| anyhow!("the fixture checkout has no commit {commit_sha}"))?;
    let repo = repo_from_remote(&git(&["remote", "get-url", "origin"]).unwrap_or_default())
        .ok_or_else(|| anyhow!("the fixture checkout's origin is not a GitHub repo"))?;
    let text = git(&["show", &format!("{commit_sha}:.fixture.json")])
        .ok_or_else(|| anyhow!("the fixture has no .fixture.json at {}", &commit_sha[..7]))?;
    let manifest: Value = serde_json::from_str(&text).context("reading the fixture's .fixture.json")?;
    Ok((repo, commit_sha, manifest))
}

/// The eval owns its workload and grader, so any other document is refused, every run named. Why: #3361.
fn proven_workloads(source: &Path, commit_sha: &str, fixture_manifest: &Value, inputs: &[Input]) -> Result<(Vec<EvalWorkload>, Vec<String>)> {
    let short = &commit_sha[..7.min(commit_sha.len())];
    let Some(eval_dir) = fixture_manifest.get("eval_dir").and_then(Value::as_str) else {
        bail!(
            "the fixture at {short} defines no eval_dir, so it does not own its workload and grader; \
             only an eval that does can be shared (#3361)"
        );
    };
    let copy = content::CommitCopy::of(source, commit_sha, eval_dir)?;
    let mut proved = Vec::new();
    let mut refused = Vec::new();
    for input in inputs {
        match eval_workload(source, commit_sha, &copy, input) {
            Ok(w) => proved.push(w),
            Err(why) => refused.push(format!("{}: {why}", input.run_id)),
        }
    }
    if !refused.is_empty() {
        bail!("not submitted:\n  {}", refused.join("\n  "));
    }
    Ok((proved, copy.prove(source, inputs)?))
}

fn eval_workload(source: &Path, commit_sha: &str, copy: &content::CommitCopy, input: &Input) -> std::result::Result<EvalWorkload, String> {
    let (short, eval_dir) = (&copy.short, &copy.eval_dir);
    let field = |key: &str| fixture_field(&input.manifest, key);
    let (Some(path), Some(ran)) = (field("workload_path"), field("workload_sha256")) else {
        return Err(format!("its workload did not come from the eval's {eval_dir}/ (another copy, or a darkmux before 5.6)"));
    };
    if !is_eval_document(&path, eval_dir) {
        return Err(format!("its workload {path} is not in the eval's {eval_dir}/"));
    }
    let shown = darkmux_types::host_git::HostGit::trusted(source).output(&["show", &format!("{commit_sha}:{path}")]);
    let Some(doc) = shown.ok().filter(|o| o.status.success()).map(|o| o.stdout) else {
        return Err(format!("the fixture has no {path} at {short}"));
    };
    let sha256 = sha256::hex(&doc);
    // A checkout may write other line ends than the commit's own bytes. Why: #3775.
    if sha256 != ran && copy.hash_of(&path).as_deref() != Some(ran.as_str()) {
        return Err(format!("its workload {path} is not the one at {short} (it was changed)"));
    }
    let refused = ungraded_refusal(&doc, &input.manifest, &input.ending)
        .or_else(|| graded_by_another_document(&input.manifest, [&ran, &sha256]));
    match refused {
        Some(why) => Err(format!("its workload {path} {why}")),
        None => Ok(EvalWorkload { path, sha256, doc }),
    }
}

/// Never a path that climbs out of the fixture. Why: #3361.
fn is_eval_document(path: &str, eval_dir: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    parts.len() > 1
        && parts[0] == eval_dir
        && path.ends_with(".json")
        && parts.iter().all(|part| crate::lab::fixture::is_plain_name(part))
}

/// A run with no start time cannot be placed, so it is refused. Why: #3356.
fn commit_through(reflog: &str, starts: &[Option<u64>]) -> Result<String> {
    let Some(starts) = starts.iter().copied().collect::<Option<Vec<u64>>>() else {
        bail!("the fixture commit: a run carries no start time; pass --commit <sha>");
    };
    let (Some(first), Some(last)) = (starts.iter().min(), starts.iter().max()) else {
        bail!("the fixture commit: the runs carry no start time; pass --commit <sha>");
    };
    commit_at_time(reflog, *first, *last).map_err(|e| anyhow!("the fixture commit: {e}"))
}

fn build_word(b: darkmux_types::BuildKind) -> String {
    match b {
        darkmux_types::BuildKind::Release => "release",
        darkmux_types::BuildKind::Dev => "dev",
    }
    .to_string()
}

fn fixture_field(manifest: &Value, key: &str) -> Option<String> {
    manifest.get("fixture")?.get(key)?.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests;
