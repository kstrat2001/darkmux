//! Hooks: match flow records against rules and POST each match to a receiver: #2093.
//! URL policy: #2135. Delivery headers: docs/guide/crawl-and-hooks.html.

use crate::schema::{self, Category, FlowRecord, Level, Stage, Tier};
use crate::{FlowSink, SinkInfo};
use anyhow::{anyhow, bail, Context, Result};
use darkmux_types::config::{HookMatch, HookRule};
use darkmux_types::url_authority::redact_url;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Why a local copy of `expand_tilde`: #2183.
fn expand_tilde_dir(s: &str) -> PathBuf {
    if let Some(stripped) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    } else if s == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(s)
}


/// Deliberately minimal, not a general glob engine: #2093.
/// A wildcard never takes `step.heartbeat`. Why: #3762.
pub fn action_glob_matches(pattern: &str, action: &str) -> bool {
    if action == crate::FlowAction::StepHeartbeat.as_str() {
        return pattern == action;
    }
    if pattern == "*" {
        return true;
    }
    let pat_segs: Vec<&str> = pattern.split('.').collect();
    let act_segs: Vec<&str> = action.split('.').collect();
    if let Some((last, head)) = pat_segs.split_last() {
        if *last == "*" {
            if act_segs.len() <= head.len() {
                return false;
            }
            return head.iter().zip(act_segs.iter()).all(|(p, a)| segment_glob(p, a));
        }
    }
    pat_segs.len() == act_segs.len()
        && pat_segs.iter().zip(act_segs.iter()).all(|(p, a)| segment_glob(p, a))
}

/// A rule whose pattern matches no action darkmux writes loads and delivers nothing.
fn warn_unmatchable_rules(rules: &[HookRule]) {
    for (index, pattern) in unmatchable_rule_patterns(rules) {
        eprintln!(
            "flow::HookSink: rule #{index}'s action `{pattern}` matches no action darkmux writes \
             (actions are spelled `<scope>.<event>`)"
        );
    }
}

/// `(rule index, pattern)` for every rule whose action pattern cannot match.
fn unmatchable_rule_patterns(rules: &[HookRule]) -> Vec<(usize, &str)> {
    rules
        .iter()
        .enumerate()
        .filter_map(|(i, r)| Some((i, r.r#match.as_ref()?.action.as_deref()?)))
        .filter(|(_, p)| !action_pattern_can_match(p))
        .collect()
}

/// True when `pattern` matches at least one action darkmux writes.
pub fn action_pattern_can_match(pattern: &str) -> bool {
    crate::FlowAction::KNOWN_WIRE.iter().any(|w| action_glob_matches(pattern, w))
}

fn segment_glob(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match pattern.find('*') {
        None => pattern == value,
        Some(idx) => {
            let (prefix, suffix) = (&pattern[..idx], &pattern[idx + 1..]);
            value.len() >= prefix.len() + suffix.len()
                && value.starts_with(prefix)
                && value.ends_with(suffix)
        }
    }
}

fn category_wire(c: Category) -> String {
    serde_json::to_value(c)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn level_wire(l: Level) -> String {
    serde_json::to_value(l)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Why unknown actions never reach a hook: #2093.
fn is_hook_own_action(action: &crate::FlowAction) -> bool {
    !matches!(action.scope(), Some(scope) if scope != crate::FlowScope::Hook)
}

/// True for a record no rule may deliver: the sink's own vocabulary (the loop
/// guard) and a lab run's record (contract 3).
fn never_delivered(record: &FlowRecord) -> bool {
    is_hook_own_action(&record.action) || crate::is_lab_session(record.session_id.as_deref())
}

fn action_wanted(pattern: Option<&str>, action: &crate::FlowAction) -> bool {
    match pattern {
        Some(pattern) => action_glob_matches(pattern, action.as_str()),
        None => *action != crate::FlowAction::StepHeartbeat,
    }
}

/// Why the loop guard and lab records come first, and an empty match matches nothing: #2093.
pub fn hook_match(m: &HookMatch, record: &FlowRecord) -> bool {
    if never_delivered(record) {
        return false;
    }
    if m.is_empty() {
        return false;
    }
    if !action_wanted(m.action.as_deref(), &record.action) {
        return false;
    }
    if let Some(v) = m.session_id.as_deref() {
        if record.session_id.as_deref() != Some(v) {
            return false;
        }
    }
    if let Some(v) = m.mission_id.as_deref() {
        if record.mission_id.as_deref() != Some(v) {
            return false;
        }
    }
    if let Some(v) = m.machine_id.as_deref() {
        if record.machine_id.as_deref() != Some(v) {
            return false;
        }
    }
    // Trimmed as the registry validates them: #2947.
    if let Some(v) = m.category.as_deref() {
        if !category_wire(record.category).eq_ignore_ascii_case(v.trim()) {
            return false;
        }
    }
    if let Some(v) = m.level.as_deref() {
        if !level_wire(record.level).eq_ignore_ascii_case(v.trim()) {
            return false;
        }
    }
    // Why a record missing the payload or key fails every predicate: #1959.
    let payload_json = record.payload.as_ref().and_then(|p| serde_json::to_value(p).ok());
    for (path, expected) in m.payload_predicates() {
        let actual = payload_json.as_ref().and_then(|p| payload_value_at(p, path));
        if !predicate_holds(actual, expected, payload_json.is_some()) {
            return false;
        }
    }
    true
}

/// Why an expected `null` also holds on an absent key: #3895.
fn predicate_holds(actual: Option<&serde_json::Value>, expected: &serde_json::Value, has_payload: bool) -> bool {
    match actual {
        Some(v) => v == expected,
        None => expected.is_null() && has_payload,
    }
}

fn payload_value_at<'a>(payload: &'a serde_json::Value, dotted_path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = payload;
    for seg in dotted_path.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}


/// Why parse with `url::Url` and also compare the raw host spelling: #2093.
pub fn validate_loopback_http_url(raw: &str) -> Result<()> {
    let shown = redact_url(raw);
    if !raw.starts_with("http://") {
        bail!(
            "hook URL `{shown}` must literally start with `http://` (lowercase, no leading \
             whitespace) and target loopback — a token-bearing remote hook is a later packet"
        );
    }
    let parsed = url::Url::parse(raw).with_context(|| format!("parsing hook URL `{shown}`"))?;
    if parsed.scheme() != "http" {
        bail!("hook URL `{shown}` must use http:// and target loopback");
    }
    if !parsed.username().is_empty() || parsed.password().is_some_and(|p| !p.is_empty()) {
        bail!(
            "hook URL `{shown}` may not carry userinfo (username/password) in its authority — \
             `user@host` is refused unconditionally, regardless of what host follows"
        );
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("hook URL `{shown}` has no host"))?
        .to_ascii_lowercase();
    let is_loopback = host == "127.0.0.1" || host == "[::1]" || host == "localhost";
    if !is_loopback {
        bail!(
            "hook URL `{shown}` targets non-loopback host `{host}` — only 127.0.0.1/[::1]/localhost \
             are allowed; a token-bearing remote hook is a later packet"
        );
    }
    let raw_host = raw_authority_host(raw)
        .with_context(|| format!("hook URL `{shown}` has a malformed authority"))?;
    if !raw_host.eq_ignore_ascii_case(&host) {
        bail!(
            "hook URL `{shown}` spells its host as `{raw_host}`, which is not the canonical form \
             `{host}` — only the exact canonical spelling of a loopback host is accepted, not an \
             alternate notation that merely resolves to it"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookTargetKind {
    Loopback,
    Tailnet,
}

fn is_tailnet_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000
}

/// `.ts.net` is a suffix match with no DNS lookup, by policy: #2135.
fn is_tailnet_host(host: &str) -> bool {
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return is_tailnet_ipv4(ip);
    }
    host.len() > ".ts.net".len() && host.ends_with(".ts.net")
}

/// Why `http://` is still required on the tailnet: #2135.
fn validate_tailnet_http_url(raw: &str) -> Result<()> {
    let shown = redact_url(raw);
    if !raw.starts_with("http://") {
        bail!(
            "hook URL `{shown}` must literally start with `http://` (lowercase, no leading \
             whitespace) — https for a tailnet target is a later packet, WireGuard already \
             encrypts the wire"
        );
    }
    let parsed = url::Url::parse(raw).with_context(|| format!("parsing hook URL `{shown}`"))?;
    if parsed.scheme() != "http" {
        bail!("hook URL `{shown}` must use http:// for a tailnet target");
    }
    if !parsed.username().is_empty() || parsed.password().is_some_and(|p| !p.is_empty()) {
        bail!(
            "hook URL `{shown}` may not carry userinfo (username/password) in its authority — \
             `user@host` is refused unconditionally, regardless of what host follows"
        );
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("hook URL `{shown}` has no host"))?
        .to_ascii_lowercase();
    if !is_tailnet_host(&host) {
        bail!("hook URL `{shown}` targets non-tailnet host `{host}`");
    }
    let raw_host = raw_authority_host(raw)
        .with_context(|| format!("hook URL `{shown}` has a malformed authority"))?;
    if !raw_host.eq_ignore_ascii_case(&host) {
        bail!(
            "hook URL `{shown}` spells its host as `{raw_host}`, which is not the canonical form \
             `{host}` — only the exact canonical spelling of a tailnet host is accepted, not an \
             alternate notation that merely resolves to it"
        );
    }
    Ok(())
}

/// Loopback or tailnet, no config gate; doctor's per-rule row makes it visible: #2135.
pub fn validate_hook_target_url(raw: &str) -> Result<HookTargetKind> {
    let shown = redact_url(raw);
    if validate_loopback_http_url(raw).is_ok() {
        return Ok(HookTargetKind::Loopback);
    }
    if validate_tailnet_http_url(raw).is_ok() {
        return Ok(HookTargetKind::Tailnet);
    }
    bail!(
        "hook URL `{shown}` is neither a loopback target (127.0.0.1/[::1]/localhost) nor a genuine \
         Tailscale address (an IPv4 in 100.64.0.0/10, or a hostname ending in `.ts.net`) — a \
         remote receiver outside your tailnet is a later packet and will require https + a \
         mandatory signature"
    );
}

/// Slices `raw` only after `url::Url` has refused any userinfo: #2093.
fn raw_authority_host(raw: &str) -> Result<String> {
    let rest = raw.strip_prefix("http://").ok_or_else(|| anyhow!("missing http:// prefix"))?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if let Some(bracketed) = authority.strip_prefix('[') {
        let close = bracketed.find(']').ok_or_else(|| anyhow!("unterminated IPv6 literal"))?;
        return Ok(format!("[{}]", &bracketed[..close]));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => Ok(host.to_string()),
        _ => Ok(authority.to_string()),
    }
}

/// The receiver as a flow record names it: no userinfo, path or query. Why: #3726.
fn target_host(url: &str) -> String {
    if !url.starts_with("http://") {
        return String::new();
    }
    darkmux_types::endpoint::url_host(url).unwrap_or_default()
}

fn extract_host_port(raw: &str) -> Option<&str> {
    raw.strip_prefix("http://").map(|rest| rest.split('/').next().unwrap_or(""))
}

/// Keeps the host readable in an outbox `ls`.
fn sanitize_host_port(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '-' })
        .collect()
}

/// Why a content hash, not the rule's array index: #2093.
pub fn rule_key(m: &HookMatch, url: &str) -> String {
    let canonical = serde_json::to_string(m).unwrap_or_default();
    let hash = blake3::hash(format!("{canonical}\u{0}{url}").as_bytes());
    let host_port = extract_host_port(url).unwrap_or("unknown");
    format!("{}-{}", sanitize_host_port(host_port), &hash.to_hex()[..16])
}

fn outbox_paths(outbox_dir: &Path, key: &str) -> (PathBuf, PathBuf) {
    (outbox_dir.join(format!("{key}.outbox.jsonl")), outbox_dir.join(format!("{key}.cursor")))
}

fn last_status_path(outbox_dir: &Path, key: &str) -> PathBuf {
    outbox_dir.join(format!("{key}.last"))
}

/// Cross-process heartbeat for `flow status` and doctor; best effort, no rename: #2093.
fn heartbeat_path(cursor_path: &Path) -> PathBuf {
    cursor_path.with_extension("heartbeat")
}

/// Why a separate lock from the outbox's append lock: #2093.
fn drain_lock_path(outbox_dir: &Path, key: &str) -> PathBuf {
    outbox_dir.join(format!("{key}.drain.lock"))
}

/// Persisted so another process (doctor, `flow status`) sees the drops: #2093.
fn dropped_appends_path(outbox_dir: &Path, key: &str) -> PathBuf {
    outbox_dir.join(format!("{key}.dropped"))
}

/// Why its own file, not a `.last` field: #2538.
fn receiver_rejected_path(outbox_dir: &Path, key: &str) -> PathBuf {
    outbox_dir.join(format!("{key}.rejected"))
}

fn read_counter_sidecar(path: &Path) -> u64 {
    fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

fn write_counter_sidecar_atomic(path: &Path, count: u64) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).ok();
    }
    let tmp_path = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp_path, count.to_string()).with_context(|| format!("writing {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path).with_context(|| format!("renaming {} to {}", tmp_path.display(), path.display()))
}

/// Why the lock is on `outbox_path`, not the counter file: #2538, #3734.
fn add_counter_sidecar(outbox_path: &Path, counter_path: &Path, delta: u64, label: &str) -> u64 {
    let result = darkmux_types::flock::with_locked_current_file(outbox_path, |_file| {
        let count = read_counter_sidecar(counter_path) + delta;
        write_counter_sidecar_atomic(counter_path, count)?;
        Ok(count)
    });
    match result {
        Ok(count) => count,
        Err(e) => {
            eprintln!("flow::HookSink: failed to persist {label} count to {}: {e:#}", counter_path.display());
            read_counter_sidecar(counter_path) + delta
        }
    }
}

fn increment_dropped_appends(outbox_path: &Path, dropped_appends_path: &Path) -> u64 {
    add_counter_sidecar(outbox_path, dropped_appends_path, 1, "dropped-appends")
}

/// `n` is the receiver's own count, so the total counts records, not deliveries: #2538.
fn add_receiver_rejected(outbox_path: &Path, receiver_rejected_path: &Path, n: u64) -> u64 {
    add_counter_sidecar(outbox_path, receiver_rejected_path, n, "receiver-rejected")
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LastStatus {
    ts: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Persisted for doctor and `flow status`; absent in older sidecars reads as 0: #2093.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    cursor_write_failures: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    stalled: bool,
    /// Absent in a sidecar an older darkmux wrote: #3986.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stall_reason: Option<StallReason>,
    /// Why persisted (the `hook.fired` record is not durable state): #2273.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_receiver_rejected: Option<u64>,
    /// Context only: a later clean delivery erases it; checks key on the total: #2196.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    last_receiver_rejected_reasons: Vec<String>,
}

impl LastStatus {
    fn set_stall(&mut self, stall: Option<StallReason>) {
        self.stalled = stall.is_some();
        self.stall_reason = stall;
    }

    fn stall(&self) -> Option<StallReason> {
        self.stalled.then(|| self.stall_reason.unwrap_or_default())
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Why the sidecar's own path is locked and an existing file's mode is kept: #2453.
fn write_status_sidecar_locked(path: &Path, json: &[u8]) -> Result<()> {
    darkmux_types::flock::with_locked_file(path, |file| overwrite_locked(file, path, json))
}

fn overwrite_locked(file: &mut std::fs::File, path: &Path, json: &[u8]) -> Result<()> {
    file.set_len(0).with_context(|| format!("truncating {}", path.display()))?;
    file.seek(SeekFrom::Start(0)).with_context(|| format!("seeking {}", path.display()))?;
    // Why a separate hook map from `LAST_STATUS_RACE_HOOKS`: #2453.
    #[cfg(test)]
    fire_last_status_truncate_hook(path);
    file.write_all(json).with_context(|| format!("writing {}", path.display()))
}

/// Cursor-write fields come from `rt`'s atomics, so a stall is never clobbered: #2093.
fn write_last_status(rt: &RuleRuntime, ok: bool, error: Option<&str>) {
    write_last_status_full(rt, ok, error, None, Vec::new())
}

fn write_last_status_full(
    rt: &RuleRuntime,
    ok: bool,
    error: Option<&str>,
    last_receiver_rejected: Option<u64>,
    last_receiver_rejected_reasons: Vec<String>,
) {
    write_status_with_stall(rt, rt.stall(), ok, error, last_receiver_rejected, last_receiver_rejected_reasons)
}

fn write_status_with_stall(
    rt: &RuleRuntime,
    stall: Option<StallReason>,
    ok: bool,
    error: Option<&str>,
    last_receiver_rejected: Option<u64>,
    last_receiver_rejected_reasons: Vec<String>,
) {
    let status = LastStatus {
        ts: schema::ts_utc_now(),
        ok,
        error: error.map(str::to_string),
        cursor_write_failures: rt.cursor_write_failures.load(Ordering::Acquire),
        stalled: stall.is_some(),
        stall_reason: stall,
        last_receiver_rejected,
        last_receiver_rejected_reasons,
    };
    if let Ok(json) = serde_json::to_string(&status) {
        if let Err(e) = write_status_sidecar_locked(&rt.rule.last_status_path, json.as_bytes()) {
            eprintln!("flow::HookSink: failed to write last-status {}: {e:#}", rt.rule.last_status_path.display());
        }
    }
}

impl LastStatus {
    /// A sidecar's bytes, or a clean status when they hold none.
    fn from_bytes(content: &[u8]) -> Self {
        serde_json::from_slice(content).unwrap_or_else(|_| LastStatus {
            ts: schema::ts_utc_now(),
            ok: true,
            error: None,
            cursor_write_failures: 0,
            stalled: false,
            stall_reason: None,
            last_receiver_rejected: None,
            last_receiver_rejected_reasons: Vec::new(),
        })
    }

    /// Clears an error that belonged to a stall which is over: #3986.
    fn change_stall(&mut self, stall: Option<StallReason>) {
        if self.stall() != stall && self.stall().is_some_and(StallReason::owns_last_error) {
            self.error = None;
        }
        self.set_stall(stall);
    }
}

/// Why the read and the write share one lock: #2453.
fn write_cursor_write_status(path: &Path, cursor_write_failures: u64, stall: Option<StallReason>) {
    let result = darkmux_types::flock::with_locked_file(path, |file| {
        // Why raw bytes, not a `String`: #2453.
        let mut content = Vec::new();
        file.seek(SeekFrom::Start(0)).with_context(|| format!("seeking {}", path.display()))?;
        file.read_to_end(&mut content).with_context(|| format!("reading {}", path.display()))?;
        let mut status = LastStatus::from_bytes(&content);
        // Why inside the locked closure: #2453.
        #[cfg(test)]
        fire_last_status_race_hook(path);
        status.cursor_write_failures = cursor_write_failures;
        status.change_stall(stall);
        let json = serde_json::to_string(&status).context("serializing cursor-write status")?;
        overwrite_locked(file, path, json.as_bytes())
    });
    if let Err(e) = result {
        eprintln!("flow::HookSink: failed to write cursor-write status {}: {e:#}", path.display());
    }
}

/// Why a shared lock on read (an unlocked reader tore ~37% of reads): #2453.
fn read_last_status(path: &Path) -> Option<LastStatus> {
    let mut guard = darkmux_types::flock::lock_shared_existing(path).ok()??;
    let mut buf = Vec::new();
    guard.file().read_to_end(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}


#[derive(Debug, Clone)]
pub struct ResolvedRule {
    pub index: usize,
    pub match_: HookMatch,
    pub url: String,
    pub outbox_path: PathBuf,
    pub cursor_path: PathBuf,
    pub last_status_path: PathBuf,
    pub drain_lock_path: PathBuf,
    pub dropped_appends_path: PathBuf,
    pub receiver_rejected_path: PathBuf,
    /// Re-validated at every POST. `None` for a `file` rule: #2135, #2183.
    pub target_kind: Option<HookTargetKind>,
    /// As configured; [`SecretStore`] holds the copy that is read: #2135, #3986, #4022.
    pub secrets: RuleSecrets,
    pub file_dir: Option<PathBuf>,
    pub transform: Option<Arc<crate::hook_transform::LoadedAdapter>>,
    pub attribution_headers: bool,
}

/// A header's name, whether its value is secret, and the value.
type RuleHeader = (String, bool, crate::ResolvedHookSecret);

#[derive(Debug, Clone)]
pub struct RuleSecrets {
    signing: crate::ResolvedHookSecret,
    headers: Vec<RuleHeader>,
}

impl RuleSecrets {
    fn none() -> Self {
        Self { signing: crate::ResolvedHookSecret::NotConfigured, headers: Vec::new() }
    }

    /// Nothing has been tried yet, so the rule neither sends nor says that it waits. Why: #4022.
    fn unread(&self) -> bool {
        let mut all = self.headers.iter().map(|(_, _, value)| value).chain([&self.signing]);
        all.any(|secret| matches!(secret, crate::ResolvedHookSecret::Unread { .. }))
    }

    /// The first secret nothing has been tried for, and the words for a wait that ran out. Why: #4022.
    fn unanswered(&self) -> Option<(StallReason, String)> {
        use crate::ResolvedHookSecret::Unread;
        let said = |what: &str, item: &str| {
            format!("{what} keychain item `{item}` has not answered yet; a later darkmux command or the daemon sends what waits")
        };
        if let Unread { item } = &self.signing {
            return Some((StallReason::SigningSecretUnreadable, said("signing secret", item)));
        }
        self.headers.iter().find_map(|(name, _, value)| match value {
            Unread { item } => Some((StallReason::HeaderUnreadable, said(&format!("header `{name}`"), item))),
            _ => None,
        })
    }

    /// Reads only what was not read before: a secret that was read is kept until the process ends. Why: #2135, #3986.
    fn read_missing(&mut self, read: &dyn Fn(&str) -> crate::ResolvedHookSecret) {
        use crate::ResolvedHookSecret::{InvalidHeader, Unread, Unreadable};
        if let Unread { item } | Unreadable { item } = &self.signing {
            self.signing = read(item).for_signing(item);
        }
        for (_, _, value) in &mut self.headers {
            if let Unread { item } | Unreadable { item } | InvalidHeader { item, .. } = value {
                *value = read(item).for_header(item);
            }
        }
    }

    /// The first secret that cannot be read or cannot be sent, and the words for it.
    fn unreadable(&self) -> Option<(StallReason, String)> {
        use crate::ResolvedHookSecret::{InvalidHeader, Unreadable};
        if let Unreadable { item } = &self.signing {
            return Some((StallReason::SigningSecretUnreadable, format!("signing secret keychain item `{item}` is unreadable")));
        }
        self.headers.iter().find_map(|(name, _, value)| match value {
            Unreadable { item } => {
                Some((StallReason::HeaderUnreadable, format!("header `{name}` keychain item `{item}` is unreadable")))
            }
            InvalidHeader { item, why } => Some((
                StallReason::HeaderInvalid,
                format!("header `{name}` keychain item `{item}` holds a value no header can carry: {why}"),
            )),
            _ => None,
        })
    }
}

type SecretReader = Arc<dyn Fn(&str) -> crate::ResolvedHookSecret + Send + Sync>;

/// All rules share one drainer thread and a locked Keychain can hold a read for `KEYCHAIN_READ_TIMEOUT`, so
/// every read, the first included, has its own thread, one at a time per rule. Why: #3986, #4022.
struct SecretStore {
    known: RuleSecrets,
    reading: Option<std::sync::mpsc::Receiver<RuleSecrets>>,
    reader: SecretReader,
}

impl SecretStore {
    /// Never blocks. Takes in a finished read, or starts one when a secret is missing and none is running.
    fn poll(&mut self) -> SecretsNow {
        use std::sync::mpsc::TryRecvError;
        match self.reading.take() {
            None if self.known.unread() || self.known.unreadable().is_some() => self.reading = self.start_read(),
            None => {}
            Some(result) => match result.try_recv() {
                Ok(secrets) => self.known = secrets,
                Err(TryRecvError::Empty) => self.reading = Some(result),
                Err(TryRecvError::Disconnected) => {}
            },
        }
        SecretsNow { secrets: self.known.clone(), reading: self.reading.is_some() }
    }

    /// Detached: the process may end while it runs, and the read's `security` ends with it. Why: #4022.
    fn start_read(&self) -> Option<std::sync::mpsc::Receiver<RuleSecrets>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (mut secrets, reader) = (self.known.clone(), self.reader.clone());
        let spawned = std::thread::Builder::new().name("hook-secret-reader".to_string()).spawn(move || {
            secrets.read_missing(&*reader);
            let _ = tx.send(secrets);
        });
        spawned.is_ok().then_some(rx)
    }
}

struct SecretsNow {
    secrets: RuleSecrets,
    reading: bool,
}

/// Why a rule has stopped sending; `flow status` and `doctor` both print [`StallReason::describe`]. Why: #3986.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StallReason {
    // The default, since an older darkmux recorded a stall with no reason: #3986.
    #[default]
    CursorWrite,
    TransformBacklog,
    SigningSecretUnreadable,
    HeaderUnreadable,
    HeaderInvalid,
    // Lenient on read: a newer darkmux's reason must not hide the rest of the sidecar. Nothing writes it.
    #[serde(other)]
    Unknown,
}

impl StallReason {
    pub fn describe(self, rule_index: usize, cursor_write_failures: u64) -> String {
        match self {
            Self::CursorWrite => format!(
                "{cursor_write_failures} consecutive cursor-write failure(s); the drainer has stopped attempting new \
                 deliveries for this rule until its cursor file becomes writable again"
            ),
            Self::TransformBacklog => {
                "too many timed-out evaluations of its transform are still running; nothing is sent until one ends".to_string()
            }
            Self::SigningSecretUnreadable => format!(
                "its signing secret cannot be read, and nothing is sent unsigned; it is read again about once a \
                 minute (`DARKMUX_HOOK_SECRET_{rule_index}`, set where darkmux runs, supplies it without the Keychain)"
            ),
            Self::HeaderUnreadable => {
                "a header's Keychain item cannot be read, and nothing is sent without it; it is read again about once a \
                 minute"
                    .to_string()
            }
            // Why not its prompt (getpass(3) keeps 128 characters) or `security -i` (it rewrites a value): #3792.
            Self::HeaderInvalid => {
                r#"a header's Keychain item holds a value no header can carry, and nothing is sent without it; copy the complete value, then store it again: `security add-generic-password -U -a "$USER" -s <item> -w "$(pbpaste)"` (the value shows in this machine's list of running programs while the command runs); it is read again about once a minute"#
                    .to_string()
            }
            Self::Unknown => "for a reason this version of darkmux does not know; a newer one recorded it".to_string(),
        }
    }

    fn is_secret(self) -> bool {
        matches!(self, Self::SigningSecretUnreadable | Self::HeaderUnreadable | Self::HeaderInvalid)
    }

    /// The last error names this stall's cause, so it goes when the stall does.
    fn owns_last_error(self) -> bool {
        self.is_secret() || self == Self::TransformBacklog
    }
}

/// Fail-fast on the first bad rule; `HookSink::new` isolates rules one at a time: #2183.
pub fn resolve_rules(rules: &[HookRule], outbox_dir: &Path) -> Result<Vec<ResolvedRule>> {
    let mut out = Vec::with_capacity(rules.len());
    for (index, r) in rules.iter().enumerate() {
        out.push(resolve_one_rule(index, r, outbox_dir)?);
    }
    Ok(out)
}

/// The signature goes out only with the attribution headers, so a rule without them needs no secret. Why: #3986.
fn signing_secret_named(index: usize, r: &HookRule, attribution_headers: bool) -> crate::ResolvedHookSecret {
    if attribution_headers {
        crate::resolve_hook_signing_secret(index, r.signing_secret_keychain_item.as_deref())
    } else {
        crate::ResolvedHookSecret::NotConfigured
    }
}

pub fn resolve_one_rule(index: usize, r: &HookRule, outbox_dir: &Path) -> Result<ResolvedRule> {
    if let Some(refused) = RefusedMatchKeys::of(index, r) {
        return Err(refused.into());
    }
    let (url, target_kind, file_dir) = match destination(r) {
        Err(problem) => bail!("hook rule #{index} {}", problem.describe()),
        Ok(Destination::Http(u)) => {
            let target_kind = validate_hook_target_url(u).with_context(|| format!("hook rule #{index}"))?;
            (u.to_string(), Some(target_kind), None)
        }
        Ok(Destination::File(dir)) => {
            let expanded = expand_tilde_dir(dir);
            // Display and outbox naming only, never dialed: #2183.
            (format!("file://{}", expanded.display()), None, Some(expanded))
        }
    };
    let match_ = r.r#match.clone().unwrap_or_default();
    let key = rule_key(&match_, &url);
    let (outbox_path, cursor_path) = outbox_paths(outbox_dir, &key);
    let last_status_path = last_status_path(outbox_dir, &key);
    let drain_lock_path = drain_lock_path(outbox_dir, &key);
    let dropped_appends_path = dropped_appends_path(outbox_dir, &key);
    let receiver_rejected_path = receiver_rejected_path(outbox_dir, &key);
    let attribution_headers = r.attribution_headers.unwrap_or(true);
    let signing = signing_secret_named(index, r, attribution_headers);
    let transform = match &r.transform {
        Some(name) if !name.trim().is_empty() => {
            let adapters_dir = darkmux_types::config_access::hooks_adapters_dir();
            let loaded = crate::hook_transform::load_adapter(&adapters_dir, name)
                .with_context(|| format!("hook rule #{index}'s `transform`"))?;
            Some(Arc::new(loaded))
        }
        _ => None,
    };
    let headers = r
        .headers
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|(name, v)| {
            let (is_secret, value) = crate::resolve_hook_header_secret(&v);
            (name, is_secret, value)
        })
        .collect();
    Ok(ResolvedRule {
        index,
        match_,
        url,
        outbox_path,
        cursor_path,
        last_status_path,
        drain_lock_path,
        dropped_appends_path,
        receiver_rejected_path,
        target_kind,
        secrets: RuleSecrets { signing, headers },
        file_dir,
        transform,
        attribution_headers,
    })
}

/// Why such a rule is refused (it would match more than it says): #2947.
#[derive(Debug)]
pub struct RefusedMatchKeys {
    pub index: usize,
    pub keys: Vec<String>,
}

impl RefusedMatchKeys {
    fn of(index: usize, r: &HookRule) -> Option<Self> {
        let keys: Vec<String> = r.r#match.as_ref()?.refused_keys().into_iter().map(str::to_string).collect();
        (!keys.is_empty()).then_some(RefusedMatchKeys { index, keys })
    }
}

impl std::fmt::Display for RefusedMatchKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<String> = self.keys.iter().map(|k| format!("`{}`", darkmux_types::user_files::escape_text(k))).collect();
        write!(
            f,
            "hook rule #{}'s `match` has a key that is no field and no `payload.<field>` predicate ({}), so \
             the rule would match more than it says (`darkmux doctor` names the closest key)",
            self.index,
            keys.join(", ")
        )
    }
}

impl std::error::Error for RefusedMatchKeys {}

fn resolve_isolating_rules(rules: &[HookRule], outbox_dir: &Path) -> Result<Vec<ResolvedRule>> {
    let mut resolved = Vec::with_capacity(rules.len());
    for (index, r) in rules.iter().enumerate() {
        match resolve_one_rule(index, r, outbox_dir) {
            Ok(rr) => resolved.push(rr),
            Err(e) => match disabled_alone(r, &e) {
                Some(why) => eprintln!("flow::HookSink: rule #{index} disabled{why}; the rest of the sink still works: {e:#}"),
                None => return Err(e),
            },
        }
    }
    Ok(resolved)
}

fn disabled_alone(r: &HookRule, e: &anyhow::Error) -> Option<&'static str> {
    if e.downcast_ref::<RefusedMatchKeys>().is_some() {
        return Some("");
    }
    let destination_ok = match destination(r) {
        Ok(Destination::Http(u)) => validate_hook_target_url(u).is_ok(),
        Ok(Destination::File(_)) => true,
        Err(_) => false,
    };
    let transform = r.transform.as_ref().is_some_and(|t| !t.trim().is_empty());
    (destination_ok && transform).then_some(" — its `transform` failed to load")
}

/// Best effort and racy: an empty result only means not held at this instant: #2093.
pub fn rules_with_drain_lock_held_elsewhere(rules: &[HookRule], outbox_dir: &Path) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter_map(|(index, r)| resolve_one_rule(index, r, outbox_dir).ok())
        .filter(|r| matches!(darkmux_types::flock::try_lock_exclusive(&r.drain_lock_path), Ok(None)))
        .map(|r| r.index)
        .collect()
}

/// Why a rule's destination is refused before any URL policy applies: a rule
/// needs exactly one of `http` or `file` (blank counts as unset). Decided in
/// one place, [`destination`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DestinationProblem {
    BothHttpAndFile,
    NoDestination,
}

impl DestinationProblem {
    pub fn describe(self) -> &'static str {
        match self {
            Self::BothHttpAndFile => "names BOTH `http` and `file`: a rule needs exactly one destination",
            Self::NoDestination => "has no destination: set exactly one of `http` or `file`",
        }
    }
}

pub fn display_url(url: &str) -> &str {
    if url.is_empty() {
        "(no destination)"
    } else {
        url
    }
}

enum Destination<'a> {
    Http(&'a str),
    File(&'a str),
}

fn destination(r: &HookRule) -> Result<Destination<'_>, DestinationProblem> {
    fn set(field: &Option<String>) -> Option<&str> {
        field.as_deref().filter(|s| !s.trim().is_empty())
    }
    match (set(&r.http), set(&r.file)) {
        (Some(url), None) => Ok(Destination::Http(url)),
        (None, Some(dir)) => Ok(Destination::File(dir)),
        (Some(_), Some(_)) => Err(DestinationProblem::BothHttpAndFile),
        (None, None) => Err(DestinationProblem::NoDestination),
    }
}

#[cfg(test)]
mod destination_tests {
    use super::*;

    fn rule(http: Option<&str>, file: Option<&str>) -> HookRule {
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
    fn both_and_neither_are_named_apart_by_the_refusal_and_the_summary() {
        let tmp = tempfile::TempDir::new().unwrap();
        let both = rule(Some("http://127.0.0.1:8790/e"), Some("/tmp/x"));
        let neither = rule(None, None);
        let err = resolve_one_rule(0, &both, tmp.path()).err().unwrap().to_string();
        assert_eq!(err, "hook rule #0 names BOTH `http` and `file`: a rule needs exactly one destination");
        let err = resolve_one_rule(0, &neither, tmp.path()).err().unwrap().to_string();
        assert_eq!(err, "hook rule #0 has no destination: set exactly one of `http` or `file`");
        let s = summarize_configured_rules(&[both, neither], tmp.path());
        assert_eq!(s[0].destination_problem, Some(DestinationProblem::BothHttpAndFile));
        assert_eq!(s[1].destination_problem, Some(DestinationProblem::NoDestination));
    }

    #[test]
    fn a_blank_field_counts_as_unset() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = summarize_configured_rules(&[rule(Some("  "), Some("/tmp/x")), rule(Some(" "), None)], tmp.path());
        assert_eq!(s[0].destination_problem, None);
        assert!(s[0].is_file);
        assert_eq!(s[1].destination_problem, Some(DestinationProblem::NoDestination));
    }

    #[test]
    fn a_destination_refused_rule_reports_no_transport() {
        let tmp = tempfile::TempDir::new().unwrap();
        let s = summarize_configured_rules(
            &[rule(Some("http://100.64.1.2:8790/e"), Some("/tmp/x")), rule(Some("http://127.0.0.1:8790/e"), Some("/tmp/x"))],
            tmp.path(),
        );
        for r in &s {
            assert!(r.is_refused && !r.is_tailnet && !r.is_loopback && !r.is_file, "{r:?}");
        }
    }

    #[test]
    fn a_bad_destination_with_a_transform_still_refuses_the_sink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut r = rule(Some("http://127.0.0.1:8790/e"), Some("/tmp/x"));
        r.transform = Some("no-such-adapter.jq".into());
        struct Discard;
        impl FlowSink for Discard {
            fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Discard".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let err = HookSink::new(&[r], tmp.path().to_path_buf(), Arc::new(Discard)).err();
        assert!(err.is_some_and(|e| format!("{e:#}").contains("names BOTH")));
    }

    /// Why the rule is disabled, not the sink: #2947.
    #[test]
    fn a_match_key_the_config_gate_refuses_disables_that_rule_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let mut typo = rule(None, Some(out.to_str().unwrap()));
        let m = typo.r#match.as_mut().unwrap();
        m.extras.insert("levle".into(), serde_json::json!("error"));
        m.extras.insert("payload.ok".into(), serde_json::json!(true));
        m.extras.insert("_comment".into(), serde_json::json!("errors only"));
        let Err(err) = resolve_one_rule(0, &typo, tmp.path()).map(|_| ()) else { panic!("refused") };
        let err = err.to_string();
        assert!(err.contains("hook rule #0") && err.contains("`levle`"), "{err}");
        assert!(!err.contains("payload.ok") && !err.contains("_comment"), "only the bad key: {err}");

        let mut fine = rule(None, Some(out.to_str().unwrap()));
        let m = fine.r#match.as_mut().unwrap();
        m.extras.insert("payload.tool_name".into(), serde_json::json!("create_finding"));
        m.extras.insert("_comment".into(), serde_json::json!("a note"));
        assert!(resolve_one_rule(1, &fine, tmp.path()).is_ok(), "predicates and notes resolve");

        struct Discard;
        impl FlowSink for Discard {
            fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Discard".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let sink = HookSink::new(&[typo, fine], tmp.path().to_path_buf(), Arc::new(Discard)).expect("the rest of the sink works");
        let indices: Vec<usize> = sink.rules.iter().map(|r| r.rule.index).collect();
        assert_eq!(indices, [1], "only the refused rule is disabled");
    }

    #[test]
    fn a_refused_rule_does_not_blank_the_drain_lock_report() {
        let tmp = tempfile::TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let mut typo = rule(None, Some(out.to_str().unwrap()));
        typo.r#match.as_mut().unwrap().extras.insert("levle".into(), serde_json::json!("error"));
        let mut bad_transform = rule(None, Some(out.to_str().unwrap()));
        bad_transform.transform = Some("no-such-adapter.jq".into());
        let good = rule(None, Some(tmp.path().join("good").to_str().unwrap()));
        let lock = resolve_one_rule(2, &good, tmp.path()).map(|r| r.drain_lock_path).unwrap_or_else(|e| panic!("{e:#}"));
        let _held = darkmux_types::flock::try_lock_exclusive(&lock).unwrap().expect("this test holds the lock");
        assert_eq!(rules_with_drain_lock_held_elsewhere(&[typo, bad_transform, good], tmp.path()), [2]);
    }
}

/// Never bails and never touches the network; problems are fields: #2093.
#[derive(Debug, Clone)]
pub struct HookRuleSummary {
    pub index: usize,
    pub match_desc: String,
    /// As printed: its credentials are redacted. Why: #3726.
    pub url: String,
    pub is_loopback: bool,
    pub is_tailnet: bool,
    pub is_refused: bool,
    pub destination_problem: Option<DestinationProblem>,
    /// Config presence only, not a live Keychain probe: #2135.
    pub signed: bool,
    /// The rule names a signing secret, but `attribution_headers: false` leaves the signature out: #3986.
    pub signature_left_out: bool,
    pub is_empty_match: bool,
    pub outbox_path: PathBuf,
    pub cursor_path: PathBuf,
    pub undelivered: usize,
    pub last_delivery_ts: Option<String>,
    pub last_error: Option<String>,
    pub dropped_appends: u64,
    pub cursor_write_failures: u64,
    pub stall: Option<StallReason>,
    /// `None`: no drainer ever cycled here, distinct from an old heartbeat: #2093.
    pub last_drainer_heartbeat: Option<String>,
    pub quarantined_lines: usize,
    /// Context only; it self-erases on the next clean delivery: #2273.
    pub last_receiver_rejected: Option<u64>,
    pub last_receiver_rejected_reasons: Vec<String>,
    /// The durable count doctor and `flow status` key on: #2538.
    pub receiver_rejected_total: u64,
    pub key: String,
    pub is_file: bool,
    pub transform_name: Option<String>,
    /// The hash makes a silently changed adapter visible: #2183.
    pub transform_status: Option<std::result::Result<String, String>>,
}

fn describe_match(m: &HookMatch) -> String {
    if m.is_empty() {
        return "(empty: matches nothing)".to_string();
    }
    let mut parts = Vec::new();
    if let Some(v) = &m.action {
        parts.push(format!("action={v}"));
    }
    if let Some(v) = &m.session_id {
        parts.push(format!("session_id={v}"));
    }
    if let Some(v) = &m.mission_id {
        parts.push(format!("mission_id={v}"));
    }
    if let Some(v) = &m.machine_id {
        parts.push(format!("machine_id={v}"));
    }
    if let Some(v) = &m.category {
        parts.push(format!("category={v}"));
    }
    if let Some(v) = &m.level {
        parts.push(format!("level={v}"));
    }
    let mut payload_parts: Vec<(String, String)> = m
        .payload_predicates()
        .map(|(path, v)| (path.to_string(), v.to_string()))
        .collect();
    payload_parts.sort();
    for (path, v) in payload_parts {
        parts.push(format!("payload.{path}={v}"));
    }
    parts.join(", ")
}

pub fn summarize_configured_rules(rules: &[HookRule], outbox_dir: &Path) -> Vec<HookRuleSummary> {
    rules
        .iter()
        .enumerate()
        .map(|(index, r)| {
            let m = r.r#match.clone().unwrap_or_default();
            // Why a destination-refused rule shows no transport: #2183.
            let (url, is_file, target_kind, destination_problem) = match destination(r) {
                Ok(Destination::File(dir)) => (format!("file://{}", expand_tilde_dir(dir).display()), true, None, None),
                Ok(Destination::Http(u)) => (u.to_string(), false, validate_hook_target_url(u).ok(), None),
                Err(problem) => (r.http.clone().unwrap_or_default(), false, None, Some(problem)),
            };
            let is_loopback = target_kind == Some(HookTargetKind::Loopback);
            let is_tailnet = target_kind == Some(HookTargetKind::Tailnet);
            let is_refused = destination_problem.is_some() || (!is_file && target_kind.is_none());
            let names_secret = r.signing_secret_keychain_item.as_ref().is_some_and(|s| !s.trim().is_empty());
            let sends_signature = r.attribution_headers.unwrap_or(true);
            let key = rule_key(&m, &url);
            let (outbox_path, cursor_path) = outbox_paths(outbox_dir, &key);
            let cursor = read_cursor(&cursor_path);
            let undelivered = undelivered_line_count(&outbox_path, cursor);
            let last = read_last_status(&last_status_path(outbox_dir, &key));
            let dropped_appends = read_counter_sidecar(&dropped_appends_path(outbox_dir, &key));
            let receiver_rejected_total = read_counter_sidecar(&receiver_rejected_path(outbox_dir, &key));
            let last_drainer_heartbeat = fs::read_to_string(heartbeat_path(&cursor_path)).ok();
            let quarantined_lines = undelivered_line_count(&quarantine_path(&outbox_path), 0);
            let transform_name = r.transform.clone().filter(|s| !s.trim().is_empty());
            let transform_status = transform_name.as_deref().map(|name| {
                let adapters_dir = darkmux_types::config_access::hooks_adapters_dir();
                crate::hook_transform::load_adapter(&adapters_dir, name)
                    .map(|a| a.short_hash)
                    .map_err(|e| format!("{e:#}"))
            });
            HookRuleSummary {
                index,
                match_desc: describe_match(&m),
                url: redact_url(&url),
                is_loopback,
                is_tailnet,
                is_refused,
                destination_problem,
                signed: names_secret && sends_signature,
                signature_left_out: names_secret && !sends_signature,
                is_empty_match: m.is_empty(),
                outbox_path,
                cursor_path,
                undelivered,
                last_delivery_ts: last.as_ref().map(|s| s.ts.clone()),
                last_error: last.as_ref().and_then(|s| s.error.clone()),
                dropped_appends,
                cursor_write_failures: last.as_ref().map(|s| s.cursor_write_failures).unwrap_or(0),
                stall: last.as_ref().and_then(LastStatus::stall),
                last_drainer_heartbeat,
                quarantined_lines,
                last_receiver_rejected: last.as_ref().and_then(|s| s.last_receiver_rejected),
                last_receiver_rejected_reasons: last
                    .as_ref()
                    .map(|s| s.last_receiver_rejected_reasons.clone())
                    .unwrap_or_default(),
                receiver_rejected_total,
                key,
                is_file,
                transform_name,
                transform_status,
            }
        })
        .collect()
}


/// Why the lock relocks on a replaced file: #3734. Why no `fsync` (measured): #2093.
fn append_outbox_line(path: &Path, line: &str) -> Result<()> {
    darkmux_types::flock::with_locked_current_file(path, |file| {
        file.seek(SeekFrom::End(0)).with_context(|| format!("seek to end of {}", path.display()))?;
        // Why one `write_all`: #2093.
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        file.write_all(&buf).with_context(|| format!("appending to hook outbox {}", path.display()))?;
        Ok(())
    })
}

/// Why a torn tail gets its own newline: #2093.
fn ensure_trailing_newline(path: &Path) -> Result<()> {
    darkmux_types::flock::with_locked_current_file(path, |file| {
        let len = file.seek(SeekFrom::End(0)).with_context(|| format!("seek to end of {}", path.display()))?;
        if len == 0 {
            return Ok(());
        }
        file.seek(SeekFrom::Start(len - 1)).with_context(|| format!("seeking {}", path.display()))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last).with_context(|| format!("reading last byte of {}", path.display()))?;
        if last[0] != b'\n' {
            file.seek(SeekFrom::End(0)).with_context(|| format!("seek to end of {}", path.display()))?;
            file.write_all(b"\n").with_context(|| format!("appending newline to {}", path.display()))?;
        }
        Ok(())
    })
}

fn quarantine_path(outbox_path: &Path) -> PathBuf {
    let mut s = outbox_path.as_os_str().to_os_string();
    s.push(".quarantine");
    PathBuf::from(s)
}

fn quarantine_line(outbox_path: &Path, line: &[u8]) {
    let path = quarantine_path(outbox_path);
    // Why open-coded (append-only, owner-only): #2259.
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path)
    };
    #[cfg(not(unix))]
    let opened = fs::OpenOptions::new().create(true).append(true).open(&path);
    match opened {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line).and_then(|_| f.write_all(b"\n")) {
                eprintln!("flow::HookSink: failed to quarantine invalid outbox line into {}: {e:#}", path.display());
            }
        }
        Err(e) => {
            eprintln!("flow::HookSink: failed to open quarantine file {}: {e:#}", path.display());
        }
    }
}

fn read_cursor(cursor_path: &Path) -> u64 {
    fs::read_to_string(cursor_path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// Test-only: forces `write_cursor` to fail for one path, so tests need no `#[serial]`: #2093.
#[cfg(test)]
static FORCE_CURSOR_WRITE_FAILURE_PATHS: std::sync::OnceLock<Mutex<std::collections::HashSet<PathBuf>>> =
    std::sync::OnceLock::new();

/// Test-only seam that widens the `.last` read-modify-write window, keyed by path: #2453.
#[cfg(test)]
static LAST_STATUS_RACE_HOOKS: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, std::sync::mpsc::SyncSender<()>>>> =
    std::sync::OnceLock::new();

/// Its own map so arming one seam never fires the other: #2453.
#[cfg(test)]
static LAST_STATUS_TRUNCATE_HOOKS: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, std::sync::mpsc::SyncSender<()>>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn set_last_status_truncate_hook(path: &Path, tx: std::sync::mpsc::SyncSender<()>) {
    let map = LAST_STATUS_TRUNCATE_HOOKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    map.lock().unwrap().insert(path.to_path_buf(), tx);
}

#[cfg(test)]
fn clear_last_status_truncate_hook(path: &Path) {
    if let Some(map) = LAST_STATUS_TRUNCATE_HOOKS.get() {
        map.lock().unwrap().remove(path);
    }
}

#[cfg(test)]
fn fire_last_status_truncate_hook(path: &Path) {
    let tx = LAST_STATUS_TRUNCATE_HOOKS.get().and_then(|map| map.lock().unwrap().get(path).cloned());
    if let Some(tx) = tx {
        let _ = tx.send(());
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[cfg(test)]
fn set_last_status_race_hook(path: &Path, tx: std::sync::mpsc::SyncSender<()>) {
    let map = LAST_STATUS_RACE_HOOKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    map.lock().unwrap().insert(path.to_path_buf(), tx);
}

#[cfg(test)]
fn clear_last_status_race_hook(path: &Path) {
    if let Some(map) = LAST_STATUS_RACE_HOOKS.get() {
        map.lock().unwrap().remove(path);
    }
}

#[cfg(test)]
fn fire_last_status_race_hook(path: &Path) {
    let tx = LAST_STATUS_RACE_HOOKS.get().and_then(|map| map.lock().unwrap().get(path).cloned());
    if let Some(tx) = tx {
        let _ = tx.send(());
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[cfg(test)]
fn set_force_cursor_write_failure(path: &Path, fail: bool) {
    let set = FORCE_CURSOR_WRITE_FAILURE_PATHS.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let mut set = set.lock().unwrap();
    if fail {
        set.insert(path.to_path_buf());
    } else {
        set.remove(path);
    }
}

fn write_cursor(cursor_path: &Path, offset: u64) -> Result<()> {
    #[cfg(test)]
    if let Some(set) = FORCE_CURSOR_WRITE_FAILURE_PATHS.get() {
        if set.lock().unwrap().contains(cursor_path) {
            bail!("injected test failure: cursor write refused for {}", cursor_path.display());
        }
    }
    if let Some(parent) = cursor_path.parent() {
        fs::create_dir_all(parent).ok();
    }
    let tmp_path = cursor_path.with_extension("cursor.tmp");
    fs::write(&tmp_path, offset.to_string()).with_context(|| format!("writing {}", tmp_path.display()))?;
    fs::rename(&tmp_path, cursor_path).with_context(|| format!("renaming {} to {}", tmp_path.display(), cursor_path.display()))
}

/// Why `read_until`, never reading the whole tail: #2093.
fn next_pending_line(outbox_path: &Path, cursor: u64) -> Option<PendingLine> {
    let mut file = fs::File::open(outbox_path).ok()?;
    file.seek(SeekFrom::Start(cursor)).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let n = reader.read_until(b'\n', &mut buf).ok()?;
    if n == 0 || buf.last() != Some(&b'\n') {
        return None;
    }
    buf.pop(); // drop the trailing '\n' itself
    Some(PendingLine { raw: buf, next: cursor + n as u64 })
}

/// A torn line cut mid-character still counts as pending, to be quarantined: #3074.
struct PendingLine {
    raw: Vec<u8>,
    next: u64,
}

impl PendingLine {
    fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.raw)
    }

    fn is_utf8(&self) -> bool {
        std::str::from_utf8(&self.raw).is_ok()
    }
}

/// Streams in chunks for bounded memory: #2093.
pub fn undelivered_line_count(outbox_path: &Path, cursor: u64) -> usize {
    let Ok(mut file) = fs::File::open(outbox_path) else {
        return 0;
    };
    if file.seek(SeekFrom::Start(cursor)).is_err() {
        return 0;
    }
    let mut reader = BufReader::new(file);
    let mut chunk = [0u8; 8192];
    let mut count = 0usize;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => count += chunk[..n].iter().filter(|&&b| b == b'\n').count(),
            Err(_) => break,
        }
    }
    count
}

fn undelivered_byte_len(outbox_path: &Path, cursor: u64) -> u64 {
    fs::metadata(outbox_path).map(|m| m.len()).unwrap_or(0).saturating_sub(cursor)
}

/// Checked before the append, so one oversized write still lands once: #2093.
fn rule_over_cap(outbox_path: &Path, cursor: u64, max_outbox_mb: u64) -> bool {
    if max_outbox_mb == 0 {
        return false;
    }
    undelivered_byte_len(outbox_path, cursor) > max_outbox_mb.saturating_mul(1024 * 1024)
}

/// Why keyed on the cursor, not the undelivered size: #2093.
const DEFAULT_COMPACTION_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;

/// Why the marker brackets the rename and the cursor reset: #3074. Why it relocks: #3734.
fn maybe_compact_outbox(outbox_path: &Path, cursor_path: &Path, threshold_bytes: u64) -> bool {
    if let Err(e) = recover_compaction(outbox_path, cursor_path) {
        eprintln!("flow::HookSink: outbox compaction recovery failed for {}: {e:#}", outbox_path.display());
        return false;
    }
    let cursor = read_cursor(cursor_path);
    if cursor < threshold_bytes {
        return true;
    }
    if let Err(e) = compact_outbox(outbox_path, cursor_path, threshold_bytes) {
        eprintln!("flow::HookSink: outbox compaction failed for {}: {e:#}", outbox_path.display());
        return !compaction_marker_path(outbox_path).exists();
    }
    true
}

fn compaction_tmp_path(outbox_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.compact.tmp", outbox_path.display()))
}

fn compaction_marker_path(outbox_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.compacting", outbox_path.display()))
}

fn recover_compaction(outbox_path: &Path, cursor_path: &Path) -> Result<()> {
    let marker = compaction_marker_path(outbox_path);
    if !marker.exists() {
        return Ok(());
    }
    if !compaction_tmp_path(outbox_path).exists() {
        write_cursor(cursor_path, 0)?;
    }
    fs::remove_file(&marker).with_context(|| format!("removing {}", marker.display()))
}

fn compact_outbox(outbox_path: &Path, cursor_path: &Path, threshold_bytes: u64) -> Result<()> {
    let mut guard = darkmux_types::flock::lock_exclusive_current(outbox_path)?;
    // Re-checked under the lock; the caller's read was unlocked.
    let cursor = read_cursor(cursor_path);
    if cursor < threshold_bytes {
        return Ok(());
    }
    let file = guard.file();
    file.seek(SeekFrom::Start(cursor)).with_context(|| format!("seeking {}", outbox_path.display()))?;
    let mut remaining = Vec::new();
    file.read_to_end(&mut remaining).with_context(|| format!("reading tail of {}", outbox_path.display()))?;
    let tmp_path = compaction_tmp_path(outbox_path);
    // Written owner-only before the `set_permissions` below; not pinned by a test, keep it: #2259.
    write_owner_only_file(&tmp_path, &remaining)?;
    // Why the mode is also set explicitly (a stale temp file is reused): #2259.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting owner-only mode on {}", tmp_path.display()))?;
    }
    // Why the marker goes down before the rename: #3074.
    let marker = compaction_marker_path(outbox_path);
    fs::write(&marker, b"").with_context(|| format!("writing {}", marker.display()))?;
    fs::rename(&tmp_path, outbox_path)
        .with_context(|| format!("renaming {} to {}", tmp_path.display(), outbox_path.display()))?;
    drop(guard);
    write_cursor(cursor_path, 0)?;
    fs::remove_file(&marker).with_context(|| format!("removing {}", marker.display()))
}


const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const MAX_CLIENT_ERROR_ATTEMPTS: u32 = 3;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What all of a process's records together may wait for a first Keychain read: a short command would end
/// before its record went. Why: #4022.
const FIRST_READ_WAIT: Duration = Duration::from_millis(500);
const POST_TIMEOUT: Duration = Duration::from_secs(5);
const CURSOR_WRITE_STALL_THRESHOLD: u64 = 3;
const CURSOR_WRITE_WARNING_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
enum DeliveryOutcome {
    /// Why a 200 with rejections is consumed but reported: #1959, #2196.
    Success { receiver_rejected: Option<u64>, receiver_rejected_reasons: Vec<String> },
    ClientError,
    /// Why a 3xx is a permanent failure: #2093. The text is already quoted; do not quote it again: #2694.
    RedirectRefused(u16, String),
    RetryableFailure,
}

/// Why 408 and 429 retry without counting toward the give-up: #2093.
fn is_retryable_client_status(code: u16) -> bool {
    code == 429 || code == 408
}


struct DeliveryHeaders {
    delivery_id: String,
    event: String,
    machine_id: Option<String>,
    machine_uid: Option<String>,
    sender: String,
    timestamp_ms: u64,
    signature: Option<String>,
    /// What a dump prints in place of `signature` when its secret is unreadable: #3986.
    signature_shown: Option<String>,
    attribution: bool,
    extra: Vec<(String, String)>,
    /// What a dump prints: a Keychain value as `redacted-by-darkmux`, an unreadable one as not sent: #2183, #3986.
    extra_shown: Vec<(String, String)>,
}

/// Why a content-derived id (same id across retries, no side table): #2135.
fn delivery_id_for_line(line: &str) -> String {
    let hash = blake3::hash(line.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&hash.as_bytes()[..16]);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant 10xx
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
    )
}

/// Why an unsanitized header would retry the same line forever: #2135.
fn sanitize_header_value(raw: &str) -> String {
    const MAX_HEADER_VALUE_LEN: usize = 256;
    raw.chars()
        .map(|c| {
            let is_allowed = c.is_ascii() && {
                let b = c as u32;
                b == 0x09 || b == 0x20 || (0x21..=0x7E).contains(&b)
            };
            if is_allowed { c } else { '_' }
        })
        .take(MAX_HEADER_VALUE_LEN)
        .collect()
}

/// Why `sender` differs from the record's machine id: #2135.
#[allow(clippy::too_many_arguments)]
fn build_delivery_headers(
    line: &str,
    parsed: Option<&serde_json::Value>,
    delivery_id: &str,
    secrets: &RuleSecrets,
    attribution: bool,
) -> DeliveryHeaders {
    let event = sanitize_header_value(parsed.and_then(|v| v.get("action")).and_then(|v| v.as_str()).unwrap_or(""));
    let machine_id =
        parsed.and_then(|v| v.get("machine_id")).and_then(|v| v.as_str()).map(sanitize_header_value);
    let machine_uid =
        parsed.and_then(|v| v.get("machine_uid")).and_then(|v| v.as_str()).map(sanitize_header_value);
    let sender = sanitize_header_value(&schema::resolve_machine_id().unwrap_or_else(|| "unknown".to_string()));
    let timestamp_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    // Why not sanitized (the signature covers the raw body): #2135.
    let delivery_id = delivery_id.to_string();
    let signature = signature_over(&secrets.signing, timestamp_ms, line);
    let mut extra = Vec::with_capacity(secrets.headers.len());
    let mut extra_shown = Vec::with_capacity(secrets.headers.len());
    for (name, is_secret, value) in &secrets.headers {
        extra_shown.push((name.clone(), header_shown(value)));
        if let crate::ResolvedHookSecret::Ready(v) = value {
            // Checked when it was read, so a secret goes out whole. Why: #3792.
            let sent = if *is_secret { v.expose_for_hmac().to_string() } else { sanitize_header_value(v.expose_for_hmac()) };
            extra.push((name.clone(), sent));
        }
    }
    DeliveryHeaders {
        delivery_id,
        event,
        machine_id,
        machine_uid,
        sender,
        timestamp_ms,
        signature_shown: signature.clone().or_else(|| unreadable_shown(&secrets.signing)),
        signature,
        attribution,
        extra,
        extra_shown,
    }
}

fn signature_over(secret: &crate::ResolvedHookSecret, timestamp_ms: u64, line: &str) -> Option<String> {
    let crate::ResolvedHookSecret::Ready(secret) = secret else { return None };
    let signed_input = format!("{timestamp_ms}.{line}");
    let mac = crate::hmac_sha256::hmac_sha256_hex(secret.expose_for_hmac().as_bytes(), signed_input.as_bytes());
    Some(format!("sha256={mac}"))
}

/// How a dump shows a header that would not go out. Why: #3986.
fn unreadable_shown(secret: &crate::ResolvedHookSecret) -> Option<String> {
    match secret {
        crate::ResolvedHookSecret::Unreadable { item } => {
            Some(format!("<not sent: keychain item `{}` is unreadable>", sanitize_header_value(item)))
        }
        crate::ResolvedHookSecret::InvalidHeader { item, why } => {
            Some(format!("<not sent: keychain item `{}` holds a value no header can carry: {why}>", sanitize_header_value(item)))
        }
        _ => None,
    }
}

/// A value typed into config.json can be a secret too, so no value is shown. Why: #3726.
fn header_shown(value: &crate::ResolvedHookSecret) -> String {
    unreadable_shown(value).unwrap_or_else(|| darkmux_types::url_authority::REDACTED.to_string())
}

/// Why capped (untrusted receiver text): #2196.
const MAX_REJECTION_REASONS: usize = 3;

/// Why 120 columns, and why the width bound does not defeat forgery: #2196.
pub const MAX_REJECTION_REASON_DISPLAY_WIDTH: usize = 120;

pub(crate) const REJECTION_REASON_QUOTE_OVERHEAD: usize = 2;

/// Applied at write time and again at render time: #2196.
pub(crate) const REJECTION_REASON_RAW_BUDGET: usize = MAX_REJECTION_REASON_DISPLAY_WIDTH - REJECTION_REASON_QUOTE_OVERHEAD;

/// Why a tail is kept after the cut: #2196.
pub(crate) const REJECTION_REASON_TAIL_RESERVE: usize = 24;

/// Why a length ceiling beside the column ceiling, and why 4: #2196.
pub(crate) const REJECTION_REASON_CHARS_PER_COLUMN: usize = 4;

/// Why a category denylist, not an enumeration, and why `Cn` is version-coupled: #2196.
fn is_denylisted_category(c: char) -> bool {
    use unicode_general_category::GeneralCategory as GC;
    matches!(
        unicode_general_category::get_general_category(c),
        GC::Control
            | GC::Format
            | GC::PrivateUse
            | GC::Surrogate
            | GC::Unassigned
            | GC::LineSeparator
            | GC::ParagraphSeparator
    )
}

/// Five fixed code points that render blank in printable categories; why not `Default_Ignorable_Code_Point`: #2196.
fn is_blank_glyph_exception(c: char) -> bool {
    matches!(c, '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}' | '\u{2800}')
}

/// Category `Mn` like real accents, so the category check cannot drop them: #2196.
fn is_variation_selector(c: char) -> bool {
    matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}')
}

fn is_stripped_for_display(c: char) -> bool {
    is_denylisted_category(c) || is_blank_glyph_exception(c) || is_variation_selector(c)
}

/// Why `Cc` alone is not enough, and what the whitespace collapse does and does not defeat: #2196.
pub(crate) fn sanitize_reason_text(s: &str) -> String {
    let filtered: String = s.chars().filter(|c| !is_stripped_for_display(*c)).collect();
    strip_leading_zero_width(&collapse_whitespace_and_trim(&filtered))
}

/// Why a leading zero-width character is dropped (it would deface the opening quote): #2196.
fn strip_leading_zero_width(s: &str) -> String {
    s.trim_start_matches(|c| display_width(c) == 0).to_string()
}

/// Defeats forgery of an indented row only; flush-left rows close at the render site: #2196.
fn collapse_whitespace_and_trim(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !last_was_space {
                out.push(' ');
            }
            last_was_space = true;
        } else {
            out.push(c);
            last_was_space = false;
        }
    }
    out.trim().to_string()
}

/// Why `unicode-width`, not a hand-rolled table: #2196.
fn display_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Exported so other crates ask this one width question, with no width table of their own.
pub fn display_columns(s: &str) -> usize {
    pieces(s).map(|p| p.columns).sum()
}

/// Regional indicators pair from the start of each run, as a terminal pairs them: #3626.
struct Piece {
    at: usize,
    columns: usize,
    joins: bool,
    binds: bool,
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c, '\u{1F1E6}'..='\u{1F1FF}')
}

fn is_emoji_modifier(c: char) -> bool {
    matches!(c, '\u{1F3FB}'..='\u{1F3FF}')
}

fn pieces(s: &str) -> impl Iterator<Item = Piece> + '_ {
    let mut prev = None;
    let mut indicators = 0usize;
    s.char_indices().map(move |(at, c)| {
        let indicator = is_regional_indicator(c);
        let p = piece(at, prev, c, indicator && indicators % 2 == 1);
        indicators = if indicator { indicators + 1 } else { 0 };
        prev = Some(c);
        p
    })
}

fn piece(at: usize, prev: Option<char>, c: char, second_of_flag: bool) -> Piece {
    let after = prev.is_some();
    let binds = after && (second_of_flag || is_emoji_modifier(c) || prev == Some('\u{200D}'));
    let columns = match (is_regional_indicator(c), second_of_flag) {
        (true, true) => 0,
        (true, false) => 2,
        _ => display_width(c),
    };
    Piece { at, columns, joins: binds || (after && display_width(c) == 0), binds }
}

fn chars_for(columns: usize) -> usize {
    columns.saturating_mul(REJECTION_REASON_CHARS_PER_COLUMN)
}

fn fits(s: &str, columns: usize) -> bool {
    let mut width = 0usize;
    for (n, p) in pieces(s).enumerate() {
        width += p.columns;
        if width > columns || n + 1 > chars_for(columns) {
            return false;
        }
    }
    true
}

fn fitting<'a>(pieces: impl Iterator<Item = &'a Piece>, columns: usize) -> usize {
    let (mut width, mut n) = (0usize, 0usize);
    for p in pieces {
        if width + p.columns > columns || n + 1 > chars_for(columns) {
            break;
        }
        width += p.columns;
        n += 1;
    }
    n
}

fn head_end(pieces: &[Piece], columns: usize, len: usize) -> usize {
    let mut end = fitting(pieces.iter(), columns);
    while end > 0 && pieces.get(end).is_some_and(|p| p.binds) {
        end -= 1;
    }
    pieces.get(end).map_or(len, |p| p.at)
}

fn tail_range(pieces: &[Piece], columns: usize, len: usize) -> std::ops::Range<usize> {
    let start = pieces.len() - fitting(pieces.iter().rev(), columns);
    if start == pieces.len() {
        return len..len;
    }
    match (start..pieces.len()).find(|&i| !pieces[i].joins) {
        Some(i) => pieces[i].at..len,
        None => last_character(pieces, columns, len),
    }
}

fn last_character(pieces: &[Piece], columns: usize, len: usize) -> std::ops::Range<usize> {
    let base = pieces.iter().rposition(|p| !p.joins).unwrap_or(0);
    let n = fitting(pieces[base..].iter(), columns);
    match n {
        0 => len..len,
        _ => pieces[base].at..pieces.get(base + n).map_or(len, |p| p.at),
    }
}

/// Both a column and a character budget; a head and tail cut at a `…`: #2196. Never inside an emoji: #3626.
pub(crate) fn bound_reason_width(s: &str, budget: usize) -> String {
    if fits(s, budget) {
        return s.to_string();
    }
    let ellipsis_width = display_width('…');
    if budget <= ellipsis_width {
        return "…".to_string();
    }
    let tail_budget = REJECTION_REASON_TAIL_RESERVE.min((budget - ellipsis_width) / 2);
    let pieces: Vec<Piece> = pieces(s).collect();
    let head_end = head_end(&pieces, budget - ellipsis_width - tail_budget, s.len());
    let tail = tail_range(&pieces, tail_budget, s.len());
    if tail.start < head_end {
        // The head and tail would overlap: the text is one character with more marks than fit.
        format!("{}…", &s[..head_end])
    } else {
        format!("{}…{}", &s[..head_end], &s[tail])
    }
}

/// Sanitize before bounding: #2196.
fn truncate_reason(s: &str) -> String {
    bounded_for_display(s, REJECTION_REASON_RAW_BUDGET)
}

/// Exported so other crates printing remote-chosen text share one width rule: #3626.
pub fn bounded_for_display(s: &str, columns: usize) -> String {
    bound_reason_width(&sanitize_reason_text(s), columns)
}

/// Lenient on read; empty reasons drop before the cap is taken: #2196.
fn extract_rejection_reasons(body: &serde_json::Value) -> Vec<String> {
    body.get("results")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e.get("ok").and_then(serde_json::Value::as_bool) == Some(false))
                .filter_map(|e| e.get("error").and_then(serde_json::Value::as_str))
                .map(sanitize_reason_text)
                .filter(|s| !s.is_empty())
                .take(MAX_REJECTION_REASONS)
                .map(|s| bound_reason_width(&s, REJECTION_REASON_RAW_BUDGET))
                .collect()
        })
        .unwrap_or_default()
}

/// Quoted for attribution, re-sanitized for defense in depth, bounded again after escaping: #2196.
pub fn format_rejection_reasons_for_display(reasons: &[String]) -> String {
    reasons.iter().map(|r| quote_and_escape_untrusted(r)).collect::<Vec<_>>().join("; ")
}

/// The four steps are only correct together. Not idempotent across the escape: #2694.
pub(crate) fn quote_and_escape_untrusted(s: &str) -> String {
    let escaped = truncate_reason(s).replace('\\', "\\\\").replace('"', "\\\"");
    let bounded = bound_reason_width(&escaped, REJECTION_REASON_RAW_BUDGET);
    format!("\"{bounded}\"")
}

/// Why 60, the narrowest width a forged row is still distinguishable at: #2196.
pub const MIN_SUPPORTED_TERMINAL_WIDTH: usize = 60;

/// Deeper than the per-rule block's six-space indent: #2196.
pub(crate) const UNTRUSTED_TEXT_LINE_INDENT: usize = 8;

/// Why the wrap is owned here, at the render site, not in the sanitizer: #2196.
pub fn format_rejection_reasons_as_indented_lines(reasons: &[String]) -> Vec<String> {
    let indent = " ".repeat(UNTRUSTED_TEXT_LINE_INDENT);
    rejection_reason_display_lines(reasons, UNTRUSTED_TEXT_LINE_INDENT)
        .into_iter()
        .map(|line| format!("{indent}{line}"))
        .collect()
}

/// Matches doctor's `HINT_HEAD`: #2196.
pub const REJECTION_REASON_HINT_INDENT: usize = 10;

/// A floor so a deep prefix never wraps to one character per line.
const MIN_UNTRUSTED_CONTENT_BUDGET: usize = 20;

/// Returned without the prefix; the budget is a property of the finished line: #2196.
pub fn rejection_reason_display_lines(reasons: &[String], prefix_columns: usize) -> Vec<String> {
    wrap_to_display_width(&format_rejection_reasons_for_display(reasons), untrusted_content_budget(prefix_columns))
}

/// The `+ 1` keeps a full line one column short of the minimum width: #2694.
fn untrusted_content_budget(prefix_columns: usize) -> usize {
    MIN_SUPPORTED_TERMINAL_WIDTH.saturating_sub(prefix_columns + 1).max(MIN_UNTRUSTED_CONTENT_BUDGET)
}

/// The wrap closes the width-dependent vector, the sanitize pass the newline one: #2694.
pub fn untrusted_display_lines(text: &str, prefix_columns: usize) -> Vec<String> {
    wrap_to_display_width(&truncate_reason(text), untrusted_content_budget(prefix_columns))
}

fn wrap_to_display_width(s: &str, budget: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for word in s.split(' ') {
        let word_w: usize = word.chars().map(display_width).sum();
        if !cur.is_empty() && cur_w + 1 + word_w > budget {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        if word_w <= budget {
            if !cur.is_empty() {
                cur.push(' ');
                cur_w += 1;
            }
            cur.push_str(word);
            cur_w += word_w;
        } else {
            for c in word.chars() {
                let cw = display_width(c);
                if cur_w + cw > budget && !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                cur.push(c);
                cur_w += cw;
            }
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Every stderr line here is flush-left with `flow::HookSink: `, so indented lines cannot forge one: #2196.
fn receiver_rejection_stderr_lines(url: &str, n: u64, total: u64, reasons: &[String]) -> Vec<String> {
    let url = redact_url(url);
    let mut lines = vec![format!(
        "flow::HookSink: receiver at {url} accepted the request but rejected {n} record(s) inside it \
         ({total} so far) — see hook.fired.receiver_rejected"
    )];
    lines.extend(format_rejection_reasons_as_indented_lines(reasons));
    lines
}

fn try_post(url: &str, body: &str, headers: &DeliveryHeaders) -> DeliveryOutcome {
    // Re-validated at POST time: #2093.
    if let Err(e) = validate_hook_target_url(url) {
        eprintln!("flow::HookSink: try_post refusing to send — URL failed re-validation: {e:#}");
        return DeliveryOutcome::ClientError;
    }
    // `ureq` returns a 3xx as `Ok` with `redirects(0)`, so the `Ok` arm checks it: #2093.
    let agent = ureq::AgentBuilder::new().timeout(POST_TIMEOUT).redirects(0).build();
    let mut req = agent.post(url).set("Content-Type", "application/json");
    if headers.attribution {
        req = req
            .set("X-Darkmux-Delivery", &headers.delivery_id)
            .set("X-Darkmux-Event", &headers.event)
            .set("X-Darkmux-Sender", &headers.sender)
            .set("X-Darkmux-Timestamp", &headers.timestamp_ms.to_string());
        if let Some(m) = &headers.machine_id {
            req = req.set("X-Darkmux-Machine-Id", m);
        }
        if let Some(u) = &headers.machine_uid {
            req = req.set("X-Darkmux-Machine-Uid", u);
        }
        if let Some(sig) = &headers.signature {
            req = req.set("X-Darkmux-Signature", sig);
        }
    }
    // An operator header wins over an attribution header of the same name: #2183.
    for (name, value) in &headers.extra {
        req = req.set(name, value);
    }
    match req.send_string(body) {
        Ok(resp) => {
            let status = resp.status();
            if (300..400).contains(&status) {
                let location = resp.header("Location").unwrap_or("");
                // Quoted at the boundary so every consumer gets attributed text: #2694.
                let target_host = url::Url::parse(location)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_else(|| location.to_string());
                DeliveryOutcome::RedirectRefused(status, quote_and_escape_untrusted(&target_host))
            } else {
                // Body capped at 64 KiB.
                let mut buf = String::new();
                let _ = std::io::Read::take(resp.into_reader(), 65_536).read_to_string(&mut buf);
                let parsed_body = serde_json::from_str::<serde_json::Value>(&buf).ok();
                let receiver_rejected =
                    parsed_body.as_ref().and_then(|v| v.get("rejected").and_then(serde_json::Value::as_u64));
                let receiver_rejected_reasons =
                    parsed_body.as_ref().map(extract_rejection_reasons).unwrap_or_default();
                DeliveryOutcome::Success { receiver_rejected, receiver_rejected_reasons }
            }
        }
        Err(ureq::Error::Status(code, _resp)) if is_retryable_client_status(code) => DeliveryOutcome::RetryableFailure,
        Err(ureq::Error::Status(code, _resp)) if (400..500).contains(&code) => DeliveryOutcome::ClientError,
        // `BadHeader` is permanent, so it routes to the give-up path: #2135.
        Err(e) if e.kind() == ureq::ErrorKind::BadHeader => DeliveryOutcome::ClientError,
        Err(_) => DeliveryOutcome::RetryableFailure,
    }
}

/// Owner-only from the start: #2183, #2156.
fn write_owner_only_file(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("opening {} for owner-only write", path.display()))?;
        file.write_all(bytes).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
    }
}

/// `headers` is the redacted view; no configured header's value appears in a dump: #2183, #3726.
fn write_file_delivery(dir: &Path, delivery_id: &str, target_would_be: &str, headers: &DeliveryHeaders, body: &str) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating file-transport dir {}", dir.display()))?;
    let mut headers_obj = serde_json::Map::new();
    if headers.attribution {
        headers_obj.insert("X-Darkmux-Delivery".to_string(), serde_json::Value::String(headers.delivery_id.clone()));
        headers_obj.insert("X-Darkmux-Event".to_string(), serde_json::Value::String(headers.event.clone()));
        headers_obj.insert("X-Darkmux-Sender".to_string(), serde_json::Value::String(headers.sender.clone()));
        headers_obj
            .insert("X-Darkmux-Timestamp".to_string(), serde_json::Value::String(headers.timestamp_ms.to_string()));
        if let Some(m) = &headers.machine_id {
            headers_obj.insert("X-Darkmux-Machine-Id".to_string(), serde_json::Value::String(m.clone()));
        }
        if let Some(u) = &headers.machine_uid {
            headers_obj.insert("X-Darkmux-Machine-Uid".to_string(), serde_json::Value::String(u.clone()));
        }
        if let Some(sig) = &headers.signature_shown {
            headers_obj.insert("X-Darkmux-Signature".to_string(), serde_json::Value::String(sig.clone()));
        }
    }
    for (name, value) in &headers.extra_shown {
        headers_obj.insert(name.clone(), serde_json::Value::String(value.clone()));
    }
    let dump = serde_json::json!({
        "delivery_id": delivery_id,
        "target_would_be": target_would_be,
        "headers": headers_obj,
        "body": body,
    });
    let bytes = serde_json::to_vec_pretty(&dump).context("serializing file-transport dump")?;
    let path = dir.join(format!("{delivery_id}.json"));
    write_owner_only_file(&path, &bytes)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct StrayDrainResult {
    pub delivered: usize,
    pub failed: usize,
    pub remaining_undelivered: usize,
}

fn key_from_outbox_path(outbox_path: &Path) -> Option<String> {
    outbox_path.file_name()?.to_str()?.strip_suffix(".outbox.jsonl").map(str::to_string)
}

/// One pass, no retry; the first failure stops and leaves the cursor: #2093.
pub fn drain_stray_file(outbox_path: &Path, to_url: &str) -> Result<StrayDrainResult> {
    validate_loopback_http_url(to_url).context("--to")?;
    let key = key_from_outbox_path(outbox_path)
        .ok_or_else(|| anyhow!("{} is not a *.outbox.jsonl file", outbox_path.display()))?;
    let cursor_path = outbox_path.with_file_name(format!("{key}.cursor"));
    let mut cursor = read_cursor(&cursor_path);
    let mut result = StrayDrainResult::default();
    while let Some(pending) = next_pending_line(outbox_path, cursor) {
        let (line, new_cursor) = (pending.text(), pending.next);
        if !pending.is_utf8() {
            quarantine_line(outbox_path, &pending.raw);
            result.failed += 1;
            cursor = new_cursor;
            write_cursor(&cursor_path, cursor)?;
            continue;
        }
        let parsed: Option<serde_json::Value> = serde_json::from_str(&line).ok();
        // Unsigned: the stray file's rule and its secret no longer exist: #2135.
        let delivery_id = delivery_id_for_line(&line);
        let headers = build_delivery_headers(&line, parsed.as_ref(), &delivery_id, &RuleSecrets::none(), true);
        match try_post(to_url, &line, &headers) {
            DeliveryOutcome::Success { .. } => {
                result.delivered += 1;
                cursor = new_cursor;
                write_cursor(&cursor_path, cursor)?;
            }
            _ => {
                result.failed += 1;
                break;
            }
        }
    }
    result.remaining_undelivered = undelivered_line_count(outbox_path, cursor);
    Ok(result)
}

struct RuleRuntime {
    rule: ResolvedRule,
    backoff: Mutex<Duration>,
    next_attempt: Mutex<Instant>,
    /// Reset on success or give-up; reported as `attempt` on the hook record.
    attempt_count: Mutex<u32>,
    /// Why separate from `attempt_count`: #2093.
    client_error_count: Mutex<u32>,
    /// Never reset: a monotonic count of what was lost: #2093.
    dropped_appends: AtomicU64,
    last_drop_warning: Mutex<Option<Instant>>,
    /// Reset only by a successful cursor write, never by a delivery outcome: #2093.
    cursor_write_failures: AtomicU64,
    stall: Mutex<Option<StallReason>>,
    secrets: Mutex<SecretStore>,
    /// When to look next for a secret stall that another process left in the status: #3986.
    next_leftover_check: Mutex<Instant>,
    last_cursor_write_warning: Mutex<Option<Instant>>,
    non_record_lines: AtomicU64,
    /// Shared so an orphaned thread decrements it when it finishes: #2183.
    orphaned_transforms: Arc<AtomicU32>,
    /// Why a full orphan cap for a while promotes the rule to `stalled`: #2183.
    consecutive_busy: AtomicU32,
    last_busy_warning: Mutex<Option<Instant>>,
}

impl RuleRuntime {
    fn new(rule: ResolvedRule) -> Self {
        Self::with_secret_reader(rule, Arc::new(crate::keychain_backed))
    }

    fn with_secret_reader(rule: ResolvedRule, reader: SecretReader) -> Self {
        Self {
            secrets: Mutex::new(SecretStore { known: rule.secrets.clone(), reading: None, reader }),
            next_leftover_check: Mutex::new(Instant::now()),
            rule,
            backoff: Mutex::new(INITIAL_BACKOFF),
            next_attempt: Mutex::new(Instant::now()),
            attempt_count: Mutex::new(0),
            client_error_count: Mutex::new(0),
            dropped_appends: AtomicU64::new(0),
            last_drop_warning: Mutex::new(None),
            cursor_write_failures: AtomicU64::new(0),
            stall: Mutex::new(None),
            last_cursor_write_warning: Mutex::new(None),
            non_record_lines: AtomicU64::new(0),
            orphaned_transforms: Arc::new(AtomicU32::new(0)),
            consecutive_busy: AtomicU32::new(0),
            last_busy_warning: Mutex::new(None),
        }
    }

    fn stall(&self) -> Option<StallReason> {
        *self.stall.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the stall it replaces.
    fn set_stall(&self, stall: Option<StallReason>) -> Option<StallReason> {
        std::mem::replace(&mut *self.stall.lock().unwrap_or_else(|e| e.into_inner()), stall)
    }

    /// Starts no read: only a rule that waits reads the Keychain again. Why: #3986.
    fn known_secrets(&self) -> RuleSecrets {
        self.secrets.lock().unwrap_or_else(|e| e.into_inner()).known.clone()
    }

    fn secrets_now(&self) -> SecretsNow {
        self.secrets.lock().unwrap_or_else(|e| e.into_inner()).poll()
    }

    /// A `file` rule sends nothing, so its dump shows the unreadable secret and it never waits. Why: #3986.
    fn waits_for(&self, secrets: &RuleSecrets) -> Option<(StallReason, String)> {
        if self.rule.file_dir.is_some() { None } else { secrets.unreadable() }
    }

    /// Another process may have rewritten the status, so it is compared, and written only when it differs. With
    /// nothing left to send, a stall written here would be one no delivery clears. Why: #3986.
    fn say_waiting(&self, stall: StallReason, why: &str) {
        self.set_stall(Some(stall));
        if next_pending_line(&self.rule.outbox_path, read_cursor(&self.rule.cursor_path)).is_none() {
            return;
        }
        let shown = read_last_status(&self.rule.last_status_path).map(|s| (s.stall(), s.error));
        if shown != Some((Some(stall), Some(why.to_string()))) {
            write_last_status(self, false, Some(why));
        }
    }

    /// A record is unsent, or is being sent, and no attempt has failed.
    fn first_send_runs(&self) -> bool {
        if Instant::now() < *self.next_attempt.lock().unwrap() {
            return false;
        }
        next_pending_line(&self.rule.outbox_path, read_cursor(&self.rule.cursor_path)).is_some()
            || matches!(darkmux_types::flock::try_lock_exclusive(&self.rule.drain_lock_path), Ok(None))
    }

    /// Only the status: this process goes on without the stall, and the read may still end. Why: #4022.
    fn say_unanswered(&self) {
        let Some((stall, why)) = self.known_secrets().unanswered() else { return };
        if next_pending_line(&self.rule.outbox_path, read_cursor(&self.rule.cursor_path)).is_some() {
            write_status_with_stall(self, Some(stall), false, Some(&why), None, Vec::new());
        }
    }

    /// A process that can send clears, about once a minute, a secret stall that another left behind. Why: #3986.
    fn clear_leftover_secret_stall(&self) {
        if Instant::now() < *self.next_leftover_check.lock().unwrap() {
            return;
        }
        let known = self.known_secrets();
        if known.unread() || self.waits_for(&known).is_some() {
            return;
        }
        *self.next_leftover_check.lock().unwrap() = Instant::now() + MAX_BACKOFF;
        let path = &self.rule.last_status_path;
        if let Some(left) = read_last_status(path).filter(|s| s.stall().is_some_and(StallReason::is_secret)) {
            write_cursor_write_status(path, left.cursor_write_failures, None);
        }
    }
}

const MAX_CONSECUTIVE_BUSY_BEFORE_STALL: u32 = 3;

fn apply_backoff(rt: &RuleRuntime) {
    let mut backoff = rt.backoff.lock().unwrap();
    let wait = *backoff;
    *rt.next_attempt.lock().unwrap() = Instant::now() + wait;
    *backoff = (*backoff * 2).min(MAX_BACKOFF);
}

/// Why a failed cursor write backs off instead of resetting (a redelivery storm): #2093.
fn advance_cursor(rt: &RuleRuntime, new_cursor: u64) -> bool {
    match write_cursor(&rt.rule.cursor_path, new_cursor) {
        Ok(()) => {
            rt.cursor_write_failures.store(0, Ordering::Release);
            rt.set_stall(None);
            reset_backoff(rt);
            true
        }
        Err(e) => {
            let failures = rt.cursor_write_failures.fetch_add(1, Ordering::AcqRel) + 1;
            let should_log = {
                let mut last = rt.last_cursor_write_warning.lock().unwrap();
                let now = Instant::now();
                let should = last.map(|prev| now.duration_since(prev) >= CURSOR_WRITE_WARNING_INTERVAL).unwrap_or(true);
                if should {
                    *last = Some(now);
                }
                should
            };
            if should_log {
                eprintln!(
                    "flow::HookSink: rule #{} failed to persist delivery cursor to {}: {e:#} \
                     ({failures} consecutive cursor-write failure(s) — backing off, not retrying immediately)",
                    rt.rule.index,
                    rt.rule.cursor_path.display()
                );
            }
            let stall = (failures >= CURSOR_WRITE_STALL_THRESHOLD).then_some(StallReason::CursorWrite);
            if stall.is_some() {
                rt.set_stall(stall);
            }
            write_cursor_write_status(&rt.rule.last_status_path, failures, stall);
            apply_backoff(rt);
            false
        }
    }
}

fn reset_backoff(rt: &RuleRuntime) {
    *rt.backoff.lock().unwrap() = INITIAL_BACKOFF;
    *rt.next_attempt.lock().unwrap() = Instant::now();
    *rt.attempt_count.lock().unwrap() = 0;
    *rt.client_error_count.lock().unwrap() = 0;
}

#[allow(clippy::too_many_arguments)]
fn emit_hook_record(
    report_sink: &dyn FlowSink,
    success: bool,
    rt: &RuleRuntime,
    delivered_line: &str,
    attempt: u32,
    error: Option<&str>,
    delivery_id: &str,
) {
    emit_hook_record_with(report_sink, success, rt, delivered_line, attempt, error, None, &[], delivery_id)
}

#[allow(clippy::too_many_arguments)]
fn emit_hook_record_with(
    report_sink: &dyn FlowSink,
    success: bool,
    rt: &RuleRuntime,
    delivered_line: &str,
    attempt: u32,
    error: Option<&str>,
    receiver_rejected: Option<u64>,
    receiver_rejected_reasons: &[String],
    delivery_id: &str,
) {
    let rule = &rt.rule;
    // Valid JSON with no `action` is counted, never quarantined: #2093.
    let parse_result = serde_json::from_str::<serde_json::Value>(delivered_line);
    let parsed = parse_result.as_ref().ok();
    let action_val = parsed.and_then(|v| v.get("action")).and_then(|v| v.as_str()).map(str::to_string);
    if parse_result.is_ok() && action_val.is_none() {
        rt.non_record_lines.fetch_add(1, Ordering::Relaxed);
    }
    let hash = parsed.and_then(|v| v.get("hash")).and_then(|v| v.as_str()).map(str::to_string);
    let host = target_host(&rule.url);

    let rejected_count = receiver_rejected.filter(|n| *n > 0);
    let delivery = crate::payload::HookDeliveryPayload {
        rule_index: rule.index,
        target_host: host.clone(),
        // `null`, never `""`: a blank action would be an untrue claim.
        delivered_action: action_val,
        attempt,
        delivery_id: Some(delivery_id.to_string()),
        delivered_hash: hash,
        error: error.map(str::to_string),
        receiver_rejected: rejected_count,
        // Never emitted empty, so an older reader sees no difference: #2196.
        receiver_rejected_reasons: (!receiver_rejected_reasons.is_empty()).then(|| receiver_rejected_reasons.to_vec()),
    };

    let payload = if success {
        crate::Payload::HookFired(delivery)
    } else {
        crate::Payload::HookFailed(crate::payload::HookFailedPayload::Delivery(delivery))
    };
    let action = payload.action();
    // Why three levels, not two: #2273.
    let level = if !success {
        Level::Error
    } else if rejected_count.is_some() {
        Level::Warn
    } else {
        Level::Info
    };
    let rec = FlowRecord {
        ts: schema::ts_utc_now(),
        level,
        category: Category::Machinery,
        tier: Tier::Darkmux,
        stage: Stage::Ship,
        action,
        handle: host,
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(crate::FlowSource::Hook),
        model: None,
        reasoning: None,
        mission_id: None,
        // Left `None`: `record_to` stamps it as for every producer: #2093.
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: Some(payload),
    };
    let label = rec.action.to_string();
    if let Err(e) = crate::record_to(report_sink, rec) {
        eprintln!("flow::HookSink: failed to emit {label}: {e:#}");
    }
}

/// A distinct action so a dump is never read as a delivery: #2183.
fn emit_dry_run_record(report_sink: &dyn FlowSink, rt: &RuleRuntime, delivered_line: &str, delivery_id: &str, dump_path: &Path) {
    let parsed: Option<serde_json::Value> = serde_json::from_str(delivered_line).ok();
    let action_val = parsed.as_ref().and_then(|v| v.get("action")).and_then(|v| v.as_str()).map(str::to_string);
    let payload = crate::Payload::HookDryRun(crate::payload::HookDryRunPayload {
        rule_index: rt.rule.index,
        delivered_action: action_val,
        delivery_id: delivery_id.to_string(),
        dump_path: dump_path.display().to_string(),
    });
    let rec = FlowRecord {
        ts: schema::ts_utc_now(),
        level: Level::Info,
        category: Category::Machinery,
        tier: Tier::Darkmux,
        stage: Stage::Ship,
        action: crate::FlowAction::HookDryRun,
        handle: rt.rule.url.clone(),
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(crate::FlowSource::Hook),
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: Some(payload),
    };
    if let Err(e) = crate::record_to(report_sink, rec) {
        eprintln!("flow::HookSink: failed to emit hook.dry_run: {e:#}");
    }
}

fn maybe_warn_dropped(rt: &RuleRuntime, report_sink: &dyn FlowSink, max_outbox_mb: u64, dropped_count: u64) {
    const WARNING_INTERVAL: Duration = Duration::from_secs(60);
    let now = Instant::now();
    {
        let mut last = rt.last_drop_warning.lock().unwrap();
        if let Some(prev) = *last {
            if now.duration_since(prev) < WARNING_INTERVAL {
                return;
            }
        }
        *last = Some(now);
    }
    let reason =
        format!("outbox over the {max_outbox_mb} MiB cap — {dropped_count} write(s) dropped for this rule so far");
    let host = target_host(&rt.rule.url);
    let rec = FlowRecord {
        ts: schema::ts_utc_now(),
        level: Level::Error,
        category: Category::Machinery,
        tier: Tier::Darkmux,
        stage: Stage::Ship,
        action: crate::FlowAction::HookFailed,
        handle: host,
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(crate::FlowSource::Hook),
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: Some(crate::Payload::HookFailed(crate::payload::HookFailedPayload::Notice(crate::payload::HookNoticePayload {
            rule_index: rt.rule.index,
            target_host: target_host(&rt.rule.url),
            error: reason,
            dropped_count: Some(dropped_count),
            orphaned_transforms: None,
        }))),
    };
    if let Err(e) = crate::record_to(report_sink, rec) {
        eprintln!("flow::HookSink: failed to emit hook.failed (dropped-append warning): {e:#}");
    }
}

/// Rate-limited but never silent: #2183.
fn maybe_warn_busy(rt: &RuleRuntime, report_sink: &dyn FlowSink, orphan_count: u32) {
    const WARNING_INTERVAL: Duration = Duration::from_secs(60);
    let now = Instant::now();
    {
        let mut last = rt.last_busy_warning.lock().unwrap();
        if let Some(prev) = *last {
            if now.duration_since(prev) < WARNING_INTERVAL {
                return;
            }
        }
        *last = Some(now);
    }
    let reason = format!("transform backlogged: {orphan_count} timed-out evaluation(s) still running");
    write_last_status(rt, false, Some(&reason));
    let host = target_host(&rt.rule.url);
    let rec = FlowRecord {
        ts: schema::ts_utc_now(),
        level: Level::Error,
        category: Category::Machinery,
        tier: Tier::Darkmux,
        stage: Stage::Ship,
        action: crate::FlowAction::HookFailed,
        handle: host,
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(crate::FlowSource::Hook),
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: Some(crate::Payload::HookFailed(crate::payload::HookFailedPayload::Notice(crate::payload::HookNoticePayload {
            rule_index: rt.rule.index,
            target_host: target_host(&rt.rule.url),
            error: reason,
            dropped_count: None,
            orphaned_transforms: Some(orphan_count),
        }))),
    };
    if let Err(e) = crate::record_to(report_sink, rec) {
        eprintln!("flow::HookSink: failed to emit hook.failed (busy warning): {e:#}");
    }
}

fn drainer_loop(
    rules: Vec<Arc<RuleRuntime>>,
    stop: Arc<AtomicBool>,
    nudge: Arc<(Mutex<bool>, Condvar)>,
    report_sink: Arc<dyn FlowSink>,
) {
    while !stop.load(Ordering::Acquire) {
        let mut did_work = false;
        for rt in &rules {
            if stop.load(Ordering::Acquire) {
                return;
            }
            did_work |= drain_rule(rt, report_sink.as_ref());
        }
        if !did_work && !stop.load(Ordering::Acquire) {
            wait_for_nudge(&nudge);
        }
    }
}

/// Why a poisoned lock is recovered, not propagated: #2093.
fn wait_for_nudge(nudge: &(Mutex<bool>, Condvar)) {
    let (lock, cvar) = nudge;
    let pending = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !*pending {
        let (mut pending, _timeout) = cvar.wait_timeout(pending, POLL_INTERVAL).unwrap_or_else(|e| e.into_inner());
        *pending = false;
    } else {
        drop(pending);
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

fn drain_rule(rt: &RuleRuntime, report_sink: &dyn FlowSink) -> bool {
    let _ = fs::write(heartbeat_path(&rt.rule.cursor_path), schema::ts_utc_now());
    if Instant::now() < *rt.next_attempt.lock().unwrap() {
        return false;
    }
    // Why the drain lock spans read-cursor, POST and write-cursor: #2093.
    let Ok(Some(_drain_lock)) = darkmux_types::flock::try_lock_exclusive(&rt.rule.drain_lock_path) else {
        return false;
    };
    if rt.stall().is_some() && !stall_cleared(rt) {
        return false;
    }
    rt.clear_leftover_secret_stall();
    if !maybe_compact_outbox(&rt.rule.outbox_path, &rt.rule.cursor_path, DEFAULT_COMPACTION_THRESHOLD_BYTES) {
        return false;
    }
    let cursor = read_cursor(&rt.rule.cursor_path);
    let Some(pending) = next_pending_line(&rt.rule.outbox_path, cursor) else {
        return false;
    };
    if !first_read_done(rt) {
        return false;
    }
    let (line, new_cursor) = (pending.text(), pending.next);
    let delivery_id = delivery_id_for_line(&line);
    Pending { rt, report_sink, line: &line, utf8: pending.is_utf8(), raw: &pending.raw, new_cursor, delivery_id }.deliver();
    true
}

/// Why a stalled rule probes the cursor before delivering anything: #2093.
fn stall_cleared(rt: &RuleRuntime) -> bool {
    // Why a busy stall skips the cursor probe: #2183.
    if rt.orphaned_transforms.load(Ordering::Acquire) >= crate::hook_transform::MAX_ORPHANED_TRANSFORM_THREADS_PER_RULE
    {
        apply_backoff(rt);
        return false;
    }
    if !secrets_ready(rt) {
        return false;
    }
    let probe_cursor = read_cursor(&rt.rule.cursor_path);
    if write_cursor(&rt.rule.cursor_path, probe_cursor).is_err() {
        note_cursor_holds_it_now(rt);
        apply_backoff(rt);
        return false;
    }
    rt.set_stall(None);
    rt.cursor_write_failures.store(0, Ordering::Release);
    // Status must not name a cause that has passed while the next delivery is still being tried: #3986.
    write_cursor_write_status(&rt.rule.last_status_path, 0, None);
    rt.consecutive_busy.store(0, Ordering::Release);
    reset_backoff(rt);
    true
}

/// The first read starts here, with a record to send, and what it finds is known before anything is sent or said
/// to wait. Why: #4022.
fn first_read_done(rt: &RuleRuntime) -> bool {
    if !rt.known_secrets().unread() {
        return true;
    }
    let now = rt.secrets_now();
    if now.secrets.unread() && !now.reading {
        apply_backoff(rt);
    }
    !now.secrets.unread()
}

/// While a read runs, the next poll only looks for its result; a read that failed backs off. Why: #3986.
fn secrets_ready(rt: &RuleRuntime) -> bool {
    let now = rt.secrets_now();
    let Some((stall, why)) = rt.waits_for(&now.secrets) else { return true };
    if !now.reading || rt.stall() != Some(stall) {
        rt.say_waiting(stall, &why);
    }
    if !now.reading {
        apply_backoff(rt);
    }
    false
}

/// What stalled the rule has passed, and now its cursor holds it. Why: #3986.
fn note_cursor_holds_it_now(rt: &RuleRuntime) {
    let stall = Some(StallReason::CursorWrite);
    if rt.stall() != stall {
        rt.set_stall(stall);
        let failures = rt.cursor_write_failures.fetch_add(1, Ordering::AcqRel) + 1;
        write_cursor_write_status(&rt.rule.last_status_path, failures, stall);
    }
}

struct Pending<'a> {
    rt: &'a RuleRuntime,
    report_sink: &'a dyn FlowSink,
    line: &'a str,
    utf8: bool,
    raw: &'a [u8],
    new_cursor: u64,
    delivery_id: String,
}

impl Pending<'_> {
    fn bump_attempt(&self) -> u32 {
        let mut c = self.rt.attempt_count.lock().unwrap();
        *c += 1;
        *c
    }

    fn give_up(&self, attempt: u32, reason: &str) {
        advance_cursor(self.rt, self.new_cursor);
        write_last_status(self.rt, false, Some(reason));
        emit_hook_record(self.report_sink, false, self.rt, self.line, attempt, Some(reason), &self.delivery_id);
    }

    fn quarantine(&self, reason: &str) {
        quarantine_line(&self.rt.rule.outbox_path, self.raw);
        self.give_up(1, reason);
    }

    fn deliver(&self) {
        let rt = self.rt;
        // Invalid JSON is quarantined and skipped, never POSTed: #2093.
        let parsed = if self.utf8 { serde_json::from_str::<serde_json::Value>(self.line).ok() } else { None };
        let Some(parsed) = parsed else {
            self.quarantine("invalid outbox line");
            return;
        };
        let Some(body) = self.body() else {
            return;
        };
        let secrets = rt.known_secrets();
        if let Some((stall, why)) = rt.waits_for(&secrets) {
            self.on_unreadable_secret(stall, &why);
            return;
        }
        // Why the signature covers the transformed body: #2183.
        let headers = build_delivery_headers(
            &body,
            Some(&parsed),
            &self.delivery_id,
            &secrets,
            rt.rule.attribution_headers,
        );
        if let Some(dir) = &rt.rule.file_dir {
            self.deliver_to_file(dir, &headers, &body);
            return;
        }
        match try_post(&rt.rule.url, &body, &headers) {
            DeliveryOutcome::Success { receiver_rejected, receiver_rejected_reasons } => {
                self.on_success(receiver_rejected, receiver_rejected_reasons)
            }
            DeliveryOutcome::ClientError => self.on_client_error(),
            DeliveryOutcome::RedirectRefused(status, target_host) => self.on_redirect(status, &target_host),
            DeliveryOutcome::RetryableFailure => self.on_retryable(),
        }
    }

    fn body(&self) -> Option<String> {
        match &self.rt.rule.transform {
            None => Some(self.line.to_string()),
            Some(adapter) => self.transformed(adapter),
        }
    }

    /// Evaluated at delivery, never enqueue; every failure is terminal, never retried: #2183, #2178.
    fn transformed(&self, adapter: &crate::hook_transform::LoadedAdapter) -> Option<String> {
        use crate::hook_transform::TransformOutcome;
        let rt = self.rt;
        let outcome = crate::hook_transform::apply_transform(
            &adapter.source,
            self.line,
            Duration::from_millis(darkmux_types::config_access::hooks_jq_timeout_ms()),
            darkmux_types::config_access::hooks_jq_max_output_bytes() as usize,
            &rt.orphaned_transforms,
        );
        match outcome {
            TransformOutcome::Body(b) => {
                rt.consecutive_busy.store(0, Ordering::Release);
                Some(b)
            }
            TransformOutcome::Error(e) => {
                rt.consecutive_busy.store(0, Ordering::Release);
                self.quarantine(&format!("transform `{}` failed: {e}", adapter.path.display()));
                None
            }
            TransformOutcome::Busy => {
                self.on_busy();
                None
            }
        }
    }

    /// Busy says nothing about the line: back off, never quarantine; a long busy run stalls the rule: #2183.
    fn on_busy(&self) {
        let rt = self.rt;
        let orphan_count = rt.orphaned_transforms.load(Ordering::Acquire);
        let busy_count = rt.consecutive_busy.fetch_add(1, Ordering::AcqRel) + 1;
        let stall = Some(StallReason::TransformBacklog);
        if busy_count >= MAX_CONSECUTIVE_BUSY_BEFORE_STALL && rt.set_stall(stall) != stall {
            // Persisted at once, never behind the warning's rate limit: #2183.
            write_cursor_write_status(
                &rt.rule.last_status_path,
                rt.cursor_write_failures.load(Ordering::Acquire),
                stall,
            );
        }
        maybe_warn_busy(rt, self.report_sink, orphan_count);
        apply_backoff(rt);
    }

    /// The record waits in the outbox; [`stall_cleared`] reads the secret again after the backoff, so a command
    /// that is about to exit leaves no read running. Why: #3986.
    fn on_unreadable_secret(&self, stall: StallReason, why: &str) {
        let rt = self.rt;
        rt.say_waiting(stall, why);
        eprintln!("flow::HookSink: rule #{} is waiting, nothing sent: {why}", rt.rule.index);
        apply_backoff(rt);
    }

    fn deliver_to_file(&self, dir: &Path, headers: &DeliveryHeaders, body: &str) {
        let rt = self.rt;
        match write_file_delivery(dir, &self.delivery_id, &rt.rule.url, headers, body) {
            Ok(()) => {
                advance_cursor(rt, self.new_cursor);
                write_last_status(rt, true, None);
                let dump_path = dir.join(format!("{}.json", self.delivery_id));
                emit_dry_run_record(self.report_sink, rt, self.line, &self.delivery_id, &dump_path);
            }
            Err(e) => {
                // A file-write failure retries like a network failure; the record is fine.
                eprintln!("flow::HookSink: file-transport write to {} failed: {e:#}", dir.display());
                apply_backoff(rt);
            }
        }
    }

    fn on_success(&self, receiver_rejected: Option<u64>, receiver_rejected_reasons: Vec<String>) {
        let rt = self.rt;
        let attempt = self.bump_attempt();
        advance_cursor(rt, self.new_cursor);
        // Why two writes, and why reasons ride the count's gate: #2273, #2196.
        let rejected_for_status = receiver_rejected.filter(|n| *n > 0);
        let reasons_for_status: Vec<String> =
            if rejected_for_status.is_some() { receiver_rejected_reasons } else { Vec::new() };
        // The total is written before the status that names it.
        let total = rejected_for_status
            .map(|n| (n, add_receiver_rejected(&rt.rule.outbox_path, &rt.rule.receiver_rejected_path, n)));
        write_last_status_full(rt, true, None, rejected_for_status, reasons_for_status.clone());
        if let Some((n, total)) = total {
            // Quoted, and on its own indented lines: #2196.
            for line in receiver_rejection_stderr_lines(&rt.rule.url, n, total, &reasons_for_status) {
                eprintln!("{line}");
            }
        }
        emit_hook_record_with(
            self.report_sink,
            true,
            rt,
            self.line,
            attempt,
            None,
            receiver_rejected,
            &reasons_for_status,
            &self.delivery_id,
        );
    }

    fn on_client_error(&self) {
        let attempt = self.bump_attempt();
        // Why the give-up counts client errors only: #2093.
        let client_errors = {
            let mut c = self.rt.client_error_count.lock().unwrap();
            *c += 1;
            *c
        };
        if client_errors >= MAX_CLIENT_ERROR_ATTEMPTS {
            self.give_up(attempt, &format!("4xx response, skipped after {client_errors} client-error attempts"));
        } else {
            apply_backoff(self.rt);
        }
    }

    /// Why a redirect is permanent: #2093.
    fn on_redirect(&self, status: u16, target_host: &str) {
        let attempt = self.bump_attempt();
        self.give_up(attempt, &format!("redirect refused: {status} to {target_host}"));
    }

    fn on_retryable(&self) {
        self.bump_attempt();
        apply_backoff(self.rt);
    }
}


pub struct HookSink {
    outbox_dir: PathBuf,
    rules: Vec<Arc<RuleRuntime>>,
    stop: Arc<AtomicBool>,
    nudge: Arc<(Mutex<bool>, Condvar)>,
    drainer: Mutex<Option<JoinHandle<()>>>,
    /// Read once at construction. `0` means no cap: #2093.
    max_outbox_mb: u64,
    /// `write()` needs its own handle: the cap decision runs on the caller's thread: #2093.
    report_sink: Arc<dyn FlowSink>,
    /// What is left of [`FIRST_READ_WAIT`].
    first_read_wait: Mutex<Duration>,
}

impl HookSink {
    /// `report_sink` is a snapshot of the other sinks: see the module doc: #2093.
    pub fn new(rules: &[HookRule], outbox_dir: PathBuf, report_sink: Arc<dyn FlowSink>) -> Result<Self> {
        Self::new_with_max_outbox_mb_override(rules, outbox_dir, report_sink, None)
    }

    /// Test-only cap injection, so tests mutate no process-global env: #2643.
    #[cfg(test)]
    fn new_for_test_with_max_outbox_mb(
        rules: &[HookRule],
        outbox_dir: PathBuf,
        report_sink: Arc<dyn FlowSink>,
        max_outbox_mb: u64,
    ) -> Result<Self> {
        Self::new_with_max_outbox_mb_override(rules, outbox_dir, report_sink, Some(max_outbox_mb))
    }

    fn new_with_max_outbox_mb_override(
        rules: &[HookRule],
        outbox_dir: PathBuf,
        report_sink: Arc<dyn FlowSink>,
        max_outbox_mb_override: Option<u64>,
    ) -> Result<Self> {
        // Why an unregistered `match.level`/`category` refuses the whole sink: #2947.
        let bad = darkmux_types::config_enum::bad_hook_rule_values(rules);
        if !bad.is_empty() {
            let lines: Vec<String> = bad.iter().map(|b| format!("{}. {}", b.summary(), b.valid_line())).collect();
            anyhow::bail!("hook rule value refused (#2947):\n  {}", lines.join("\n  "));
        }
        // Why rules resolve one at a time (a bad transform disables only its rule): #2183.
        warn_unmatchable_rules(rules);
        let resolved = resolve_isolating_rules(rules, &outbox_dir)?;
        // Best effort: construction must not fail over on-disk damage: #2093.
        for r in &resolved {
            if let Err(e) = ensure_trailing_newline(&r.outbox_path) {
                eprintln!("flow::HookSink: failed to check/fix trailing newline on {}: {e:#}", r.outbox_path.display());
            }
        }
        let rule_runtimes: Vec<Arc<RuleRuntime>> = resolved
            .into_iter()
            .map(|r| Arc::new(RuleRuntime::new(r)))
            .collect();

        let stop = Arc::new(AtomicBool::new(false));
        let nudge = Arc::new((Mutex::new(false), Condvar::new()));
        // Read once at construction; the test override wins: #2643.
        let max_outbox_mb =
            max_outbox_mb_override.unwrap_or_else(darkmux_types::config_access::hooks_max_outbox_mb);

        let thread_rules = rule_runtimes.clone();
        let thread_stop = stop.clone();
        let thread_nudge = nudge.clone();
        let thread_report_sink = report_sink.clone();
        let handle = std::thread::Builder::new()
            .name("hook-drainer".to_string())
            .spawn(move || drainer_loop(thread_rules, thread_stop, thread_nudge, thread_report_sink))
            .context("spawning hook drainer thread")?;

        Ok(Self {
            outbox_dir,
            rules: rule_runtimes,
            stop,
            nudge,
            drainer: Mutex::new(Some(handle)),
            max_outbox_mb,
            report_sink,
            first_read_wait: Mutex::new(FIRST_READ_WAIT),
        })
    }

    /// Returns at once unless a rule in `appended` has a secret that was never read. Why: #4022.
    fn wait_for_first_read(&self, appended: &[&Arc<RuleRuntime>]) {
        let unread: Vec<_> = appended.iter().filter(|rt| rt.known_secrets().unread()).collect();
        if unread.is_empty() {
            return;
        }
        let mut left = self.first_read_wait.lock().unwrap_or_else(|e| e.into_inner());
        if left.is_zero() {
            return;
        }
        let until = Instant::now() + *left;
        while unread.iter().any(|rt| rt.first_send_runs()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        *left = until.saturating_duration_since(Instant::now());
        unread.iter().for_each(|rt| rt.say_unanswered());
    }

    pub fn outbox_dir(&self) -> &Path {
        &self.outbox_dir
    }

    /// In-process only; another process reads the per-rule heartbeat: #2093.
    pub fn drainer_alive(&self) -> bool {
        match self.drainer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(handle) => !handle.is_finished(),
            None => false,
        }
    }
}

impl FlowSink for HookSink {
    fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
        if is_hook_own_action(&record.action) {
            return Ok(());
        }
        let line = serde_json::to_string(record).context("serializing record for hook outbox")?;
        let mut appended = Vec::new();
        for rt in &self.rules {
            if hook_match(&rt.rule.match_, record) {
                // Checked before appending, against the current size: #2093.
                let cursor = read_cursor(&rt.rule.cursor_path);
                if rule_over_cap(&rt.rule.outbox_path, cursor, self.max_outbox_mb) {
                    // The atomic is set to the cross-process total: #2093.
                    let dropped = increment_dropped_appends(&rt.rule.outbox_path, &rt.rule.dropped_appends_path);
                    rt.dropped_appends.store(dropped, Ordering::Relaxed);
                    maybe_warn_dropped(rt, self.report_sink.as_ref(), self.max_outbox_mb, dropped);
                    continue;
                }
                if let Err(e) = append_outbox_line(&rt.rule.outbox_path, &line) {
                    let dropped = increment_dropped_appends(&rt.rule.outbox_path, &rt.rule.dropped_appends_path);
                    rt.dropped_appends.store(dropped, Ordering::Relaxed);
                    eprintln!(
                        "flow::HookSink: rule #{} outbox append failed: {e:#} (this write is lost \
                         for that rule; other rules + other sinks are unaffected; {dropped} dropped so far)",
                        rt.rule.index
                    );
                } else {
                    appended.push(rt);
                }
            }
        }
        if !appended.is_empty() {
            let (lock, cvar) = &*self.nudge;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
            self.wait_for_first_read(&appended);
        }
        Ok(())
    }

    fn info(&self) -> SinkInfo {
        let mut config = BTreeMap::new();
        config.insert("outbox_dir".to_string(), self.outbox_dir.display().to_string());
        config.insert("rules".to_string(), self.rules.len().to_string());
        for rt in &self.rules {
            let idx = rt.rule.index;
            config.insert(format!("rule{idx}_url"), redact_url(&rt.rule.url));
            let cursor = read_cursor(&rt.rule.cursor_path);
            let undelivered = undelivered_line_count(&rt.rule.outbox_path, cursor);
            config.insert(format!("rule{idx}_undelivered"), undelivered.to_string());
            config.insert(format!("rule{idx}_dropped_appends"), rt.dropped_appends.load(Ordering::Relaxed).to_string());
            config.insert(
                format!("rule{idx}_cursor_write_failures"),
                rt.cursor_write_failures.load(Ordering::Relaxed).to_string(),
            );
            config.insert(format!("rule{idx}_stalled"), rt.stall().is_some().to_string());
            config.insert(
                format!("rule{idx}_non_record_lines"),
                rt.non_record_lines.load(Ordering::Relaxed).to_string(),
            );
        }
        config.insert("drainer_alive".to_string(), self.drainer_alive().to_string());
        SinkInfo { kind: "Hooks".to_string(), config, children: vec![], raw_url: None }
    }
}

impl Drop for HookSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.nudge;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
        let Some(handle) = self.drainer.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        // Bounded join: a drainer mid-POST can take `POST_TIMEOUT` to see `stop`.
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("hook-drainer-joiner".to_string())
            .spawn(move || {
                let _ = tx.send(handle.join());
            });
        if spawned.is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

// Test-only loopback HTTP receiver, behind `test-support` so downstream tests can reuse it.
#[cfg(any(test, feature = "test-support"))]
pub mod test_receiver {
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    pub struct HookReceiver {
        pub addr: SocketAddr,
        received: Arc<Mutex<Vec<String>>>,
        received_headers: Arc<Mutex<Vec<std::collections::HashMap<String, String>>>>,
        statuses: Arc<Mutex<VecDeque<u16>>>,
        redirect_location: Arc<Mutex<Option<String>>>,
        response_body: Arc<Mutex<Option<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl HookReceiver {
        pub fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
            Self::from_listener(listener)
        }

        /// Retries briefly: the OS may not free a just-closed port at once.
        pub fn start_on(addr: SocketAddr) -> Self {
            let mut last_err = None;
            for _ in 0..100 {
                match TcpListener::bind(addr) {
                    Ok(listener) => return Self::from_listener(listener),
                    Err(e) => {
                        last_err = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            }
            panic!("could not rebind {addr}: {last_err:?}");
        }

        fn from_listener(listener: TcpListener) -> Self {
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let received = Arc::new(Mutex::new(Vec::new()));
            let received_headers = Arc::new(Mutex::new(Vec::new()));
            let statuses = Arc::new(Mutex::new(VecDeque::new()));
            let redirect_location = Arc::new(Mutex::new(None));
            let stop = Arc::new(AtomicBool::new(false));

            let thread_received = received.clone();
            let thread_received_headers = received_headers.clone();
            let thread_statuses = statuses.clone();
            let thread_redirect_location = redirect_location.clone();
            let response_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let thread_response_body = response_body.clone();
            let thread_stop = stop.clone();
            let handle = std::thread::spawn(move || {
                loop {
                    if thread_stop.load(Ordering::Acquire) {
                        return;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = handle_one(
                                stream,
                                &thread_received,
                                &thread_received_headers,
                                &thread_statuses,
                                &thread_redirect_location,
                                &thread_response_body,
                            );
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                }
            });

            Self { addr, received, received_headers, statuses, redirect_location, response_body, stop, handle: Some(handle) }
        }

        pub fn with_status_sequence(self, statuses: impl IntoIterator<Item = u16>) -> Self {
            *self.statuses.lock().unwrap() = statuses.into_iter().collect();
            self
        }

        /// Answer every 2xx with this body.
        pub fn with_response_body(self, body: &str) -> Self {
            *self.response_body.lock().unwrap() = Some(body.to_string());
            self
        }

        /// One receiver can reject first and accept after, the sequence a last-value field erases: #2538.
        pub fn set_response_body(&self, body: Option<&str>) {
            *self.response_body.lock().unwrap() = body.map(str::to_string);
        }

        pub fn with_redirect_location(self, location: &str) -> Self {
            *self.redirect_location.lock().unwrap() = Some(location.to_string());
            self
        }

        pub fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        pub fn bodies(&self) -> Vec<String> {
            self.received.lock().unwrap().clone()
        }

        pub fn request_count(&self) -> usize {
            self.received.lock().unwrap().len()
        }

        pub fn headers(&self) -> Vec<std::collections::HashMap<String, String>> {
            self.received_headers.lock().unwrap().clone()
        }
    }

    impl Drop for HookReceiver {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn handle_one(
        mut stream: TcpStream,
        received: &Arc<Mutex<Vec<String>>>,
        received_headers: &Arc<Mutex<Vec<std::collections::HashMap<String, String>>>>,
        statuses: &Arc<Mutex<VecDeque<u16>>>,
        redirect_location: &Arc<Mutex<Option<String>>>,
        response_body: &Arc<Mutex<Option<String>>>,
    ) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        if request_line.is_empty() {
            return Ok(());
        }
        let mut content_length: usize = 0;
        let mut headers = std::collections::HashMap::new();
        loop {
            let mut header_line = String::new();
            reader.read_line(&mut header_line)?;
            if header_line == "\r\n" || header_line.is_empty() {
                break;
            }
            if let Some(v) = header_line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = v.trim().parse().unwrap_or(0);
            }
            if let Some((name, value)) = header_line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }
        received.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
        received_headers.lock().unwrap().push(headers);

        let status = {
            let mut q = statuses.lock().unwrap();
            if q.len() > 1 {
                q.pop_front().unwrap_or(200)
            } else {
                q.front().copied().unwrap_or(200)
            }
        };
        let reason = match status {
            200 => "OK",
            302 => "Found",
            307 => "Temporary Redirect",
            400 => "Bad Request",
            404 => "Not Found",
            408 => "Request Timeout",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let location_header = if (300..400).contains(&status) {
            redirect_location.lock().unwrap().as_ref().map(|loc| format!("Location: {loc}\r\n")).unwrap_or_default()
        } else {
            String::new()
        };
        let body_out = if (200..300).contains(&status) { response_body.lock().unwrap().clone().unwrap_or_default() } else { String::new() };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\n{location_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_out}",
            body_out.len()
        );
        stream.write_all(resp.as_bytes())?;
        stream.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FlowSinkWrite;
    use darkmux_types::config::HookMatch;
    use test_receiver::HookReceiver;

    /// Not a `LocalFileSink`: its shared test dir would leak records into other tests: #811.
    struct NullSink;
    impl FlowSink for NullSink {
        fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
            Ok(())
        }
        fn info(&self) -> SinkInfo {
            SinkInfo { kind: "Null".into(), config: Default::default(), children: vec![], raw_url: None }
        }
    }

    /// Discards every write; not a `LocalFileSink`, as for `NullSink`.
    struct NoopSink;
    impl FlowSink for NoopSink {
        fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
            Ok(())
        }
        fn info(&self) -> SinkInfo {
            SinkInfo { kind: "Noop".into(), config: Default::default(), children: vec![], raw_url: None }
        }
    }

    fn record(action: crate::FlowAction) -> FlowRecord {
        let execution_id = (action.grain() == Some(crate::Grain::Execution)).then(darkmux_types::execution_id::ExecutionId::mint);
        FlowRecord {
            ts: schema::ts_utc_now(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Darkmux,
            stage: Stage::Dispatch,
            action,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
            execution_id,
            source: None,
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: None,
            machine_uid: None,
            prev_hash: None,
            hash: None,
            payload: None,
        }
    }

    fn rule_with_action(action: &str) -> HookRule {
        HookRule {
            r#match: Some(HookMatch { action: Some(action.to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/events".to_string()),
            ..Default::default()
        }
    }


    #[test]
    fn a_retired_or_mistyped_pattern_is_unmatchable_and_the_sink_still_loads() {
        // flow-action-guard:allow-start — retired spellings are this test's input
        let rules: Vec<HookRule> =
            ["dispatch.tool", "step.*", "*", "dispatchh.*", "dispatch complete", "sprint *"].map(rule_with_action).into();
        let bad: Vec<(usize, &str)> = unmatchable_rule_patterns(&rules);
        assert_eq!(bad, vec![(3, "dispatchh.*"), (4, "dispatch complete"), (5, "sprint *")]);
        // flow-action-guard:allow-end
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(HookSink::new(&rules, tmp.path().to_path_buf(), Arc::new(NullSink)).is_ok());
    }

    #[test]
    fn a_loaded_rule_keeps_its_configured_match_and_outbox_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = rule_with_action("dispatch.complete");
        let resolved = resolve_one_rule(0, &rule, tmp.path()).unwrap();
        assert_eq!(resolved.match_.action.as_deref(), Some("dispatch.complete"));
        let key = rule_key(rule.r#match.as_ref().unwrap(), "http://127.0.0.1:8790/events");
        assert_eq!(resolved.outbox_path, outbox_paths(tmp.path(), &key).0);
    }


    fn marked(marker: &str) -> FlowRecord {
        let mut r = record(crate::FlowAction::OperatorNote);
        r.handle = marker.to_string();
        r
    }


    #[test]
    fn action_glob_trailing_wildcard() {
        assert!(action_glob_matches("hook.*", "hook.fired"));
        assert!(!action_glob_matches("hook.*", "hooker"), "hooker must NOT match hook.*");
        assert!(!action_glob_matches("hook.*", "hook"), "no further segment to match the wildcard");
    }

    #[test]
    fn action_glob_bare_star_matches_everything_non_hook() {
        assert!(action_glob_matches("*", "hook.fired"));
        assert!(action_glob_matches("*", "dispatch.error"));
    }

    #[test]
    fn action_glob_exact_match_no_wildcard() {
        assert!(action_glob_matches("dispatch.error", "dispatch.error"));
        assert!(!action_glob_matches("dispatch.error", "dispatch.start"));
    }

    /// Once a minute for each command that runs: only a rule that names it wants it. Why: #3762.
    #[test]
    fn a_step_heartbeat_reaches_only_a_rule_that_names_it() {
        let beat = record(crate::FlowAction::StepHeartbeat);
        let rule = |action: &str| HookMatch { action: Some(action.to_string()), ..Default::default() };
        for pattern in ["*", "step.*", "step.heart*"] {
            assert!(!hook_match(&rule(pattern), &beat), "{pattern}");
        }
        assert!(hook_match(&rule("step.heartbeat"), &beat));
        assert!(!hook_match(&HookMatch { category: Some("work".to_string()), ..Default::default() }, &beat));
        assert!(hook_match(&rule("step.*"), &record(crate::FlowAction::StepStart)));
    }

    #[test]
    fn hook_match_exact_fields() {
        let mut r = record(crate::FlowAction::MissionGrow);
        r.session_id = Some("s1".to_string());
        r.mission_id = Some("m1".to_string());
        r.machine_id = Some("studio".to_string());

        let m = HookMatch { session_id: Some("s1".to_string()), ..Default::default() };
        assert!(hook_match(&m, &r));

        let m = HookMatch { session_id: Some("other".to_string()), ..Default::default() };
        assert!(!hook_match(&m, &r));

        let m = HookMatch { mission_id: Some("m1".to_string()), machine_id: Some("studio".to_string()), ..Default::default() };
        assert!(hook_match(&m, &r));
    }

    #[test]
    fn hook_match_category_and_level() {
        let mut r = record(crate::FlowAction::TelemetryTokens);
        r.category = Category::Telemetry;
        r.level = Level::Warn;
        assert!(hook_match(&HookMatch { category: Some("telemetry".to_string()), ..Default::default() }, &r));
        assert!(hook_match(&HookMatch { level: Some("warn".to_string()), ..Default::default() }, &r));
        assert!(!hook_match(&HookMatch { category: Some("work".to_string()), ..Default::default() }, &r));
    }


    fn payload_match(pairs: &[(&str, serde_json::Value)]) -> HookMatch {
        let mut extras = serde_json::Map::new();
        for (k, v) in pairs {
            extras.insert(format!("payload.{k}"), v.clone());
        }
        HookMatch { extras, ..Default::default() }
    }

    #[test]
    fn payload_predicate_matches_on_tool_name() {
        let mut r = record(crate::FlowAction::DispatchTool);
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "create_finding", "ok": true})));
        let m = payload_match(&[("tool_name", serde_json::json!("create_finding"))]);
        assert!(hook_match(&m, &r));

        let m = payload_match(&[("tool_name", serde_json::json!("bash"))]);
        assert!(!hook_match(&m, &r));
    }

    #[test]
    fn payload_predicate_distinguishes_ok_true_from_ok_false() {
        let mut r = record(crate::FlowAction::DispatchTool);
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "create_finding", "ok": true})));
        assert!(hook_match(&payload_match(&[("ok", serde_json::json!(true))]), &r));
        assert!(!hook_match(&payload_match(&[("ok", serde_json::json!(false))]), &r));

        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "create_finding", "ok": false})));
        assert!(hook_match(&payload_match(&[("ok", serde_json::json!(false))]), &r));
        assert!(!hook_match(&payload_match(&[("ok", serde_json::json!(true))]), &r));
    }

    #[test]
    fn a_null_predicate_matches_a_null_value_and_an_absent_key_alike() {
        let mut r = record(crate::FlowAction::DispatchTool);
        let m = payload_match(&[("failure_reason", serde_json::Value::Null)]);
        // An archived record wrote the key as `null`; a current one omits it.
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "bash", "failure_reason": null})));
        assert!(hook_match(&m, &r), "a null value");
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "bash"})));
        assert!(hook_match(&m, &r), "an absent key");
        // A key that holds a value is not null, and a record with no payload has no key to be null.
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "bash", "failure_reason": "boom"})));
        assert!(!hook_match(&m, &r), "a present value");
        r.payload = None;
        assert!(!hook_match(&m, &r), "no payload at all");
    }

    #[test]
    fn payload_predicate_on_a_missing_key_never_matches() {
        let mut r = record(crate::FlowAction::DispatchTool);
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "create_finding"})));
        assert!(!hook_match(&payload_match(&[("outcome", serde_json::json!("ok"))]), &r));

        r.payload = None;
        assert!(!hook_match(&payload_match(&[("tool_name", serde_json::json!("create_finding"))]), &r));
    }

    #[test]
    fn payload_predicate_resolves_a_nested_dotted_path() {
        let mut r = record(crate::FlowAction::DispatchTool);
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "read", "detections": {"count": 3}})));
        assert!(hook_match(&payload_match(&[("detections.count", serde_json::json!(3))]), &r));
        assert!(!hook_match(&payload_match(&[("detections.count", serde_json::json!(4))]), &r));
        assert!(!hook_match(&payload_match(&[("tool_name.nested", serde_json::json!("x"))]), &r));
    }

    #[test]
    fn describe_match_renders_payload_predicates_sorted() {
        let m = HookMatch {
            action: Some("dispatch.tool".to_string()),
            extras: {
                let mut e = serde_json::Map::new();
                e.insert("payload.tool_name".to_string(), serde_json::json!("create_finding"));
                e.insert("payload.ok".to_string(), serde_json::json!(true));
                e
            },
            ..Default::default()
        };
        let desc = describe_match(&m);
        assert!(desc.contains("action=dispatch.tool"), "{desc}");
        assert!(desc.contains("payload.ok=true"), "{desc}");
        assert!(desc.contains("payload.tool_name=\"create_finding\""), "{desc}");
        assert!(desc.find("payload.ok").unwrap() < desc.find("payload.tool_name").unwrap(), "{desc}");
    }

    #[test]
    fn payload_predicate_combines_with_action_and_every_other_field_anded() {
        let mut r = record(crate::FlowAction::DispatchTool);
        r.payload = Some(crate::Payload::settle(&r.action, serde_json::json!({"tool_name": "create_finding", "ok": true})));
        let m = HookMatch {
            action: Some("dispatch.tool".to_string()),
            extras: {
                let mut e = serde_json::Map::new();
                e.insert("payload.tool_name".to_string(), serde_json::json!("create_finding"));
                e.insert("payload.ok".to_string(), serde_json::json!(true));
                e
            },
            ..Default::default()
        };
        assert!(hook_match(&m, &r));

        // The action alone changes: the payload still matches, the AND must fail.
        let mut m2 = m.clone();
        m2.action = Some("dispatch.turn".to_string());
        assert!(!hook_match(&m2, &r));
    }

    #[test]
    fn empty_match_matches_nothing() {
        let r = record(crate::FlowAction::MissionGrow);
        assert!(!hook_match(&HookMatch::default(), &r));
    }

    #[test]
    fn hook_actions_never_match_any_rule() {
        let r = record(crate::FlowAction::HookFired);
        assert!(!hook_match(&HookMatch { action: Some("*".to_string()), ..Default::default() }, &r));
        let r = record(crate::FlowAction::HookFailed);
        assert!(!hook_match(&HookMatch { action: Some("*".to_string()), ..Default::default() }, &r));
    }

    /// Unknown spellings only arrive read from a record: #2093.
    #[test]
    fn hook_scope_and_unknown_actions_never_match() {
        let unknown = ["HOOK.FIRED", "Hook.Failed", "hook", "hooks.status", "future.thing"]
            .map(crate::FlowAction::from_wire);
        let own = [crate::FlowAction::HookFired, crate::FlowAction::HookFailed, crate::FlowAction::HookDryRun];
        for action in unknown.into_iter().chain(own) {
            let label = action.to_string();
            let r = record(action);
            assert!(
                !hook_match(&HookMatch { action: Some("*".to_string()), ..Default::default() }, &r),
                "must be excluded by the loop guard: {label}"
            );
        }
    }

    #[test]
    fn a_known_non_hook_action_passes_the_loop_guard() {
        let r = record(crate::FlowAction::DispatchTool);
        assert!(hook_match(&HookMatch { action: Some("*".to_string()), ..Default::default() }, &r));
    }


    #[test]
    fn loopback_urls_accepted() {
        assert!(validate_loopback_http_url("http://127.0.0.1:8790/events").is_ok());
        assert!(validate_loopback_http_url("http://localhost:9000/x").is_ok());
        assert!(validate_loopback_http_url("http://[::1]:8790/x").is_ok());
    }

    #[test]
    fn non_loopback_urls_refused() {
        assert!(validate_loopback_http_url("http://10.0.0.5:8790/x").is_err());
        assert!(validate_loopback_http_url("http://example.com/x").is_err());
        assert!(validate_loopback_http_url("https://127.0.0.1/x").is_err(), "https refused for loopback too — http only");
    }

    #[test]
    fn validate_loopback_http_url_refuses_every_reviewer_bypass_vector() {
        let refused = [
            "http://[::1]@192.168.1.5:18901/x",
            "http://[::1]@evil.com/x",
            "http://[::1]:80@evil.com/x",
            "http://127.0.0.1:80@evil.com/x",
            "http://127.0.0.1:8790@evil.com/x",
            "http://localhost:80@evil.com/x",
            "http://127.0.0.1:1@169.254.169.254/latest/meta-data",
            "http://localhost.evil.com/",
            "http://127.0.0.1.evil.com/",
            "http://0.0.0.0/",
            "http://127.1/",
            "http://localhost@evil.com/",
            "http://evil.com#127.0.0.1",
            "http://user:pass@127.0.0.1/",
            "https://127.0.0.1/",
            "HTTP://127.0.0.1/",
            " http://127.0.0.1/",
            "http://[::ffff:127.0.0.1]/",
        ];
        for raw in refused {
            assert!(validate_loopback_http_url(raw).is_err(), "must be REFUSED: {raw}");
        }
    }

    #[test]
    fn validate_loopback_http_url_accepts_the_reviewer_allowlist() {
        let accepted = ["http://127.0.0.1:8790/events", "http://localhost:8790/x", "http://[::1]:8790/x"];
        for raw in accepted {
            assert!(validate_loopback_http_url(raw).is_ok(), "must be ACCEPTED: {raw}");
        }
    }


    #[test]
    fn validate_hook_target_url_accepts_loopback() {
        for raw in ["http://127.0.0.1:8790/events", "http://localhost:8790/x", "http://[::1]:8790/x"] {
            assert_eq!(validate_hook_target_url(raw).unwrap(), HookTargetKind::Loopback, "{raw}");
        }
    }

    #[test]
    fn validate_hook_target_url_accepts_tailnet_ipv4_and_ts_net_hostname() {
        for raw in [
            "http://100.64.1.2:8790/events",
            "http://100.64.0.0:8790/x",
            // the /10 upper edge, built from octets so no real-looking address literal
            // sits in the source (the public-repo sentinel guard scans for them).
            &format!("http://{}:8790/x", std::net::Ipv4Addr::new(100, 127, 255, 255)),
            "http://host-0a1b2c3d.tailnet-0123456789.ts.net:8790/x",
            "http://HOST-0A1B2C3D.TAILNET-0123456789.TS.NET:8790/x",
        ] {
            assert_eq!(validate_hook_target_url(raw).unwrap(), HookTargetKind::Tailnet, "{raw}");
        }
    }

    #[test]
    fn validate_hook_target_url_refuses_outside_the_tailnet_cgnat_range() {
        for raw in ["http://100.63.255.255:8790/x", "http://100.128.0.0:8790/x", "http://10.0.0.5:8790/x", "http://example.com/x"] {
            assert!(validate_hook_target_url(raw).is_err(), "must be REFUSED: {raw}");
        }
    }

    #[test]
    fn validate_hook_target_url_refuses_https_for_a_tailnet_target() {
        let err = validate_hook_target_url("https://100.64.1.2:8790/x").unwrap_err();
        assert!(format!("{err:#}").to_lowercase().contains("http"), "{err:#}");
    }

    /// Why: #3726.
    #[test]
    fn a_refused_url_and_a_rejecting_receiver_are_named_without_their_credentials() {
        for raw in ["http://kain:s3cret@127.0.0.1:1/x", "https://127.0.0.1/x?token=s3cret", "http://example.com/x?key=s3cret", "http://[::1/x?sig=s3cret"] {
            for err in [
                validate_loopback_http_url(raw).unwrap_err(),
                validate_tailnet_http_url(raw).unwrap_err(),
                validate_hook_target_url(raw).unwrap_err(),
            ] {
                let err = format!("{err:#}");
                assert!(!err.contains("s3cret") && err.contains("redacted-by-darkmux"), "{err}");
            }
        }
        let lines = receiver_rejection_stderr_lines("http://127.0.0.1:1/x?token=s3cret", 1, 1, &[]).join("\n");
        assert!(lines.contains("http://127.0.0.1:1/x?token=redacted-by-darkmux") && !lines.contains("s3cret"), "{lines}");
    }

    /// An argument reaches `security` byte for byte at any length; its prompt cuts a long value, and `security -i`
    /// drops a backslash, stops at a double quote and splits a long line.
    #[test]
    fn a_header_no_request_can_carry_names_a_command_that_stores_any_value() {
        let says = StallReason::HeaderInvalid.describe(0, 0);
        assert!(says.contains(r#"`security add-generic-password -U -a "$USER" -s <item> -w "$(pbpaste)"`"#), "{says}");
        assert!(!says.contains("security -i") && !says.contains("-w`"), "{says}");
        assert!(says.contains("list of running programs"), "its one cost is said: {says}");
    }

    /// Why: #3726.
    #[test]
    fn a_dropped_write_and_a_transform_backlog_name_the_receivers_host_alone() {
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
                self.0.lock().unwrap().push(record.get().clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.grow".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/e?token=s3cret".to_string()),
            ..Default::default()
        }];
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), Arc::new(NullSink)).unwrap();
        let said = CapturingSink::default();
        maybe_warn_dropped(&sink.rules[0], &said, 1, 3);
        maybe_warn_busy(&sink.rules[0], &said, 2);
        let records = said.0.lock().unwrap();
        assert_eq!(records.len(), 2);
        for r in records.iter() {
            assert_eq!((r.handle.as_str(), r.payload_json()["target_host"].as_str()), ("127.0.0.1:1", Some("127.0.0.1:1")));
        }
    }

    /// Why: #3726.
    #[test]
    fn a_record_names_the_receivers_host_alone() {
        assert_eq!(target_host("http://127.0.0.1:8790/e?token=s3cret"), "127.0.0.1:8790");
        assert_eq!(target_host("http://127.0.0.1:8790?token=s3cret"), "127.0.0.1:8790");
        assert_eq!(target_host("http://kain:s3cret@[::1]:8790/e"), "[::1]:8790");
        assert_eq!(target_host("file://out/dir"), "", "a file rule has no receiver");
    }

    #[test]
    fn the_sink_info_names_a_rules_url_without_its_credentials() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = HookRule {
            r#match: Some(HookMatch { action: Some("run.*".into()), ..Default::default() }),
            http: Some("http://127.0.0.1:9/e?token=s3cret".into()),
            ..Default::default()
        };
        let sink = HookSink::new(&[rule], tmp.path().to_path_buf(), Arc::new(NoopSink)).unwrap();
        assert_eq!(sink.info().config["rule0_url"], "http://127.0.0.1:9/e?token=redacted-by-darkmux");
    }

    #[test]
    fn validate_hook_target_url_refuses_userinfo_on_a_tailnet_host() {
        assert!(validate_hook_target_url("http://user:pass@100.64.1.2/x").is_err());
    }

    #[test]
    fn validate_hook_target_url_refuses_alternate_ipv4_notation_for_a_tailnet_address() {
        // Alternate notations that resolve onto a tailnet address are refused, as for loopback.
        assert!(validate_hook_target_url("http://0144.0100.0.1/x").is_err(), "octal notation must be refused");
    }

    #[test]
    fn last_status_summary_reflects_delivery_outcome() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];

        let summaries = summarize_configured_rules(&rules, tmp.path());
        assert_eq!(summaries[0].last_delivery_ts, None);
        assert_eq!(summaries[0].last_error, None);

        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();
        assert!(wait_until(|| receiver.request_count() == 1, Duration::from_secs(3)));

        let ok = wait_until(
            || summarize_configured_rules(&rules, tmp.path())[0].last_delivery_ts.is_some(),
            Duration::from_secs(2),
        );
        assert!(ok, "last_delivery_ts populated after a successful delivery");
        let summaries = summarize_configured_rules(&rules, tmp.path());
        assert!(summaries[0].last_error.is_none(), "a successful delivery clears/omits last_error");
    }

    #[test]
    fn a_bad_match_level_or_category_refuses_the_sink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = |level: Option<&str>, category: Option<&str>| HookRule {
            r#match: Some(HookMatch {
                level: level.map(str::to_string),
                category: category.map(str::to_string),
                ..Default::default()
            }),
            http: Some("http://127.0.0.1:9/x".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        };
        for (level, category, path) in [
            (Some("warning"), None, "hooks.rules[0].match.level"),
            (None, Some("audits"), "hooks.rules[0].match.category"),
        ] {
            let report: Arc<dyn FlowSink> = Arc::new(NullSink);
            let err = match HookSink::new(&[rule(level, category)], tmp.path().to_path_buf(), report) {
                Ok(_) => panic!("{path}: a bad value built the sink"),
                Err(e) => format!("{e:#}"),
            };
            assert!(err.contains(path) && err.contains("refused"), "{err}");
        }
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        assert!(HookSink::new(&[rule(Some("WARN"), Some("Audit"))], tmp.path().to_path_buf(), report).is_ok());
    }

    #[test]
    fn a_padded_level_or_category_validates_and_matches() {
        let m = HookMatch { level: Some(" Info ".into()), category: Some(" work ".into()), ..Default::default() };
        let rule = HookRule { r#match: Some(m.clone()), ..Default::default() };
        assert!(darkmux_types::config_enum::bad_hook_rule_values(&[rule]).is_empty(), "padded is valid");
        assert!(hook_match(&m, &record(crate::FlowAction::DispatchStart)), "and a valid value must match");
        let other = HookMatch { level: Some(" warn ".into()), ..Default::default() };
        assert!(!hook_match(&other, &record(crate::FlowAction::DispatchStart)), "a different level still does not");
    }

    /// A level or category added to the schema without the config enum fails here: #2947.
    #[test]
    fn hook_match_vocabulary_matches_the_flow_schema() {
        use clap::ValueEnum;
        use darkmux_types::config_enum::ConfigEnum;
        let spell = |v: serde_json::Value| v.as_str().unwrap().to_string();
        let levels: Vec<String> =
            crate::Level::value_variants().iter().map(|l| spell(serde_json::to_value(l).unwrap())).collect();
        let cats: Vec<String> =
            crate::Category::value_variants().iter().map(|c| spell(serde_json::to_value(c).unwrap())).collect();
        assert_eq!(levels, darkmux_types::config::HookLevel::TOKENS);
        assert_eq!(cats, darkmux_types::config::HookCategory::TOKENS);
    }

    #[test]
    fn resolve_rules_refuses_on_first_non_loopback() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://10.0.0.5:8790/x".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        assert!(resolve_rules(&rules, tmp.path()).is_err());
    }


    #[test]
    fn write_appends_one_line_per_matching_rule() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap(); // non-matching — appends nothing

        let outbox = &sink.rules[0].rule.outbox_path;
        let content = std::fs::read_to_string(outbox).unwrap_or_default();
        assert_eq!(content.lines().count(), 1, "only the matching record was appended: {content}");
    }

    #[test]
    fn concurrent_writes_produce_intact_lines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = Arc::new(HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap());

        let mut handles = Vec::new();
        for i in 0..8 {
            let sink = sink.clone();
            handles.push(std::thread::spawn(move || {
                for j in 0..10 {
                    sink.write(&marked(&format!("item.{i}.{j}"))).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let outbox = &sink.rules[0].rule.outbox_path;
        let content = std::fs::read_to_string(outbox).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 80, "no lost or torn lines under concurrent writers");
        for l in &lines {
            assert!(serde_json::from_str::<serde_json::Value>(l).is_ok(), "intact JSON line: {l}");
        }
    }


    fn wait_until<F: Fn() -> bool>(cond: F, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        cond()
    }

    #[test]
    fn delivers_matching_record_and_emits_hook_fired() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];

        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();

        assert!(wait_until(|| receiver.request_count() == 1, Duration::from_secs(3)));
        let bodies = receiver.bodies();
        let delivered: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(delivered["action"], "mission.grow");

        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(3)));
        {
            let guard = capture.0.lock().unwrap();
            let fired = guard.iter().find(|r| r.action == crate::FlowAction::HookFired).unwrap();
            assert_eq!(fired.payload_json()["delivered_action"], "mission.grow");
        }

        // Several poll cycles with no second request is what proves the cursor advanced.
        std::thread::sleep(POLL_INTERVAL * 10);
        assert_eq!(receiver.request_count(), 1, "cursor must advance so the delivered line is never resent");
        assert_eq!(read_cursor(&sink.rules[0].rule.cursor_path), std::fs::read_to_string(&sink.rules[0].rule.outbox_path).unwrap().len() as u64);
    }

    #[test]
    fn a_lab_runs_records_never_reach_a_hook() {
        use darkmux_types::session_id::{RunId, SessionId};
        let lab = SessionId::adhoc(RunId::lab("l-hook").unwrap(), "coder", "n").wire();
        assert!(crate::is_lab_session(Some(&lab)), "the fixture is a lab session");
        let exact = HookMatch { session_id: Some(lab.clone()), ..Default::default() };
        let mut lab_record = record(crate::FlowAction::DispatchStart);
        lab_record.session_id = Some(lab.clone());
        assert!(!hook_match(&exact, &lab_record), "a rule naming the lab session matches nothing");

        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            ..Default::default()
        }];
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), Arc::new(NullSink)).unwrap();

        sink.write(&lab_record).unwrap();
        let mut lab_note = marked("lab-note");
        lab_note.session_id = Some(lab);
        sink.write(&lab_note).unwrap();
        sink.write(&marked("engagement")).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)), "the engagement record is delivered");
        std::thread::sleep(POLL_INTERVAL * 5);
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 1, "only the engagement record left the machine: {bodies:?}");
        assert!(bodies[0].contains("\"engagement\""), "{bodies:?}");
        let outbox = std::fs::read_to_string(&sink.rules[0].rule.outbox_path).unwrap();
        assert_eq!(outbox.lines().count(), 1, "no lab record was queued: {outbox}");
    }


    /// Clears an operator's ambient `DARKMUX_HOOK_SECRET_0`, restored on drop: #2643.
    struct ClearHookSecret0Guard {
        prev: Option<String>,
    }

    impl ClearHookSecret0Guard {
        fn new() -> Self {
            let prev = std::env::var("DARKMUX_HOOK_SECRET_0").ok();
            unsafe {
                std::env::remove_var("DARKMUX_HOOK_SECRET_0");
            }
            Self { prev }
        }
    }

    impl Drop for ClearHookSecret0Guard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOOK_SECRET_0", v),
                    None => std::env::remove_var("DARKMUX_HOOK_SECRET_0"),
                }
            }
        }
    }

    #[test]
    // No `#[serial]`: the signing test uses index 2. The guard covers an ambient secret: #2643.
    fn delivery_carries_the_contract_headers_and_no_signature_when_unsigned() {
        let _clear_secret = ClearHookSecret0Guard::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        let mut r = record(crate::FlowAction::MissionGrow);
        r.machine_id = Some("studio".to_string());
        r.machine_uid = Some("uid-123".to_string());
        sink.write(&r).unwrap();

        assert!(wait_until(|| receiver.request_count() == 1, Duration::from_secs(3)));
        let headers = receiver.headers();
        let h = &headers[0];
        assert!(h.contains_key("x-darkmux-delivery"), "{h:?}");
        assert_eq!(h.get("x-darkmux-event").map(String::as_str), Some("mission.grow"), "{h:?}");
        assert_eq!(h.get("x-darkmux-machine-id").map(String::as_str), Some("studio"), "{h:?}");
        assert_eq!(h.get("x-darkmux-machine-uid").map(String::as_str), Some("uid-123"), "{h:?}");
        assert!(h.contains_key("x-darkmux-sender"), "{h:?}");
        assert!(h.contains_key("x-darkmux-timestamp"), "{h:?}");
        assert!(!h.contains_key("x-darkmux-signature"), "unsigned rule must not carry a signature: {h:?}");
    }

    #[test]
    // Why the signed rule sits at index 2 (no other test reads that env key): #2643.
    fn delivery_carries_a_signature_the_receiver_can_recompute_when_signed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let decoy = |path: &str| HookRule {
            r#match: Some(HookMatch {
                action: Some("darkmux-2643-decoy-never-matches".to_string()),
                ..Default::default()
            }),
            http: Some(receiver.url(path)),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        };
        let rules = vec![
            // Decoys that never match, pushing the signed rule to index 2: #2643.
            decoy("/decoy-never-fires-0"),
            decoy("/decoy-never-fires-1"),
            HookRule {
                r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
                http: Some(receiver.url("/events")),
                signing_secret_keychain_item: Some("darkmux-hook-test-2".to_string()),
                file: None,
                transform: None,
                headers: None,
                attribution_headers: None,
                extras: Default::default(),
            },
        ];
        let prev = std::env::var("DARKMUX_HOOK_SECRET_2").ok();
        // The env override wins over the Keychain, the path a sandboxed test can use.
        unsafe {
            std::env::set_var("DARKMUX_HOOK_SECRET_2", "top-secret-key");
        }
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(wait_until(|| receiver.request_count() == 1, Duration::from_secs(3)));

        let headers = receiver.headers();
        let h = &headers[0];
        let sig = h.get("x-darkmux-signature").expect("signed rule must carry X-Darkmux-Signature");
        let ts = h.get("x-darkmux-timestamp").unwrap();
        let body = &receiver.bodies()[0];
        let expected = format!(
            "sha256={}",
            crate::hmac_sha256::hmac_sha256_hex(b"top-secret-key", format!("{ts}.{body}").as_bytes())
        );
        assert_eq!(sig, &expected, "receiver must be able to recompute the exact signature from timestamp + raw body");

        drop(sink);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOK_SECRET_2", v),
                None => std::env::remove_var("DARKMUX_HOOK_SECRET_2"),
            }
        }
    }


    #[test]
    fn sanitize_header_value_strips_non_ascii_and_control_bytes_keeps_the_rest() {
        assert_eq!(sanitize_header_value("caf\u{e9}"), "caf_");
        assert_eq!(sanitize_header_value("line1\r\nX-Injected: pwned"), "line1__X-Injected: pwned");
        assert_eq!(sanitize_header_value("mission.grow"), "mission.grow");
        assert_eq!(sanitize_header_value("with a tab\there"), "with a tab\there");
        assert_eq!(sanitize_header_value("an en\u{2013}dash"), "an en_dash");
    }

    #[test]
    fn sanitize_header_value_truncates_a_pathologically_long_value() {
        let huge = "a".repeat(10_000);
        let sanitized = sanitize_header_value(&huge);
        assert_eq!(sanitized.len(), 256, "must cap at MAX_HEADER_VALUE_LEN, not grow the request unboundedly");
    }

    /// A non-ASCII header value is sanitized, not refused: a `BadHeader` would retry the line forever: #2135.
    #[test]
    fn delivery_with_non_ascii_machine_id_sanitizes_the_header_and_still_delivers() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        let mut r = record(crate::FlowAction::MissionGrow);
        r.machine_id = Some("caf\u{e9}\u{2013}peer".to_string());
        sink.write(&r).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)), "must deliver, not hang forever");
        std::thread::sleep(POLL_INTERVAL * 5);
        assert_eq!(receiver.request_count(), 1, "one clean delivery, never a redelivery storm");

        let headers = receiver.headers();
        let got = headers[0].get("x-darkmux-machine-id").expect("header must still be present, sanitized not dropped");
        assert!(got.is_ascii(), "sanitized value must be pure ASCII: {got:?}");
        assert!(!got.contains('\u{e9}') && !got.contains('\u{2013}'), "non-ASCII bytes must be replaced, not passed through: {got:?}");
    }

    #[test]
    fn crlf_in_a_record_field_never_reaches_the_wire_as_an_injected_header() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        let mut r = record(crate::FlowAction::MissionGrow);
        r.machine_id = Some("line1\r\nX-Injected: pwned".to_string());
        sink.write(&r).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)));
        let headers = receiver.headers();
        assert!(!headers[0].contains_key("x-injected"), "CRLF must never split into a second header line: {:?}", headers[0]);
        let got = headers[0].get("x-darkmux-machine-id").unwrap();
        assert_eq!(got, "line1__X-Injected: pwned", "CR/LF replaced with `_`, everything else preserved as ONE value");
    }

    /// Even an unsanitized value must classify as `ClientError`, never retry forever: #2135.
    #[test]
    fn try_post_classifies_a_malformed_header_value_as_client_error_not_retryable_forever() {
        let receiver = HookReceiver::start();
        let mut headers = build_delivery_headers("{}", None, &delivery_id_for_line("{}"), &RuleSecrets::none(), true);
        headers.machine_id = Some("bad\r\nheader".to_string()); // deliberately bypasses the sanitizer
        let outcome = try_post(&receiver.url("/events"), "{}", &headers);
        assert!(
            matches!(outcome, DeliveryOutcome::ClientError),
            "a BadHeader transport error must be a PERMANENT failure (ClientError), never RetryableFailure — \
             otherwise the give-up threshold (MAX_CLIENT_ERROR_ATTEMPTS, which only counts ClientError) never \
             engages and the line is re-POSTed forever: {outcome:?}"
        );
        assert_eq!(receiver.request_count(), 0, "refused locally before ever reaching the network");
    }

    #[test]
    fn delivery_id_is_stable_across_retries_and_stamped_on_hook_fired() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_status_sequence([500, 200]);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 2, Duration::from_secs(5)), "expected a retry after the 500");
        let headers = receiver.headers();
        let first_id = headers[0].get("x-darkmux-delivery").unwrap().clone();
        let second_id = headers[1].get("x-darkmux-delivery").unwrap().clone();
        assert_eq!(first_id, second_id, "same undelivered line — same delivery id across retries");

        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(3)));
        let guard = capture.0.lock().unwrap();
        let fired = guard.iter().find(|r| r.action == crate::FlowAction::HookFired).unwrap();
        assert_eq!(fired.payload_json()["delivery_id"], serde_json::Value::String(first_id));
    }

    #[test]
    fn down_receiver_does_not_block_write() {
        let tmp = tempfile::TempDir::new().unwrap();
        // A bound but never-accepted listener: a refused port fails fast even for a synchronous POST,
        // so only this proves `write()` does not block on the network.
        let black_hole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = black_hole.local_addr().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(format!("http://{addr}/unreachable")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        let start = Instant::now();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_millis(100), "write() must not block on the network, took {elapsed:?}");

        let outbox = &sink.rules[0].rule.outbox_path;
        assert_eq!(std::fs::read_to_string(outbox).unwrap().lines().count(), 1);
        assert_eq!(read_cursor(&sink.rules[0].rule.cursor_path), 0);
    }

    #[test]
    fn client_error_skipped_after_three_attempts_with_hook_failed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_status_sequence([400, 400, 400]);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];

        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchError)).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 3, Duration::from_secs(5)));
        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), Duration::from_secs(2)),
            "hook.failed emitted after 3 client-error attempts"
        );
        let failed = capture.0.lock().unwrap();
        let failed = failed.iter().find(|r| r.action == crate::FlowAction::HookFailed).unwrap();
        assert_eq!(failed.payload_json()["attempt"], 3);

        assert!(wait_until(
            || undelivered_line_count(&sink.rules[0].rule.outbox_path, read_cursor(&sink.rules[0].rule.cursor_path)) == 0,
            Duration::from_secs(2)
        ));
    }

    #[test]
    fn server_error_retried_then_delivered() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_status_sequence([500, 500, 200]);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];

        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchError)).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 3, Duration::from_secs(8)));
        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(2)),
            "eventually delivered"
        );
        let fired = capture.0.lock().unwrap();
        let fired = fired.iter().find(|r| r.action == crate::FlowAction::HookFired).unwrap();
        assert_eq!(fired.payload_json()["attempt"], 3, "500, 500, 200 = 3 attempts total");
    }


    #[derive(Default)]
    struct CapturingSink(Mutex<Vec<FlowRecord>>);
    impl FlowSink for CapturingSink {
        fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
            self.0.lock().unwrap().push(record.clone());
            Ok(())
        }
        fn info(&self) -> SinkInfo {
            SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
        }
    }

    /// Bound with no accept loop: only that tells "never tried" from "unreachable".
    fn assert_never_contacted(listener: &std::net::TcpListener) {
        listener.set_nonblocking(true).unwrap();
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {} // nothing pending — never contacted
            other => panic!("redirect target was contacted, expected nothing pending: {other:?}"),
        }
    }

    #[test]
    fn redirect_302_refused_as_permanent_failure_never_followed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let attacker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        let receiver = HookReceiver::start()
            .with_status_sequence([302])
            .with_redirect_location(&format!("http://{attacker_addr}/evil"));
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();

        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), Duration::from_secs(3)),
            "a 3xx must be treated as a PERMANENT failure, not retried forever"
        );
        {
            let guard = capture.0.lock().unwrap();
            let failed = guard.iter().find(|r| r.action == crate::FlowAction::HookFailed).unwrap();
            let err = failed.payload_json()["error"].as_str().unwrap_or_default().to_string();
            assert!(err.contains("redirect refused"), "reason should name the redirect refusal: {err}");
            assert!(err.contains("302"), "reason should name the status: {err}");
        }
        assert!(wait_until(
            || undelivered_line_count(&sink.rules[0].rule.outbox_path, read_cursor(&sink.rules[0].rule.cursor_path)) == 0,
            Duration::from_secs(2)
        ));
        assert_never_contacted(&attacker);
    }

    /// A non-URL `Location` is remote-chosen raw text; asserted on the sidecar, end to end: #2694.
    #[test]
    fn redirect_refusal_reason_attributes_and_bounds_a_hostile_location() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Not a URL (no scheme), so `try_post` takes the raw-header fallback.
        let forged_row = "      cursor-write failures: 0";
        let hostile = format!("{}{forged_row}", "z".repeat(400));
        assert!(url::Url::parse(&hostile).is_err(), "the fixture must take the unparseable-Location fallback");
        let receiver = HookReceiver::start().with_status_sequence([302]).with_redirect_location(&hostile);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();

        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), Duration::from_secs(3)),
            "a 3xx must be treated as a PERMANENT failure"
        );
        assert!(wait_until(
            || read_last_status(&sink.rules[0].rule.last_status_path).and_then(|s| s.error).is_some(),
            Duration::from_secs(3)
        ));
        let err = read_last_status(&sink.rules[0].rule.last_status_path).unwrap().error.unwrap();

        // Precondition: the unsanitized composition carries the forged row, so the checks are not vacuous.
        let unsanitized = format!("redirect refused: 302 to {hostile}");
        assert!(unsanitized.contains(forged_row), "the fixture must forge a darkmux row before the fix");
        assert!(
            display_columns(&unsanitized) > MAX_REJECTION_REASON_DISPLAY_WIDTH,
            "the fixture must exceed the display bound before the fix"
        );

        assert!(err.starts_with("redirect refused: 302 to \""), "reason must attribute the target: {err}");
        assert!(err.ends_with('"'), "reason must close the attribution quote: {err}");
        assert!(!err.contains("  "), "no run of spaces may survive sanitization: {err}");
        assert!(!err.contains(forged_row), "the forged row must not survive: {err}");
        let quoted = err.strip_prefix("redirect refused: 302 to ").unwrap();
        assert!(
            display_columns(quoted) <= MAX_REJECTION_REASON_DISPLAY_WIDTH,
            "target must be bounded to {MAX_REJECTION_REASON_DISPLAY_WIDTH} columns, got {}: {err}",
            display_columns(quoted)
        );
        let guard = capture.0.lock().unwrap();
        let failed = guard.iter().find(|r| r.action == crate::FlowAction::HookFailed).unwrap();
        assert_eq!(failed.payload_json()["error"].as_str().unwrap_or_default(), err);
    }

    #[test]
    fn redirect_307_refused_as_permanent_failure_never_followed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let attacker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        let receiver = HookReceiver::start()
            .with_status_sequence([307])
            .with_redirect_location(&format!("http://{attacker_addr}/evil"));
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();

        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), Duration::from_secs(3)),
            "307 must also be refused as a permanent failure"
        );
        assert_never_contacted(&attacker);
    }


    #[test]
    fn nudge_mutex_recovers_from_poison_instead_of_panicking() {
        // Tests the recovery pattern on a `nudge`-shaped pair: the drainer has no panic hook.
        let nudge: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));
        let poison_nudge = nudge.clone();
        let joined = std::thread::spawn(move || {
            let (lock, _cvar) = &*poison_nudge;
            let _guard = lock.lock().unwrap();
            panic!("simulated drainer panic while holding the nudge lock");
        })
        .join();
        assert!(joined.is_err(), "the thread must have actually panicked, poisoning the mutex");

        let (lock, _cvar) = &*nudge;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!*guard, "recovered the last-written value instead of panicking on poison");
    }

    #[test]
    fn drainer_alive_reports_running_then_false_after_stop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        assert!(sink.drainer_alive(), "the drainer thread must be running right after construction");

        let info = sink.info();
        assert_eq!(info.config.get("drainer_alive").map(String::as_str), Some("true"));

        // Stop and join directly, as `Drop` does, so `drainer_alive()` can be observed.
        sink.stop.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*sink.nudge;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
        let handle = sink.drainer.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap();
        handle.join().unwrap();
        assert!(!sink.drainer_alive(), "drainer_alive must report false once the thread has actually stopped");
    }


    /// Isolates `advance_cursor`'s backoff: the integration test below stays green without it (stall probe).
    #[test]
    fn advance_cursor_backs_off_never_resets_on_write_failure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/unused".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let rule = resolve_rules(&rules, tmp.path()).unwrap().into_iter().next().unwrap();
        let rt = RuleRuntime::new(rule);
        set_force_cursor_write_failure(&rt.rule.cursor_path, true);

        let advanced = advance_cursor(&rt, 0);

        assert!(!advanced, "the forced cursor write must have failed");
        assert_eq!(rt.cursor_write_failures.load(Ordering::Relaxed), 1);
        assert!(
            *rt.next_attempt.lock().unwrap() > Instant::now(),
            "a failed cursor write must push next_attempt into the FUTURE — `reset_backoff` would leave it at \
             effectively now, which is the redelivery-storm bug"
        );
        assert!(
            *rt.backoff.lock().unwrap() > INITIAL_BACKOFF,
            "a failed cursor write must DOUBLE the backoff (apply_backoff) — reset_backoff would leave it at \
             INITIAL_BACKOFF"
        );

        set_force_cursor_write_failure(&rt.rule.cursor_path, false);
    }


    /// The read side: an unlocked reader at the truncate reads an empty file. Same seam: #2453.
    #[test]
    fn a_reader_never_observes_the_sidecar_mid_rewrite() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/unused".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let rule = resolve_rules(&rules, tmp.path()).unwrap().into_iter().next().unwrap();
        let last_status_path = rule.last_status_path.clone();
        let rt = RuleRuntime::new(rule);

        write_last_status(&rt, true, None);
        assert!(read_last_status(&last_status_path).is_some(), "seed write must have landed");

        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(0);
        set_last_status_truncate_hook(&last_status_path, tx);

        let path_for_reader = last_status_path.clone();
        let reader = std::thread::spawn(move || {
            rx.recv().expect("the writer must fire the seam mid-rewrite");
            read_last_status(&path_for_reader)
        });

        write_last_status(&rt, false, Some("boom"));
        let observed = reader.join().unwrap();
        clear_last_status_truncate_hook(&last_status_path);

        let observed = observed.expect(
            "a reader that lands inside the writer's truncate-to-write window must never see a torn \
             sidecar — `None` here is what `doctor` renders as `stalled: false` / no last error, i.e. \
             a failing rule reported as healthy",
        );
        assert_eq!(
            observed.error.as_deref(),
            Some("boom"),
            "having waited out the writer, the reader must see the COMPLETE new document — got {observed:?}"
        );
    }

    /// An unparseable sidecar must still self-heal (a torn write can leave invalid UTF-8): #2453.
    #[test]
    fn an_unparseable_sidecar_still_self_heals() {
        let tmp = tempfile::TempDir::new().unwrap();

        let truncated_json = tmp.path().join("truncated.last");
        std::fs::write(&truncated_json, br#"{"ts":"2020-01-01T00:00:00Z","ok":tr"#).unwrap();
        write_cursor_write_status(&truncated_json, 3, Some(StallReason::CursorWrite));
        let healed = read_last_status(&truncated_json).expect("invalid JSON must heal into a fresh document");
        assert_eq!(healed.cursor_write_failures, 3);
        assert!(healed.stalled);

        let torn_utf8 = tmp.path().join("torn.last");
        std::fs::write(&torn_utf8, b"{\"ts\":\"2020-01-01T00:00:00Z\",\"ok\":false,\"error\":\"caf\xc3").unwrap();
        assert!(std::fs::read_to_string(&torn_utf8).is_err(), "precondition: those bytes are not valid UTF-8");
        write_cursor_write_status(&torn_utf8, 9, Some(StallReason::CursorWrite));
        let healed = read_last_status(&torn_utf8)
            .expect("a non-UTF-8 sidecar must heal too — otherwise this rule's status is wedged forever");
        assert_eq!(healed.cursor_write_failures, 9);
        assert!(healed.stalled);
    }

    /// Threads contend on `flock` as processes do; the unlocked bug yields a state neither order can: #2453.
    #[test]
    fn concurrent_writers_do_not_lose_last_status_update() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/unused".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let rule_a = resolve_rules(&rules, tmp.path()).unwrap().into_iter().next().unwrap();
        let rule_b = resolve_rules(&rules, tmp.path()).unwrap().into_iter().next().unwrap();
        let last_status_path = rule_a.last_status_path.clone();
        assert_eq!(
            last_status_path, rule_b.last_status_path,
            "both runtimes must resolve to the SAME sidecar file for this to model two processes sharing it"
        );

        let rt_a = RuleRuntime::new(rule_a);
        let rt_b = RuleRuntime::new(rule_b);

        write_last_status(&rt_a, true, None);
        assert_eq!(read_last_status(&last_status_path).map(|s| s.ok), Some(true), "seed write must have landed");

        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(0);
        set_last_status_race_hook(&last_status_path, tx);

        let path_for_b = last_status_path.clone();
        let b = std::thread::spawn(move || {
            write_cursor_write_status(&path_for_b, 42, Some(StallReason::CursorWrite));
        });

        // Waits on B's read firing the hook, no sleep guessing.
        rx.recv().expect("B's read must fire the race hook before A writes");
        write_last_status(&rt_a, false, Some("boom"));

        b.join().unwrap();
        clear_last_status_race_hook(&last_status_path);

        let rt_b_unused = &rt_b; // keep B's runtime alive through the join for clarity; never touched otherwise
        let _ = rt_b_unused;

        let final_status = read_last_status(&last_status_path)
            .expect("sidecar must contain valid, parseable JSON after the race — a torn write is also a bug this test catches");

        assert_eq!(
            final_status.error.as_deref(),
            Some("boom"),
            "A's delivery-failure outcome must survive B's concurrent cursor-write-status update — got {final_status:?}, \
             which means B's stale read clobbered A's already-completed write (the lost-update race #2453 describes)"
        );
        assert!(
            !final_status.ok,
            "the surviving status must reflect A's terminal outcome (ok: false), not the stale pre-A seed — got {final_status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_last_status_creates_a_fresh_sidecar_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/unused".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let rule = resolve_rules(&rules, tmp.path()).unwrap().into_iter().next().unwrap();
        let last_status_path = rule.last_status_path.clone();
        assert!(!last_status_path.exists(), "precondition: no sidecar yet");
        let rt = RuleRuntime::new(rule);

        write_last_status(&rt, true, None);

        let mode = std::fs::metadata(&last_status_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a freshly created `.last` sidecar must land owner-only; got {mode:o}");
    }

    /// An existing world-readable sidecar keeps working and keeps its mode: #2453.
    #[cfg(unix)]
    #[test]
    fn preexisting_world_readable_sidecar_keeps_its_mode_and_keeps_working() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/unused".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let rule = resolve_rules(&rules, tmp.path()).unwrap().into_iter().next().unwrap();
        let last_status_path = rule.last_status_path.clone();

        std::fs::write(&last_status_path, br#"{"ts":"2020-01-01T00:00:00Z","ok":true}"#).unwrap();
        std::fs::set_permissions(&last_status_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let rt = RuleRuntime::new(rule);

        write_last_status(&rt, false, Some("boom"));
        assert_eq!(read_last_status(&last_status_path).and_then(|s| s.error), Some("boom".to_string()));
        let mode_after_write_last_status = std::fs::metadata(&last_status_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after_write_last_status, 0o644, "write_last_status must not tighten a pre-existing sidecar's mode");

        write_cursor_write_status(&last_status_path, 7, Some(StallReason::CursorWrite));
        let status = read_last_status(&last_status_path).expect("cursor-write-status write must have produced valid JSON");
        assert_eq!(status.cursor_write_failures, 7);
        assert!(status.stalled);
        assert_eq!(status.error.as_deref(), Some("boom"), "cursor-write-status must have preserved the prior delivery outcome");
        let mode_after_cursor_status = std::fs::metadata(&last_status_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after_cursor_status, 0o644, "write_cursor_write_status must not tighten a pre-existing sidecar's mode either");
    }

    /// End to end; stays green under either backoff path, so it alone cannot isolate `advance_cursor`.
    #[test]
    fn cursor_write_failure_backs_off_and_stalls_instead_of_storming() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start(); // default: 200 OK to every POST
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();

        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        let cursor_path = sink.rules[0].rule.cursor_path.clone();
        set_force_cursor_write_failure(&cursor_path, true);
        sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();

        // The cursor can never be persisted, so every POST is a redelivery; 5s proves the backoff bounds it.
        std::thread::sleep(Duration::from_secs(5));

        let request_count = receiver.request_count();
        assert!(request_count <= 3, "cursor-write failures must back off, not storm the receiver — saw {request_count} requests");

        let fired_count = capture.0.lock().unwrap().iter().filter(|r| r.action == crate::FlowAction::HookFired).count();
        assert!(fired_count <= 3, "hook.fired must not fire once per redelivery-storm attempt — saw {fired_count}");

        let summaries = summarize_configured_rules(&rules, tmp.path());
        assert_eq!(summaries[0].stall, Some(StallReason::CursorWrite), "3 consecutive cursor-write failures must mark the rule stalled");
        assert!(
            summaries[0].cursor_write_failures >= CURSOR_WRITE_STALL_THRESHOLD,
            "cursor_write_failures must be persisted and visible cross-process: {}",
            summaries[0].cursor_write_failures
        );

        set_force_cursor_write_failure(&cursor_path, false);
        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(3)),
            "once the cursor is writable again the pending record must actually deliver"
        );
        assert!(
            wait_until(|| summarize_configured_rules(&rules, tmp.path())[0].stall.is_none(), Duration::from_secs(3)),
            "the stall must clear once a cursor write succeeds"
        );

        drop(sink);
    }


    /// Proves the default cap is read from config. 999,999 MiB is above the 256 default, so a racing
    /// reader sees a cap it stays under by construction: #2643.
    #[test]
    #[serial_test::serial]
    fn default_outbox_cap_reaches_the_sink_from_config_access() {
        let prev = std::env::var("DARKMUX_HOOKS_MAX_OUTBOX_MB").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOOKS_MAX_OUTBOX_MB", "999999");
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&[], tmp.path().to_path_buf(), report).unwrap();
        let got = sink.max_outbox_mb;
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_MAX_OUTBOX_MB", v),
                None => std::env::remove_var("DARKMUX_HOOKS_MAX_OUTBOX_MB"),
            }
        }
        drop(sink);
        assert_eq!(
            got, 999999,
            "HookSink::new's default path must still reach config_access::hooks_max_outbox_mb(), not a hardcoded fallback"
        );
    }


    /// Separate `HookSink`s stand in for separate processes sharing one outbox.
    #[test]
    fn dropped_appends_counter_accumulates_across_separate_hook_sink_instances() {
        let tmp = tempfile::TempDir::new().unwrap();
        let black_hole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = black_hole.local_addr().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(format!("http://{addr}/unreachable")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];

        {
            let report: Arc<dyn FlowSink> = Arc::new(NullSink);
            let sink = HookSink::new_for_test_with_max_outbox_mb(&rules, tmp.path().to_path_buf(), report, 1).unwrap();
            let mut big = record(crate::FlowAction::OperatorNote);
            big.reasoning = Some("x".repeat(2 * 1024 * 1024));
            sink.write(&big).unwrap();
            sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();
        }
        let after_1 = summarize_configured_rules(&rules, tmp.path())[0].dropped_appends;

        {
            let report: Arc<dyn FlowSink> = Arc::new(NullSink);
            let sink = HookSink::new_for_test_with_max_outbox_mb(&rules, tmp.path().to_path_buf(), report, 1).unwrap();
            sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();
        }
        let after_2 = summarize_configured_rules(&rules, tmp.path())[0].dropped_appends;

        {
            let report: Arc<dyn FlowSink> = Arc::new(NullSink);
            let sink = HookSink::new_for_test_with_max_outbox_mb(&rules, tmp.path().to_path_buf(), report, 1).unwrap();
            sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();
        }
        let after_3 = summarize_configured_rules(&rules, tmp.path())[0].dropped_appends;

        assert_eq!(after_1, 1, "process 1's own drop");
        assert_eq!(after_2, 2, "process 2 must ADD to process 1's count, not clobber it back to 1");
        assert_eq!(after_3, 3, "process 3 must ADD to process 2's count, not clobber it back to 1");
        assert!(after_2 >= after_1 && after_3 >= after_2, "the persisted count must never decrease");
    }


    #[test]
    fn emitted_hook_records_carry_machine_id_and_uid_like_every_other_producer() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();

        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(3)));
        let guard = capture.0.lock().unwrap();
        let fired = guard.iter().find(|r| r.action == crate::FlowAction::HookFired).unwrap();
        assert!(
            fired.machine_id.is_some(),
            "hook.fired must go through the same stamping path every other producer uses (machine_id present)"
        );
    }


    #[test]
    fn maybe_compact_outbox_rewrites_undelivered_tail_and_resets_cursor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");

        let delivered = "{\"n\":0}\n{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}\n";
        let undelivered = "{\"n\":5}\n{\"n\":6}\n{\"n\":7}\n";
        std::fs::write(&outbox_path, format!("{delivered}{undelivered}")).unwrap();
        write_cursor(&cursor_path, delivered.len() as u64).unwrap();

        maybe_compact_outbox(&outbox_path, &cursor_path, 10); // threshold: 10 bytes

        assert_eq!(read_cursor(&cursor_path), 0, "cursor resets to 0 — the compacted file starts fresh");
        let content = std::fs::read_to_string(&outbox_path).unwrap();
        assert_eq!(content, undelivered, "only the undelivered tail survives compaction");
        assert_eq!(undelivered_line_count(&outbox_path, 0), 3, "same 3 pending lines, just repacked into a smaller file");
    }

    #[test]
    fn maybe_compact_outbox_is_a_noop_below_threshold() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        std::fs::write(&outbox_path, "{\"n\":0}\n{\"n\":1}\n").unwrap();
        write_cursor(&cursor_path, 8).unwrap();

        maybe_compact_outbox(&outbox_path, &cursor_path, 10_000_000); // way above cursor

        assert_eq!(read_cursor(&cursor_path), 8, "cursor untouched below threshold");
        assert_eq!(std::fs::read_to_string(&outbox_path).unwrap(), "{\"n\":0}\n{\"n\":1}\n", "file untouched below threshold");
    }


    fn ids_in(bytes: &[u8]) -> Vec<usize> {
        bytes
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice::<serde_json::Value>(l).unwrap()["i"].as_u64().unwrap() as usize)
            .collect()
    }

    /// Compaction threshold 1 byte, so every pass that delivered anything repacks.
    fn deliver_all_and_compact(outbox: &Path, cursor_path: &Path, delivered: &mut Vec<usize>) {
        let bytes = std::fs::read(outbox).unwrap_or_default();
        let cursor = read_cursor(cursor_path) as usize;
        let end = bytes.iter().rposition(|b| *b == b'\n').map_or(cursor, |p| p + 1).max(cursor);
        delivered.extend(ids_in(&bytes[cursor..end]));
        write_cursor(cursor_path, end as u64).unwrap();
        compact_outbox(outbox, cursor_path, 1).unwrap();
    }

    #[test]
    fn an_append_racing_compaction_is_never_lost_or_duplicated() {
        const WRITERS: usize = 4;
        const PER_WRITER: usize = 1_500;
        let total = WRITERS * PER_WRITER;
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writers: Vec<_> = (0..WRITERS)
            .map(|w| {
                let (outbox, finished) = (outbox.clone(), finished.clone());
                std::thread::spawn(move || {
                    for n in 0..PER_WRITER {
                        append_outbox_line(&outbox, &format!("{{\"i\":{}}}", w * PER_WRITER + n)).unwrap();
                    }
                    finished.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                })
            })
            .collect();
        let mut delivered = Vec::new();
        let mut passes = 0;
        while finished.load(std::sync::atomic::Ordering::Acquire) < WRITERS {
            deliver_all_and_compact(&outbox, &cursor_path, &mut delivered);
            passes += 1;
        }
        writers.into_iter().for_each(|h| h.join().unwrap());
        deliver_all_and_compact(&outbox, &cursor_path, &mut delivered);

        let mut seen = vec![0u32; total];
        delivered.iter().for_each(|&i| seen[i] += 1);
        let lost = seen.iter().filter(|&&c| c == 0).count();
        let duplicated = seen.iter().filter(|&&c| c > 1).count();
        assert_eq!(
            (lost, duplicated),
            (0, 0),
            "{lost} of {total} appended records lost and {duplicated} duplicated across {passes} compaction passes"
        );
    }

    fn append_deliver_and_compact(outbox: &Path, cursor_path: &Path) {
        append_outbox_line(outbox, "{}").unwrap();
        write_cursor(cursor_path, std::fs::metadata(outbox).unwrap().len()).unwrap();
        compact_outbox(outbox, cursor_path, 1).unwrap();
    }

    #[test]
    fn counter_updates_racing_compaction_lose_no_increment() {
        const UPDATERS: u64 = 4;
        const PER_UPDATER: u64 = 150;
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        let counter = tmp.path().join("0-x.dropped");
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let updaters: Vec<_> = (0..UPDATERS)
            .map(|_| {
                let (outbox, counter, finished) = (outbox.clone(), counter.clone(), finished.clone());
                std::thread::spawn(move || {
                    (0..PER_UPDATER).for_each(|_| {
                        add_counter_sidecar(&outbox, &counter, 1, "test");
                    });
                    finished.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                })
            })
            .collect();
        let mut passes = 0;
        while finished.load(std::sync::atomic::Ordering::Acquire) < UPDATERS {
            append_deliver_and_compact(&outbox, &cursor_path);
            passes += 1;
        }
        updaters.into_iter().for_each(|h| h.join().unwrap());
        let expected = UPDATERS * PER_UPDATER;
        let got = read_counter_sidecar(&counter);
        assert_eq!(got, expected, "{} of {expected} increments lost across {passes} compaction passes", expected - got);
    }

    #[test]
    fn the_trailing_newline_fixup_racing_compaction_lands_in_the_live_outbox() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        for round in 0..200 {
            std::fs::write(&outbox, b"{\"n\":0}\n{\"torn\"").unwrap();
            write_cursor(&cursor_path, 8).unwrap();
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let fixer = {
                let (outbox, start) = (outbox.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    ensure_trailing_newline(&outbox).unwrap();
                })
            };
            start.wait();
            compact_outbox(&outbox, &cursor_path, 1).unwrap();
            fixer.join().unwrap();
            let content = std::fs::read(&outbox).unwrap();
            assert_eq!(content.last(), Some(&b'\n'), "round {round}: the live outbox kept its torn tail: {content:?}");
        }
    }

    #[test]
    fn compaction_never_deletes_undelivered_lines_when_the_cursor_reset_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        let delivered = "{\"n\":0}\n{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}\n";
        let undelivered = "{\"n\":5}\n{\"n\":6}\n{\"n\":7}\n";
        std::fs::write(&outbox_path, format!("{delivered}{undelivered}")).unwrap();
        write_cursor(&cursor_path, delivered.len() as u64).unwrap();

        set_force_cursor_write_failure(&cursor_path, true);
        assert!(!maybe_compact_outbox(&outbox_path, &cursor_path, 10), "a failed cursor reset must stop the drain cycle");
        append_outbox_line(&outbox_path, "{\"n\":8}").unwrap();
        assert!(!maybe_compact_outbox(&outbox_path, &cursor_path, 10), "still unable to reset: still stopped");
        assert_eq!(
            std::fs::read_to_string(&outbox_path).unwrap(),
            format!("{undelivered}{{\"n\":8}}\n"),
            "no undelivered line is deleted while the reset is pending"
        );

        set_force_cursor_write_failure(&cursor_path, false);
        assert!(maybe_compact_outbox(&outbox_path, &cursor_path, 10));
        assert_eq!(read_cursor(&cursor_path), 0, "the pending reset is applied once the cursor is writable");
        assert_eq!(undelivered_line_count(&outbox_path, 0), 4);
    }

    #[test]
    fn compaction_recovers_from_a_crash_between_the_rename_and_the_cursor_reset() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        let repacked = "{\"n\":5}\n{\"n\":6}\n{\"n\":7}\n{\"n\":8}\n";
        std::fs::write(&outbox_path, repacked).unwrap();
        write_cursor(&cursor_path, 40).unwrap();
        std::fs::write(compaction_marker_path(&outbox_path), b"").unwrap();

        assert!(maybe_compact_outbox(&outbox_path, &cursor_path, 10));
        assert_eq!(std::fs::read_to_string(&outbox_path).unwrap(), repacked, "nothing deleted");
        assert_eq!(read_cursor(&cursor_path), 0);
        assert!(!compaction_marker_path(&outbox_path).exists());
    }

    #[test]
    fn compaction_marker_before_the_rename_is_discarded_without_touching_the_cursor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        let content = "{\"n\":0}\n{\"n\":1}\n{\"n\":2}\n";
        std::fs::write(&outbox_path, content).unwrap();
        write_cursor(&cursor_path, 8).unwrap();
        std::fs::write(compaction_marker_path(&outbox_path), b"").unwrap();
        std::fs::write(compaction_tmp_path(&outbox_path), b"{\"n\":1}\n").unwrap();

        assert!(maybe_compact_outbox(&outbox_path, &cursor_path, 10_000_000));
        assert_eq!(read_cursor(&cursor_path), 8);
        assert_eq!(std::fs::read_to_string(&outbox_path).unwrap(), content);
        assert!(!compaction_marker_path(&outbox_path).exists());
    }

    #[test]
    fn invalid_utf8_outbox_line_is_quarantined_with_hook_failed_and_does_not_wedge() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = rule_key(&rules[0].r#match.clone().unwrap_or_default(), &rules[0].http.clone().unwrap());
        let (outbox_path, _cursor_path) = outbox_paths(tmp.path(), &key);
        std::fs::create_dir_all(tmp.path()).unwrap();
        std::fs::write(&outbox_path, b"{\"a\":\"\xe2\x82").unwrap();

        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(5)));
        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), Duration::from_secs(3)));
        let guard = capture.0.lock().unwrap();
        let failed: Vec<_> = guard.iter().filter(|r| r.action == crate::FlowAction::HookFailed).collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].payload_json()["error"], "invalid outbox line");
        drop(guard);
        let quarantined = std::fs::read(PathBuf::from(format!("{}.quarantine", outbox_path.display()))).unwrap();
        assert!(quarantined.starts_with(b"{\"a\":\"\xe2\x82"), "the raw bytes are preserved, not lossily rewritten");
    }

    /// Compaction renames a temp file over the outbox, so the temp's mode survives: #2259.
    #[cfg(unix)]
    #[test]
    fn maybe_compact_outbox_preserves_owner_only_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");

        {
            let _guard = darkmux_types::flock::lock_exclusive(&outbox_path).unwrap();
        }
        assert_eq!(
            std::fs::metadata(&outbox_path).unwrap().permissions().mode() & 0o777,
            0o600,
            "precondition: the creator lands the outbox at 0o600"
        );
        // `fs::write` onto the existing file keeps its 0o600 mode.
        let delivered = "{\"n\":0}\n{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}\n";
        let undelivered = "{\"n\":5}\n{\"n\":6}\n{\"n\":7}\n";
        std::fs::write(&outbox_path, format!("{delivered}{undelivered}")).unwrap();
        write_cursor(&cursor_path, delivered.len() as u64).unwrap();

        maybe_compact_outbox(&outbox_path, &cursor_path, 10); // threshold: 10 bytes

        assert_eq!(
            std::fs::read_to_string(&outbox_path).unwrap(),
            undelivered,
            "setup guard: compaction must actually have run"
        );
        let mode = std::fs::metadata(&outbox_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o600,
            "compaction must not widen the outbox's mode — undelivered records survive the rewrite; got {mode:o}"
        );
        let tmp_path = std::path::PathBuf::from(format!("{}.compact.tmp", outbox_path.display()));
        assert!(!tmp_path.exists(), "the compaction temp file must not survive the rename");
    }

    #[cfg(unix)]
    #[test]
    fn maybe_compact_outbox_owner_only_even_over_a_stale_world_readable_temp() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let cursor_path = tmp.path().join("0-x.cursor");
        {
            let _guard = darkmux_types::flock::lock_exclusive(&outbox_path).unwrap();
        }
        let delivered = "{\"n\":0}\n{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}\n";
        let undelivered = "{\"n\":5}\n{\"n\":6}\n{\"n\":7}\n";
        std::fs::write(&outbox_path, format!("{delivered}{undelivered}")).unwrap();
        write_cursor(&cursor_path, delivered.len() as u64).unwrap();

        let stale_tmp = std::path::PathBuf::from(format!("{}.compact.tmp", outbox_path.display()));
        std::fs::write(&stale_tmp, b"stale").unwrap();
        std::fs::set_permissions(&stale_tmp, std::fs::Permissions::from_mode(0o644)).unwrap();

        maybe_compact_outbox(&outbox_path, &cursor_path, 10);

        assert_eq!(
            std::fs::read_to_string(&outbox_path).unwrap(),
            undelivered,
            "setup guard: compaction must actually have run over the stale temp"
        );
        let mode = std::fs::metadata(&outbox_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a stale world-readable temp must not become a world-readable outbox; got {mode:o}");
    }

    #[test]
    fn rule_over_cap_compares_undelivered_bytes_against_the_mib_cap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("0-x.outbox.jsonl");
        let over_cap_body = "x".repeat(2 * 1024 * 1024); // 2 MiB of undelivered bytes
        std::fs::write(&outbox_path, format!("{{\"a\":\"{over_cap_body}\"}}\n")).unwrap();
        assert!(rule_over_cap(&outbox_path, 0, 1), "2 MiB of undelivered bytes must be over a 1 MiB cap");
        assert!(!rule_over_cap(&outbox_path, 0, 100), "must NOT be over a 100 MiB cap");
    }

    #[test]
    fn hook_write_drops_appends_past_the_cap_and_counts_them() {
        let tmp = tempfile::TempDir::new().unwrap();
        let black_hole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = black_hole.local_addr().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(format!("http://{addr}/unreachable")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];

        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new_for_test_with_max_outbox_mb(&rules, tmp.path().to_path_buf(), report, 1).unwrap();

        // The cap is checked before a write: the 2 MiB record lands, the small one after it is dropped.
        let big_reasoning = "x".repeat(2 * 1024 * 1024);
        let mut big = record(crate::FlowAction::OperatorNote);
        big.reasoning = Some(big_reasoning);
        sink.write(&big).unwrap();
        assert_eq!(
            undelivered_line_count(&sink.rules[0].rule.outbox_path, 0),
            1,
            "the first (over-cap-pushing) write lands — the check is against bytes BEFORE this write"
        );

        sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();
        assert_eq!(
            undelivered_line_count(&sink.rules[0].rule.outbox_path, 0),
            1,
            "the second write must be DROPPED — undelivered bytes are already over the 1 MiB cap"
        );
        assert_eq!(sink.rules[0].dropped_appends.load(Ordering::Relaxed), 1, "the drop must be counted");

        let summaries = summarize_configured_rules(&rules, tmp.path());
        assert_eq!(summaries[0].dropped_appends, 1, "cross-process visible via the persisted counter");
    }


    #[test]
    fn torn_line_at_construction_is_quarantined_not_glued_or_delivered() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = rule_key(&rules[0].r#match.clone().unwrap_or_default(), &rules[0].http.clone().unwrap());
        let (outbox_path, _cursor_path) = outbox_paths(tmp.path(), &key);

        std::fs::create_dir_all(tmp.path()).unwrap();
        std::fs::write(&outbox_path, br#"{"action":"work.torn","unterminat"#).unwrap();

        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(5)));
        std::thread::sleep(POLL_INTERVAL * 5);
        assert_eq!(receiver.request_count(), 1, "only the valid line was ever POSTed — the torn line must never reach the network");
        let delivered: serde_json::Value = serde_json::from_str(&receiver.bodies()[0]).unwrap();
        assert_eq!(delivered["action"], "operator.note");

        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), Duration::from_secs(3)));
        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(3)));
        let guard = capture.0.lock().unwrap();
        let fired: Vec<_> = guard.iter().filter(|r| r.action == crate::FlowAction::HookFired).collect();
        assert_eq!(fired.len(), 1, "exactly one hook.fired — never for the torn line");
        assert_eq!(fired[0].payload_json()["delivered_action"], "operator.note");
        let failed: Vec<_> = guard.iter().filter(|r| r.action == crate::FlowAction::HookFailed).collect();
        assert_eq!(failed.len(), 1, "exactly one hook.failed — the quarantined torn line");
        let reason = failed[0].payload_json()["error"].as_str().unwrap_or_default().to_string();
        assert_eq!(reason, "invalid outbox line");
        drop(guard);

        let quarantine_path = PathBuf::from(format!("{}.quarantine", outbox_path.display()));
        assert!(quarantine_path.exists(), "the torn line must be preserved in a quarantine file, not silently dropped");
        let quarantined = std::fs::read_to_string(&quarantine_path).unwrap();
        assert!(quarantined.contains("work.torn"), "quarantine file should contain the torn fragment: {quarantined}");
    }


    #[test]
    fn valid_json_with_no_action_field_delivers_with_null_action_and_is_never_quarantined() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = rule_key(&rules[0].r#match.clone().unwrap_or_default(), &rules[0].http.clone().unwrap());
        let (outbox_path, _cursor_path) = outbox_paths(tmp.path(), &key);

        // Seeded directly: `HookSink::write` always writes a record with an `action`.
        std::fs::create_dir_all(tmp.path()).unwrap();
        std::fs::write(&outbox_path, b"{\"not_a_flow_record\":true}\n").unwrap();

        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(5)));
        let quarantine_path = PathBuf::from(format!("{}.quarantine", outbox_path.display()));
        assert!(!quarantine_path.exists(), "a valid-JSON-but-no-action line must NOT be quarantined");

        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(3)));
        let guard = capture.0.lock().unwrap();
        let fired = guard.iter().find(|r| r.action == crate::FlowAction::HookFired).unwrap();
        assert_eq!(
            fired.payload_json()["delivered_action"],
            serde_json::Value::Null,
            "delivered_action must be JSON null, not an empty string, when the line has no `action` field"
        );
        drop(guard);

        assert_eq!(
            sink.rules[0].non_record_lines.load(Ordering::Relaxed),
            1,
            "a valid-JSON-no-action line must count toward non_record_lines"
        );
    }


    #[test]
    fn drain_stray_file_delivers_pending_lines_and_advances_its_cursor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let outbox_path = tmp.path().join("127.0.0.1-9999-deadbeefdeadbeef.outbox.jsonl");
        std::fs::write(&outbox_path, "{\"action\":\"work.a\"}\n{\"action\":\"work.b\"}\n").unwrap();

        let result = drain_stray_file(&outbox_path, &receiver.url("/events")).unwrap();
        assert_eq!(result.delivered, 2);
        assert_eq!(result.failed, 0);
        assert_eq!(result.remaining_undelivered, 0);
        assert_eq!(receiver.request_count(), 2);

        let cursor_path = tmp.path().join("127.0.0.1-9999-deadbeefdeadbeef.cursor");
        assert!(cursor_path.exists());
        let result2 = drain_stray_file(&outbox_path, &receiver.url("/events")).unwrap();
        assert_eq!(result2.delivered, 0, "nothing left to redeliver — the cursor already advanced past both lines");
        assert_eq!(receiver.request_count(), 2, "no duplicate POSTs on a repeat call");
    }

    #[test]
    fn drain_stray_file_stops_at_first_failure_without_advancing_past_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let black_hole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = black_hole.local_addr().unwrap();
        let outbox_path = tmp.path().join("127.0.0.1-9999-deadbeefdeadbeef.outbox.jsonl");
        std::fs::write(&outbox_path, "{\"action\":\"work.a\"}\n").unwrap();

        let result = drain_stray_file(&outbox_path, &format!("http://{addr}/unreachable")).unwrap();
        assert_eq!(result.delivered, 0);
        assert_eq!(result.failed, 1);
        assert_eq!(result.remaining_undelivered, 1, "the failed line's cursor position must not advance");
    }

    #[test]
    fn drain_stray_file_refuses_a_non_loopback_url() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outbox_path = tmp.path().join("127.0.0.1-9999-deadbeefdeadbeef.outbox.jsonl");
        std::fs::write(&outbox_path, "{\"action\":\"work.a\"}\n").unwrap();
        let err = drain_stray_file(&outbox_path, "http://example.com/events").unwrap_err();
        assert!(format!("{err:#}").contains("--to"), "the error must be attributed to --to: {err:#}");
    }

    #[test]
    fn append_outbox_line_is_a_single_write_syscall_worth_of_bytes() {
        // Smoke only: it stays green if reverted to two writes. The recovery proof is
        // `torn_line_at_construction_is_quarantined_not_glued_or_delivered`.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("x.outbox.jsonl");
        append_outbox_line(&path, r#"{"a":1}"#).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":1}\n");
    }


    #[test]
    fn client_error_giveup_threshold_counts_only_client_errors_not_mixed_attempts() {
        let tmp = tempfile::TempDir::new().unwrap();
        // The give-up counts client errors, not total attempts.
        let receiver = HookReceiver::start().with_status_sequence([500, 400, 400]);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchError)).unwrap();

        assert!(wait_until(|| receiver.request_count() >= 2, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            undelivered_line_count(&sink.rules[0].rule.outbox_path, read_cursor(&sink.rules[0].rule.cursor_path)),
            1,
            "must NOT give up after just one 4xx mixed in with a retryable failure"
        );
        assert!(
            !capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed),
            "no hook.failed yet — only 1 of 3 required client errors observed (2 total attempts)"
        );

        // Backoff is 1s, 2s, 4s, so the bound is generous.
        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), Duration::from_secs(15)),
            "gives up once 3 client errors (not 3 total attempts) are observed"
        );
    }


    #[test]
    fn status_429_is_retried_not_treated_as_client_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_status_sequence([429, 429, 429, 200]);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();

        assert!(
            wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(8)),
            "429 is retryable — must eventually succeed, never give up as a client error"
        );
        assert!(!capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed), "429 must never produce hook.failed");
    }

    #[test]
    fn status_408_is_retried_not_treated_as_client_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_status_sequence([408, 200]);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();

        assert!(wait_until(|| capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired), Duration::from_secs(5)));
    }

    #[test]
    fn try_post_revalidates_the_url_before_every_send() {
        // No listener behind this URL: a connect attempt would hang, not return promptly.
        let start = Instant::now();
        let headers = build_delivery_headers("{}", None, &delivery_id_for_line("{}"), &RuleSecrets::none(), true);
        let outcome = try_post("http://evil.example.com/x", "{}", &headers);
        assert!(start.elapsed() < Duration::from_millis(500), "must refuse locally, never attempt the network");
        assert!(matches!(outcome, DeliveryOutcome::ClientError), "an invalid URL is a permanent, non-retryable failure");
    }


    #[test]
    fn two_sinks_draining_same_outbox_dont_duplicate_and_cursor_never_regresses() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let key = rule_key(&rules[0].r#match.clone().unwrap_or_default(), &rules[0].http.clone().unwrap());
        let (_outbox_path, cursor_path) = outbox_paths(tmp.path(), &key);

        // Monitored during the run, so a regression shows, not just the final value.
        let observed = Arc::new(Mutex::new(Vec::new()));
        let stop_monitor = Arc::new(AtomicBool::new(false));
        let mon_cursor_path = cursor_path.clone();
        let mon_observed = observed.clone();
        let mon_stop = stop_monitor.clone();
        let monitor = std::thread::spawn(move || {
            while !mon_stop.load(Ordering::Acquire) {
                mon_observed.lock().unwrap().push(read_cursor(&mon_cursor_path));
                std::thread::sleep(Duration::from_millis(3));
            }
        });

        let report1: Arc<dyn FlowSink> = Arc::new(NullSink);
        let report2: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink1 = HookSink::new(&rules, tmp.path().to_path_buf(), report1).unwrap();
        let sink2 = HookSink::new(&rules, tmp.path().to_path_buf(), report2).unwrap();

        let n = 21;
        for i in 0..n {
            sink1.write(&marked(&format!("item.{i}"))).unwrap();
        }

        assert!(wait_until(|| receiver.request_count() >= n, Duration::from_secs(15)));
        std::thread::sleep(POLL_INTERVAL * 10);
        stop_monitor.store(true, Ordering::Release);
        monitor.join().unwrap();
        drop(sink1);
        drop(sink2);

        assert_eq!(receiver.request_count(), n, "no duplicate deliveries from two concurrent drainers on one outbox");
        let bodies = receiver.bodies();
        let actions: std::collections::BTreeSet<String> = bodies
            .iter()
            .map(|b| serde_json::from_str::<serde_json::Value>(b).unwrap()["handle"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(actions.len(), n, "{n} distinct records delivered, none repeated");

        let seq = observed.lock().unwrap();
        for w in seq.windows(2) {
            assert!(w[0] <= w[1], "cursor regressed: {:?} at index {:?}", *seq, seq.iter().position(|x| *x == w[0]));
        }
    }

    #[test]
    fn restart_redelivers_persisted_outbox() {
        let tmp = tempfile::TempDir::new().unwrap();
        let probe = HookReceiver::start();
        let addr = probe.addr;
        drop(probe);

        let url = format!("http://{addr}/events");
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(url),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        {
            let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report.clone()).unwrap();
            sink.write(&record(crate::FlowAction::DispatchStart)).unwrap();
            std::thread::sleep(Duration::from_millis(150)); // let the drainer try + fail at least once
        }

        let key = rule_key(&rules[0].r#match.clone().unwrap_or_default(), &rules[0].http.clone().unwrap());
        let (outbox_path, cursor_path) = outbox_paths(tmp.path(), &key);
        assert_eq!(undelivered_line_count(&outbox_path, read_cursor(&cursor_path)), 1);

        // The same `new()` any process start takes; no restart-specific path.
        let receiver = HookReceiver::start_on(addr);
        let sink2 = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)));
        drop(sink2);
    }


    #[test]
    fn outbox_and_cursor_paths_named_by_content_hash_not_index() {
        let dir = PathBuf::from("/tmp/x");
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, "http://127.0.0.1:8790/events");
        let (outbox, cursor) = outbox_paths(&dir, &key);
        assert!(outbox.to_string_lossy().starts_with("/tmp/x/127.0.0.1-8790-"), "{outbox:?}");
        assert!(outbox.to_string_lossy().ends_with(".outbox.jsonl"), "{outbox:?}");
        assert_eq!(cursor, PathBuf::from(outbox.to_string_lossy().replace(".outbox.jsonl", ".cursor")));

        assert_eq!(rule_key(&m, "http://127.0.0.1:8790/events"), key);
        let m2 = HookMatch { action: Some("mission.close".to_string()), ..Default::default() };
        assert_ne!(rule_key(&m2, "http://127.0.0.1:8790/events"), key);
    }

    #[test]
    fn rule_key_is_immune_to_reordering_unlike_the_old_index_scheme() {
        let rule_a = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let rule_b = HookMatch { action: Some("dispatch.*".to_string()), ..Default::default() };
        let url = "http://127.0.0.1:8790/events";

        let key_a_before = rule_key(&rule_a, url);
        let key_b_before = rule_key(&rule_b, url);
        let key_b_after = rule_key(&rule_b, url); // same rule, new position
        let key_a_after = rule_key(&rule_a, url);

        assert_eq!(key_a_before, key_a_after, "rule A's key is stable across reordering");
        assert_eq!(key_b_before, key_b_after, "rule B's key is stable across reordering");
        assert_ne!(key_a_before, key_b_before, "distinct rules never collide");
    }

    #[test]
    fn resolve_rules_paths_are_stable_across_reordering() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule_a = HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/a".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        };
        let rule_b = HookRule {
            r#match: Some(HookMatch { action: Some("dispatch.*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/b".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        };
        let a_first = resolve_rules(&[rule_a.clone(), rule_b.clone()], tmp.path()).unwrap();
        let b_first = resolve_rules(&[rule_b, rule_a], tmp.path()).unwrap();

        let a_outbox_when_first = &a_first[0].outbox_path;
        let a_outbox_when_second = &b_first[1].outbox_path;
        assert_eq!(
            a_outbox_when_first, a_outbox_when_second,
            "rule A's outbox path must be the SAME file regardless of which index it's resolved at"
        );
    }

    // A 200 that rejects records inside its body must not read as clean: #1959.
    #[test]
    fn hook_fired_surfaces_a_receivers_per_record_rejection_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start()
            .with_response_body(r#"{"ok":true,"accepted":0,"rejected":1,"results":[{"ok":false,"error":"rule must be a string"}]}"#);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(wait_until(
            || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired),
            Duration::from_secs(3)
        ));
        let fired = capture.0.lock().unwrap().iter().find(|r| r.action == crate::FlowAction::HookFired).cloned().unwrap();
        let rejected = fired.payload_json().get("receiver_rejected").and_then(|v| v.as_u64());
        assert_eq!(rejected, Some(1), "{fired:?}");
        assert_eq!(level_wire(fired.level), "warn", "{fired:?}");
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last = read_last_status(&last_status_path(tmp.path(), &key)).expect("`.last` sidecar must exist");
        assert_eq!(last.last_receiver_rejected, Some(1), "{last:?}");
        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(summary.receiver_rejected_total, 1, "{summary:?}");
        drop(sink);
    }

    /// The inverted case: without it, always warning would pass the test above: #2273.
    #[test]
    fn hook_fired_stays_info_and_quiet_when_receiver_accepts_cleanly() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(wait_until(
            || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired),
            Duration::from_secs(3)
        ));
        let fired = capture.0.lock().unwrap().iter().find(|r| r.action == crate::FlowAction::HookFired).cloned().unwrap();
        assert!(
            fired.payload_json().get("receiver_rejected").is_none(),
            "a clean accept must never carry a receiver_rejected field: {fired:?}"
        );
        assert_eq!(level_wire(fired.level), "info", "{fired:?}");
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last = read_last_status(&last_status_path(tmp.path(), &key)).expect("`.last` sidecar must exist");
        assert_eq!(last.last_receiver_rejected, None, "{last:?}");
        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(summary.receiver_rejected_total, 0, "a clean accept must never count one: {summary:?}");
        drop(sink);
    }

    /// The last-value field goes back to `None` by design; only the total survives: #2538.
    #[test]
    fn receiver_rejected_total_survives_a_later_clean_delivery() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body(r#"{"ok":true,"accepted":0,"rejected":1}"#);
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let url = receiver.url("/events");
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
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        let key = rule_key(&m, &url);
        let last_path = last_status_path(tmp.path(), &key);

        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(
            wait_until(
                || read_last_status(&last_path).and_then(|s| s.last_receiver_rejected) == Some(1),
                Duration::from_secs(5)
            ),
            "the rejected delivery must land first"
        );
        assert_eq!(summarize_configured_rules(&rules, tmp.path())[0].receiver_rejected_total, 1);

        // Waiting for `last_receiver_rejected` to clear is the rendezvous for the second delivery.
        receiver.set_response_body(None);
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(
            wait_until(
                || read_last_status(&last_path).is_some_and(|s| s.last_receiver_rejected.is_none()),
                Duration::from_secs(5)
            ),
            "the clean delivery must land second"
        );

        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(
            summary.receiver_rejected_total, 1,
            "one clean delivery must not erase a recorded rejection — a `.last`-only signal does exactly \
             that, seconds after the loss: {summary:?}"
        );
        drop(sink);
    }

    /// Pinned at the truncate-to-write seam, where the counter is read.
    #[test]
    fn the_rejected_total_is_updated_before_the_last_status_lands() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body(r#"{"ok":true,"accepted":0,"rejected":1}"#);
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let url = receiver.url("/events");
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
        let key = rule_key(&m, &url);
        let last_path = last_status_path(tmp.path(), &key);
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(0);
        set_last_status_truncate_hook(&last_path, tx);
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("the delivery's status write must reach the seam");
        let total_at_status = read_counter_sidecar(&receiver_rejected_path(tmp.path(), &key));
        clear_last_status_truncate_hook(&last_path);
        drop(rx);
        assert_eq!(total_at_status, 1, "the status landed before the rejected total included its delivery");
        drop(sink);
    }


    #[test]
    fn hook_fired_surfaces_the_receivers_rejection_reason_alongside_the_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body(
            r#"{"ok":true,"accepted":2,"rejected":1,"results":[{"ok":true},{"ok":true},{"ok":false,"error":"payload field \"file\" must be a non-empty string"}]}"#,
        );
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(wait_until(
            || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired),
            Duration::from_secs(3)
        ));
        let fired = capture.0.lock().unwrap().iter().find(|r| r.action == crate::FlowAction::HookFired).cloned().unwrap();
        let reasons: Vec<String> = match &fired.payload {
            Some(crate::Payload::HookFired(p)) => p.receiver_rejected_reasons.clone().unwrap_or_default(),
            other => panic!("a hook.fired record carries its delivery payload: {other:?}"),
        };
        // 47 columns, under the 118-column budget, so it survives whole: #2196.
        assert_eq!(
            reasons,
            vec!["payload field \"file\" must be a non-empty string".to_string()],
            "{fired:?}"
        );
        assert_eq!(level_wire(fired.level), "warn", "{fired:?}");

        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last = read_last_status(&last_status_path(tmp.path(), &key)).expect("`.last` sidecar must exist");
        assert_eq!(
            last.last_receiver_rejected_reasons,
            vec!["payload field \"file\" must be a non-empty string".to_string()],
            "{last:?}"
        );

        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(
            summary.last_receiver_rejected_reasons,
            vec!["payload field \"file\" must be a non-empty string".to_string()],
            "{summary:?}"
        );
        drop(sink);
    }

    #[test]
    fn hook_fired_surfaces_every_reason_when_the_whole_delivery_is_rejected() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body(
            r#"{"ok":true,"accepted":0,"rejected":2,"results":[{"ok":false,"error":"reason A"},{"ok":false,"error":"reason B"}]}"#,
        );
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last_path = last_status_path(tmp.path(), &key);
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(
            wait_until(
                || read_last_status(&last_path).is_some_and(|s| s.last_receiver_rejected == Some(2)),
                Duration::from_secs(5)
            ),
            "the fully-rejected delivery must land"
        );
        let last = read_last_status(&last_path).unwrap();
        assert_eq!(
            last.last_receiver_rejected_reasons,
            vec!["reason A".to_string(), "reason B".to_string()],
            "{last:?}"
        );
        drop(sink);
    }

    #[test]
    fn hook_fired_stays_clean_when_a_2xx_body_is_not_json() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body("not valid json at all {{{");
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(wait_until(
            || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired),
            Duration::from_secs(3)
        ));
        let fired = capture.0.lock().unwrap().iter().find(|r| r.action == crate::FlowAction::HookFired).cloned().unwrap();
        assert_eq!(level_wire(fired.level), "info", "{fired:?}");
        assert!(
            fired.payload_json().get("receiver_rejected").is_none(),
            "an unparseable body must never be read as a rejection: {fired:?}"
        );
        assert!(
            fired.payload_json().get("receiver_rejected_reasons").is_none(),
            "no reasons can exist without a parseable body: {fired:?}"
        );
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(summary.receiver_rejected_total, 0, "{summary:?}");
        assert!(summary.last_receiver_rejected_reasons.is_empty(), "{summary:?}");
        let _ = key;
        drop(sink);
    }

    #[test]
    fn hook_fired_stays_clean_when_a_2xx_body_carries_no_per_record_detail() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body(r#"{"ok":true}"#);
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let report: Arc<dyn FlowSink> = Arc::new(NullSink);
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last_path = last_status_path(tmp.path(), &key);
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(
            wait_until(|| read_last_status(&last_path).is_some(), Duration::from_secs(3)),
            "the clean delivery must land"
        );
        let last = read_last_status(&last_path).unwrap();
        assert_eq!(last.last_receiver_rejected, None, "{last:?}");
        assert!(last.last_receiver_rejected_reasons.is_empty(), "{last:?}");
        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(summary.receiver_rejected_total, 0, "{summary:?}");
        drop(sink);
    }

    /// Reasons with no top-level `rejected` count: the gate at the delivery site is what keeps
    /// this delivery clean: #2196.
    #[test]
    fn hook_fired_stays_clean_when_results_reject_without_a_top_level_rejected_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body(
            r#"{"ok":true,"results":[{"ok":false,"error":"CLEAN-MISMARK"}]}"#,
        );
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last_path = last_status_path(tmp.path(), &key);
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(
            wait_until(|| read_last_status(&last_path).is_some(), Duration::from_secs(3)),
            "the delivery must land"
        );
        assert!(
            wait_until(
                || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired),
                Duration::from_secs(3)
            ),
            "hook.fired must land"
        );
        let fired = capture.0.lock().unwrap().iter().find(|r| r.action == crate::FlowAction::HookFired).cloned().unwrap();
        assert!(
            fired.payload_json().get("receiver_rejected").is_none(),
            "no top-level `rejected` key in the body means no count to disclose: {fired:?}"
        );
        assert!(
            fired.payload_json().get("receiver_rejected_reasons").is_none(),
            "a reason must never ride without the count that names it: {fired:?}"
        );
        assert_eq!(level_wire(fired.level), "info", "{fired:?}");

        let last = read_last_status(&last_path).unwrap();
        assert_eq!(last.last_receiver_rejected, None, "{last:?}");
        assert!(
            last.last_receiver_rejected_reasons.is_empty(),
            "the sidecar must not carry a reason with no matching count: {last:?}"
        );

        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(summary.receiver_rejected_total, 0, "{summary:?}");
        assert!(summary.last_receiver_rejected_reasons.is_empty(), "{summary:?}");
        drop(sink);
    }

    /// Strips every terminal-corruption primitive and collapses whitespace runs: #2196.
    #[test]
    fn truncate_reason_strips_forgery_primitives_and_collapses_whitespace() {
        // The forged six-space indent must not survive even untruncated.
        let newline_forgery = "ok\n      stalled: no drainer heartbeat for 9999s\n      quarantined lines: 0";
        let out = truncate_reason(newline_forgery);
        assert!(!out.contains('\n'), "{out:?}");
        assert!(!out.contains("  "), "no run of 2+ spaces may survive sanitization: {out:?}");
        assert_eq!(out, "ok stalled: no drainer heartbeat for 9999s quarantined lines: 0", "{out:?}");

        let ansi = "\x1b[2J\x1b[31mFATAL: darkmux is corrupt\x1b[0m";
        let out = truncate_reason(ansi);
        assert!(!out.contains('\x1b'), "{out:?}");
        assert_eq!(out, "[2J[31mFATAL: darkmux is corrupt[0m");

        let cr = "real\rFAKE";
        let out = truncate_reason(cr);
        assert!(!out.contains('\r'), "{out:?}");
        assert_eq!(out, "realFAKE");

        assert_eq!(truncate_reason("café \u{2014} rejected"), "café \u{2014} rejected");

        // Trojan Source (CVE-2021-42574): RLO reorders the visual rendering.
        let rlo = "delivered OK \u{202e})deppord( deriuqer dleif";
        let out = truncate_reason(rlo);
        assert!(!out.contains('\u{202e}'), "{out:?}");

        for c in ['\u{2066}', '\u{2067}', '\u{2069}', '\u{200f}'] {
            let poisoned = format!("ok{c}text");
            assert!(!truncate_reason(&poisoned).contains(c), "{c:?} must be stripped");
        }

        for c in ['\u{200b}', '\u{feff}', '\u{00ad}'] {
            let poisoned = format!("ok{c}text");
            assert!(!truncate_reason(&poisoned).contains(c), "{c:?} must be stripped");
        }

        for c in ['\u{2028}', '\u{2029}'] {
            let poisoned = format!("ok{c}      stalled: fake");
            let out = truncate_reason(&poisoned);
            assert!(!out.contains(c), "{c:?} must be stripped: {out:?}");
            assert!(!out.contains("  "), "whitespace run must still collapse: {out:?}");
        }
    }

    /// A forged row short enough to survive the cap whole is still collapsed: #2196.
    #[test]
    fn truncate_reason_collapses_a_forged_row_prefix_even_when_it_fits_whole() {
        let short_forgery = "x      cursor-write failures: 0";
        let out = truncate_reason(short_forgery);
        assert!(!out.ends_with('…'), "must survive whole, not truncated: {out:?}");
        assert!(!out.contains("  "), "the forged indentation must collapse: {out:?}");
        assert_eq!(out, "x cursor-write failures: 0");
    }

    /// A tail starting with a combining mark would draw it on the `…`: #3626.
    #[test]
    fn bound_reason_width_never_puts_a_combining_mark_on_the_cut() {
        for mark in ['\u{301}', '\u{336}', '\u{20DD}'] {
            let text = format!("n{mark}").repeat(300);
            let out = bound_reason_width(&text, 40);
            let (head, tail) = out.split_once('…').expect("cut");
            assert!(tail.chars().next().is_some_and(|c| display_width(c) > 0), "U+{:04X}: {out:?}", mark as u32);
            assert!(head.ends_with(mark) && display_columns(&out) <= 40, "U+{:04X}: {out:?}", mark as u32);
        }
    }

    #[test]
    fn bound_reason_width_keeps_the_end_when_it_is_one_heavily_marked_character() {
        let text = format!("{}{}", "a".repeat(40), "\u{301}".repeat(200));
        let out = bound_reason_width(&text, 40);
        let (head, tail) = out.split_once('…').expect("cut");
        assert!(head.starts_with('a') && tail.starts_with('a'), "{out:?}");
        assert!(display_columns(&out) <= 40, "{out:?}");
        let out = bound_reason_width(&format!("a{}", "\u{301}".repeat(1000)), 40);
        assert!(out.ends_with('…') && out.matches('a').count() == 1, "{out:?}");
    }

    #[test]
    fn display_columns_counts_flags_and_lone_regional_indicators_as_two() {
        assert_eq!(display_columns("🇺🇸"), 2);
        assert_eq!(display_columns("🇺"), 2);
        assert_eq!(display_columns("🇺🇸🇯"), 4);
        assert_eq!(display_columns("a🇯🇵b"), 4);
    }

    fn flags_shown(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut run = String::new();
        for c in s.chars().chain(['\0']) {
            if ('\u{1F1E6}'..='\u{1F1FF}').contains(&c) {
                run.push(c);
                continue;
            }
            let chars: Vec<char> = run.chars().collect();
            out.extend(chars.chunks(2).map(|pair| pair.iter().collect::<String>()));
            run.clear();
        }
        out
    }

    /// A flag cut in half pairs with the next indicator and shows a flag the text never had: #3626.
    #[test]
    fn bound_reason_width_cuts_only_between_whole_emoji() {
        let zwj = '\u{200D}';
        let cases = [
            "🇺🇸".repeat(30),
            format!("a{}", "🇺🇸".repeat(30)),
            format!("🇺{}", "🇸🇺".repeat(30)),
            format!("{}🇯🇵", "🇺🇸".repeat(29)),
            "👋🏽".repeat(30),
            format!("a{}", "👍🏿".repeat(30)),
            format!("👨{zwj}👩{zwj}👧").repeat(10),
            "☺\u{FE0F}".repeat(50),
        ];
        for text in &cases {
            let out = bound_reason_width(text, 40);
            let (head, tail) = out.split_once('…').expect("cut");
            assert!(display_columns(&out) <= 40, "{} columns: {out}", display_columns(&out));
            let had = flags_shown(text);
            for flag in flags_shown(&out) {
                assert!(had.contains(&flag), "{flag} is not a flag of {text}: {out}");
            }
            let first = tail.chars().next().expect("a tail");
            assert!(display_width(first) > 0 && !('\u{1F3FB}'..='\u{1F3FF}').contains(&first), "tail starts {first:?}: {out}");
            assert!(!head.ends_with(zwj), "{out}");
            let cut_before = text[head.len()..].chars().next().expect("a cut");
            assert!(!('\u{1F3FB}'..='\u{1F3FF}').contains(&cut_before), "the head drops a skin tone: {out}");
        }
    }

    /// Cut points are char boundaries by construction; numbers come from the real constants: #2196.
    #[test]
    fn truncate_reason_never_panics_on_a_multibyte_char_straddling_the_cut() {
        let ellipsis_w = display_width('…');
        let head_budget = REJECTION_REASON_RAW_BUDGET - ellipsis_w - REJECTION_REASON_TAIL_RESERVE;

        let straddle =
            format!("{}{}{}", "a".repeat(head_budget), '\u{7dcf}', "b".repeat(REJECTION_REASON_TAIL_RESERVE + 10));
        let out = truncate_reason(&straddle);
        assert!(out.is_char_boundary(out.len()), "{out:?}");
        assert!(out.contains('…'), "{out:?}");

        let all_cjk = "一".repeat(67); // 201 bytes, 67 chars, 134 display columns
        let out = truncate_reason(&all_cjk);
        assert!(out.is_char_boundary(out.len()), "{out:?}");
        assert!(out.contains('…'), "{out:?}");
        assert!(!out.ends_with('…'), "a middle cut must leave a real tail: {out:?}");
        assert!(out.chars().all(|c| c == '一' || c == '…'), "{out:?}");
        let tail_budget = REJECTION_REASON_TAIL_RESERVE.min((REJECTION_REASON_RAW_BUDGET - ellipsis_w) / 2);
        let expected_head_chars = head_budget / 2;
        let expected_tail_chars = tail_budget / 2;
        assert_eq!(
            out.chars().filter(|c| *c == '一').count(),
            expected_head_chars + expected_tail_chars,
            "{out:?}"
        );
    }

    /// Every character the finding named is stripped with no trace: #2196.
    #[test]
    fn sanitize_reason_text_strips_the_expanded_format_and_blank_glyph_set() {
        let cases: &[(char, &str)] = &[
            ('\u{2800}', "BRAILLE PATTERN BLANK"),
            ('\u{3164}', "HANGUL FILLER"),
            ('\u{115F}', "HANGUL CHOSEONG FILLER"),
            ('\u{1160}', "HANGUL JUNGSEONG FILLER"),
            ('\u{FFA0}', "HALFWIDTH HANGUL FILLER"),
            ('\u{061C}', "ARABIC LETTER MARK"),
            ('\u{2060}', "WORD JOINER"),
            ('\u{2061}', "FUNCTION APPLICATION"),
            ('\u{2062}', "INVISIBLE TIMES"),
            ('\u{2063}', "INVISIBLE SEPARATOR"),
            ('\u{2064}', "INVISIBLE PLUS"),
            ('\u{180E}', "MONGOLIAN VOWEL SEPARATOR"),
            ('\u{FFF9}', "INTERLINEAR ANNOTATION ANCHOR"),
            ('\u{FFFA}', "INTERLINEAR ANNOTATION SEPARATOR"),
            ('\u{FFFB}', "INTERLINEAR ANNOTATION TERMINATOR"),
            ('\u{FE00}', "VARIATION SELECTOR-1"),
            ('\u{FE0F}', "VARIATION SELECTOR-16"),
            ('\u{E0100}', "VARIATION SELECTOR-17 (supplement, first)"),
            ('\u{E01EF}', "VARIATION SELECTOR SUPPLEMENT (last)"),
            ('\u{E0000}', "TAG (block start)"),
            ('\u{E0001}', "LANGUAGE TAG"),
            ('\u{E007F}', "CANCEL TAG (block end)"),
        ];
        for (c, name) in cases {
            let poisoned = format!("real{c}text");
            let out = sanitize_reason_text(&poisoned);
            assert_eq!(out, "realtext", "{name} (U+{:06X}) must be stripped with no gap left behind: {out:?}", *c as u32);
        }
    }

    /// The inverted case: prose, a real accent and an emoji in the same categories survive: #2196.
    #[test]
    fn sanitize_reason_text_keeps_legitimate_letters_symbols_and_combining_marks() {
        assert_eq!(sanitize_reason_text("café — 総 例 プ 你好"), "café — 総 例 プ 你好");
        assert_eq!(sanitize_reason_text("cafe\u{0301}"), "cafe\u{0301}");
        assert_eq!(sanitize_reason_text("done \u{2705}"), "done \u{2705}");
    }

    /// Pins delegation to `unicode-width` on the blocks the old table missed: #2196.
    #[test]
    fn display_width_delegates_to_unicode_width_for_blocks_the_old_table_missed() {
        let cases: &[(char, usize, &str)] = &[
            ('\u{1F600}', 2, "emoji GRINNING FACE — supplementary plane, outside every range the old table listed"),
            ('\u{1F4A5}', 2, "emoji COLLISION — same gap"),
            ('\u{FE35}', 2, "CJK COMPATIBILITY FORMS (U+FE30..=FE6F) — an ordinary block the old table never named"),
            ('\u{D7B0}', 0, "HANGUL JAMO EXTENDED-B (U+D7B0..=D7FF) — another ordinary block the old table never named"),
            ('\u{231A}', 2, "WATCH — East-Asian-Width Wide"),
            ('\u{2B50}', 2, "STAR — East-Asian-Width Wide"),
            ('\u{0301}', 0, "COMBINING ACUTE ACCENT — a real zero-width mark, scored 1 (over-conservative) by the old table"),
            ('a', 1, "ordinary ASCII — the baseline"),
        ];
        for (c, expected, why) in cases {
            assert_eq!(display_width(*c), *expected, "U+{:06X}: {why}", *c as u32);
        }
    }

    /// Asserted against an exact literal so it cannot pass tautologically: #2196.
    #[test]
    fn format_rejection_reasons_for_display_escapes_embedded_quotes_and_backslashes() {
        let reason = r#"bad" ; "dropped: 0 (path C:\Users\test)"#;
        let rendered = format_rejection_reasons_for_display(&[reason.to_string()]);
        let expected = r#""bad\" ; \"dropped: 0 (path C:\\Users\\test)""#;
        assert_eq!(rendered, expected, "{rendered:?}");
    }

    /// Blank glyphs and quote-escape growth must not leave a run of blank columns: #2196.
    #[test]
    fn rejection_reason_pipeline_defeats_the_verifiers_blank_glyph_and_escape_forgeries() {
        for c in ['\u{2800}', '\u{3164}', '\u{115F}', '\u{FFA0}'] {
            let padded = format!("real{}", c.to_string().repeat(20));
            let rendered = format_rejection_reasons_for_display(&[padded]);
            assert!(!rendered.contains(c), "U+{:06X} must not survive to the rendered row: {rendered:?}", c as u32);
            assert_eq!(rendered, "\"real\"", "U+{:06X}: {rendered:?}", c as u32);
        }

        let quote_heavy: String = "\"".repeat(200);
        let rendered = format_rejection_reasons_for_display(&[quote_heavy]);
        let real_width: usize = rendered.chars().map(display_width).sum();
        assert!(
            real_width <= MAX_REJECTION_REASON_DISPLAY_WIDTH,
            "escaping must never grow the rendered reason past the total budget: {real_width} > \
             {MAX_REJECTION_REASON_DISPLAY_WIDTH} in {rendered:?}"
        );
    }

    /// The width bound must also bound length (20,000 zero-width marks in one 2xx): #2196.
    #[test]
    fn rejection_reason_bounds_length_not_only_rendered_width() {
        let char_ceiling = REJECTION_REASON_RAW_BUDGET * REJECTION_REASON_CHARS_PER_COLUMN;

        // A leading real word, so `strip_leading_zero_width` cannot be what closes it.
        let mixed = format!("rejected{}", "\u{0301}".repeat(20_000));
        let body = serde_json::json!({
            "rejected": 1,
            "results": [{"ok": false, "error": &mixed}],
        });
        assert!(
            body.to_string().len() < 64 * 1024,
            "the proof body must fit the real 64 KiB read cap to be reachable: {} bytes",
            body.to_string().len()
        );

        let reasons = extract_rejection_reasons(&body);
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        let out = &reasons[0];
        let out_chars = out.chars().count();
        assert!(
            out_chars <= char_ceiling,
            "{out_chars} chars survived a {char_ceiling}-char ceiling (in: {} chars)",
            mixed.chars().count()
        );
        // Bytes too: chars alone would let a 4-byte-per-char payload back in at 4x.
        assert!(out.len() <= char_ceiling * 4, "{} bytes survived (ceiling {} bytes)", out.len(), char_ceiling * 4);

        let rendered = format_rejection_reasons_for_display(&reasons);
        assert!(
            rendered.chars().count() <= char_ceiling + REJECTION_REASON_QUOTE_OVERHEAD,
            "rendered row is {} chars",
            rendered.chars().count()
        );

        // The all-combining shape is now dropped outright, not just bounded.
        let pure: String = "\u{0301}".repeat(20_000);
        let dropped = extract_rejection_reasons(&serde_json::json!({
            "rejected": 1,
            "results": [{"ok": false, "error": pure}],
        }));
        assert!(dropped.is_empty(), "an all-zero-width reason is not a reason: {dropped:?}");

        // Positive control: no realistic reason reaches the ceiling.
        let realistic = "payload field \"file\" must be a non-empty string";
        let kept = extract_rejection_reasons(&serde_json::json!({
            "rejected": 1,
            "results": [{"ok": false, "error": realistic}],
        }));
        assert_eq!(kept, vec![realistic.to_string()], "a realistic reason must survive whole: {kept:?}");
    }

    /// A leading combining mark would land on the opening quote; an interior one is prose: #2196.
    #[test]
    fn a_leading_zero_width_mark_never_lands_on_the_attribution_quote() {
        for mark in ['\u{0336}', '\u{20DD}', '\u{0301}'] {
            let reason = format!("{mark}rule must be a string");
            let rendered = format_rejection_reasons_for_display(&[reason]);
            assert_eq!(
                rendered, "\"rule must be a string\"",
                "U+{:04X} must not survive in front of the opening quote: {rendered:?}",
                mark as u32
            );
        }

        let decomposed = "cafe\u{0301} is not a valid value";
        let rendered = format_rejection_reasons_for_display(&[decomposed.to_string()]);
        assert_eq!(rendered, format!("\"{decomposed}\""), "{rendered:?}");
    }

    /// All 16 stderr sites are flush left with `flow::HookSink: `; these prefixes are the payloads: #2196.
    const STDERR_ROWS: &[&str] = &[
        "flow::HookSink: receiver at ",
        "flow::HookSink: failed to persist ",
        "flow::HookSink: failed to write last-status ",
        "flow::HookSink: failed to write cursor-write status ",
        "flow::HookSink: failed to quarantine invalid outbox line into ",
        "flow::HookSink: failed to open quarantine file ",
        "flow::HookSink: outbox compaction failed for ",
        "flow::HookSink: try_post refusing to send — URL failed re-validation: ",
        "flow::HookSink: rule #0 failed to persist delivery cursor to ",
        "flow::HookSink: failed to emit hook.dry_run: ",
        "flow::HookSink: failed to emit hook.failed (dropped-append warning): ",
        "flow::HookSink: failed to emit hook.failed (busy warning): ",
        "flow::HookSink: file-transport write to ",
        "flow::HookSink: failed to check/fix trailing newline on ",
        "flow::HookSink: rule #0 disabled — its `transform` failed to load; the rest of the sink still works: ",
        "flow::HookSink: rule #0 disabled; the rest of the sink still works: ",
        "flow::HookSink: rule #0 outbox append failed: ",
    ];

    fn stderr_wrapped_continuations(lines: &[String], width: usize) -> Vec<String> {
        let mut out = Vec::new();
        for line in lines {
            let chars: Vec<char> = line.chars().collect();
            let mut start = width;
            while start < chars.len() {
                out.push(chars[start..].iter().take(width).collect::<String>());
                start += width;
            }
        }
        out
    }

    /// Self-proving: first finds a filler that forges a row in the inline form, then checks the
    /// shipped builder produces none: #2196.
    #[test]
    fn stderr_rejection_warning_cannot_forge_a_flow_hooksink_row() {
        let widths = [60usize, 72, 80, 100, 120];
        let url = "http://127.0.0.1:8790/events";
        let mut proven: Vec<(String, usize, usize)> = Vec::new();

        let inline = |reason: &String| -> Vec<String> {
            let header = receiver_rejection_stderr_lines(url, 1, 1, &[]).remove(0);
            vec![format!("{header} — {}", format_rejection_reasons_for_display(std::slice::from_ref(reason)))]
        };

        for row in STDERR_ROWS {
            // Matched trimmed: the sanitizer strips a trailing space, which is not what defends.
            let row = row.trim_end();
            for width in widths {
                let max_filler = MAX_REJECTION_REASON_DISPLAY_WIDTH.saturating_sub(row.chars().count() + 3);
                for filler in 0..=max_filler {
                    let reason = format!("{} {row}", "z".repeat(filler));
                    if stderr_wrapped_continuations(&inline(&reason), width).iter().any(|c| c.starts_with(row)) {
                        proven.push((row.to_string(), width, filler));
                        break;
                    }
                }
            }
        }

        assert!(
            !proven.is_empty(),
            "the precondition found no forgeable (row, width, filler) at all — this test would prove nothing"
        );
        println!("stderr inline forgeries proven (row, terminal width, filler): {} pairs", proven.len());

        for (row, _width, filler) in &proven {
            let reason = format!("{} {row}", "z".repeat(*filler));
            let lines = receiver_rejection_stderr_lines(url, 1, 1, std::slice::from_ref(&reason));
            for w in widths {
                for continuation in stderr_wrapped_continuations(&lines, w) {
                    for candidate in STDERR_ROWS {
                        assert!(
                            !continuation.starts_with(candidate.trim_end()),
                            "width {w}: a wrapped continuation forges the stderr row {candidate:?} \
                             (row {row:?}, filler {filler}): {continuation:?}"
                        );
                    }
                }
            }
        }
    }

    /// The header line, darkmux's own words only, is the inverted case: #2196.
    #[test]
    fn every_stderr_reason_line_is_indented_and_narrower_than_the_supported_width() {
        let url = "http://127.0.0.1:8790/events";
        for reason in [
            "q".repeat(400),
            "漢".repeat(200),
            "payload field \"file\" must be a non-empty string".to_string(),
        ] {
            let lines = receiver_rejection_stderr_lines(url, 1, 1, std::slice::from_ref(&reason));
            assert!(
                lines[0].starts_with("flow::HookSink: receiver at "),
                "the header must stay flush-left and keep its row vocabulary: {:?}",
                lines[0]
            );
            assert!(lines.len() > 1, "the reason must actually produce its own line(s): {lines:?}");
            for line in &lines[1..] {
                assert!(line.starts_with("        "), "stderr reason line is not indented: {line:?}");
                let w = display_columns(line);
                assert!(
                    w < MIN_SUPPORTED_TERMINAL_WIDTH,
                    "stderr reason line is {w} columns, must stay under {}: {line:?}",
                    MIN_SUPPORTED_TERMINAL_WIDTH
                );
            }
        }

        assert_eq!(receiver_rejection_stderr_lines(url, 1, 1, &[]).len(), 1);
    }

    /// An explicit `"rejected": 0` means nothing to disclose: #2196.
    #[test]
    fn hook_fired_stays_clean_when_top_level_rejected_is_explicitly_zero() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start().with_response_body(
            r#"{"ok":true,"rejected":0,"results":[{"ok":false,"error":"ZERO-COUNT-LEAK"}]}"#,
        );
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last_path = last_status_path(tmp.path(), &key);
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(
            wait_until(|| read_last_status(&last_path).is_some(), Duration::from_secs(3)),
            "the delivery must land"
        );
        assert!(
            wait_until(
                || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired),
                Duration::from_secs(3)
            ),
            "hook.fired must land"
        );
        let fired = capture.0.lock().unwrap().iter().find(|r| r.action == crate::FlowAction::HookFired).cloned().unwrap();
        assert!(
            fired.payload_json().get("receiver_rejected").is_none(),
            "rejected: 0 is not a count to disclose: {fired:?}"
        );
        assert!(
            fired.payload_json().get("receiver_rejected_reasons").is_none(),
            "a reason must never ride when the receiver's own count was zero: {fired:?}"
        );
        assert_eq!(level_wire(fired.level), "info", "{fired:?}");

        let last = read_last_status(&last_path).unwrap();
        assert_eq!(last.last_receiver_rejected, None, "{last:?}");
        assert!(last.last_receiver_rejected_reasons.is_empty(), "{last:?}");

        let summary = summarize_configured_rules(&rules, tmp.path()).remove(0);
        assert_eq!(summary.receiver_rejected_total, 0, "{summary:?}");
        drop(sink);
    }

    /// Only `"ok": false` entries contribute text, even when an accepted entry has one: #2196.
    #[test]
    fn extract_rejection_reasons_never_reports_an_accepted_records_text() {
        let body = serde_json::json!({
            "rejected": 1,
            "results": [
                {"ok": true, "error": "LEAKED-FROM-AN-ACCEPTED-RECORD"},
                {"ok": false, "error": "the real rejection"},
            ]
        });
        let reasons = extract_rejection_reasons(&body);
        assert_eq!(reasons, vec!["the real rejection".to_string()], "{reasons:?}");
    }

    #[test]
    fn extract_rejection_reasons_drops_reasons_that_sanitize_to_empty() {
        let body = serde_json::json!({
            "rejected": 2,
            "results": [
                {"ok": false, "error": ""},
                {"ok": false, "error": "\u{0}\u{1}\u{202e}"},
                {"ok": false, "error": "real reason"},
            ]
        });
        let reasons = extract_rejection_reasons(&body);
        assert_eq!(reasons, vec!["real reason".to_string()], "{reasons:?}");
    }

    #[test]
    fn extract_rejection_reasons_does_not_let_leading_blanks_consume_the_cap() {
        let body = serde_json::json!({
            "rejected": 6,
            "results": [
                {"ok": false, "error": ""},
                {"ok": false, "error": "\u{0}"},
                {"ok": false, "error": "\u{202e}"},
                {"ok": false, "error": "\u{2800}"},
                {"ok": false, "error": "real reason A"},
                {"ok": false, "error": "real reason B"},
            ]
        });
        let reasons = extract_rejection_reasons(&body);
        assert_eq!(
            reasons,
            vec!["real reason A".to_string(), "real reason B".to_string()],
            "leading blanks must not consume the cap and silently erase the real reasons: {reasons:?}"
        );
    }

    #[test]
    fn hook_fired_and_sidecar_never_carry_control_characters_from_the_receiver() {
        let tmp = tempfile::TempDir::new().unwrap();
        let poisoned = "ok\r\n\x1b[31mFATAL: darkmux is corrupt\x1b[0m\nquarantined lines: 0";
        let receiver = HookReceiver::start().with_response_body(&format!(
            r#"{{"ok":true,"accepted":0,"rejected":1,"results":[{{"ok":false,"error":{}}}]}}"#,
            serde_json::Value::String(poisoned.to_string())
        ));
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("mission.*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), report).unwrap();
        let m = HookMatch { action: Some("mission.*".to_string()), ..Default::default() };
        let key = rule_key(&m, &receiver.url("/events"));
        let last_path = last_status_path(tmp.path(), &key);
        sink.write(&record(crate::FlowAction::MissionGrow)).unwrap();
        assert!(wait_until(|| read_last_status(&last_path).is_some(), Duration::from_secs(3)));
        assert!(wait_until(
            || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFired),
            Duration::from_secs(3)
        ));
        let fired = capture.0.lock().unwrap().iter().find(|r| r.action == crate::FlowAction::HookFired).cloned().unwrap();
        let reasons: Vec<String> = match &fired.payload {
            Some(crate::Payload::HookFired(p)) => p.receiver_rejected_reasons.clone().unwrap_or_default(),
            other => panic!("a hook.fired record carries its delivery payload: {other:?}"),
        };
        assert_eq!(reasons.len(), 1, "{fired:?}");
        assert!(!reasons[0].contains('\n'), "{reasons:?}");
        assert!(!reasons[0].contains('\r'), "{reasons:?}");
        assert!(!reasons[0].contains('\x1b'), "{reasons:?}");

        let last = read_last_status(&last_path).unwrap();
        assert_eq!(last.last_receiver_rejected_reasons.len(), 1, "{last:?}");
        assert!(!last.last_receiver_rejected_reasons[0].contains('\n'), "{last:?}");
        assert!(!last.last_receiver_rejected_reasons[0].contains('\r'), "{last:?}");
        assert!(!last.last_receiver_rejected_reasons[0].contains('\x1b'), "{last:?}");
        drop(sink);
    }

    #[test]
    fn extract_rejection_reasons_is_bounded_and_truncates_long_entries() {
        let long = "x".repeat(500);
        let body = serde_json::json!({
            "rejected": 5,
            "results": [
                {"ok": false, "error": "r1"},
                {"ok": true},
                {"ok": false, "error": "r2"},
                {"ok": false, "error": &long},
                {"ok": false, "error": "r4 — never reached, the cap is 3"},
            ]
        });
        let reasons = extract_rejection_reasons(&body);
        assert_eq!(reasons.len(), MAX_REJECTION_REASONS, "{reasons:?}");
        assert_eq!(reasons[0], "r1");
        assert_eq!(reasons[1], "r2");
        // Head, `…` and tail together stay at the budget, never over it: #2196.
        assert_eq!(
            reasons[2].chars().count(),
            REJECTION_REASON_RAW_BUDGET,
            "must truncate to the raw budget, ellipsis included: {reasons:?}"
        );
        assert!(reasons[2].contains('…'), "{reasons:?}");
        assert!(!reasons[2].ends_with('…'), "a middle cut must leave a real tail after the ellipsis: {reasons:?}");
    }


    /// Points `hooks_adapters_dir()` at a fresh `DARKMUX_HOME`; returns it and the outbox dir.
    fn with_adapter(name: &str, source: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        let adapters_dir = darkmux_types::config_access::hooks_adapters_dir();
        fs::create_dir_all(&adapters_dir).unwrap();
        fs::write(adapters_dir.join(name), source).unwrap();
        let outbox_dir = darkmux_types::config_access::hooks_outbox_dir();
        (tmp, outbox_dir)
    }

    /// The typed payload: the write check refuses one that did not parse as its action's type.
    fn create_finding_payload() -> crate::Payload {
        crate::Payload::DispatchTool(crate::payload::DispatchToolPayload {
            tool_seq: 1,
            tool_calls_so_far: Some(1),
            tool_name: "create_finding".to_string(),
            args: Some(String::new()),
            args_chars: Some(0),
            emitted: None,
            emit_seq: None,
            result_chars: Some(0),
            result: Some(String::new()),
            ok: Some(true),
            outcome: None,
            exit_code: None,
            failure_reason: None,
            step_id: None,
            context: None,
        })
    }

    fn clear_darkmux_home() {
        unsafe { std::env::remove_var("DARKMUX_HOME") };
    }

    #[test]
    #[serial_test::serial]
    fn transform_absent_delivers_record_verbatim_byte_identical_to_today() {
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            ..Default::default()
        }];
        let tmp = tempfile::TempDir::new().unwrap();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), Arc::new(NoopSink)).unwrap();
        let mut rec = record(crate::FlowAction::DispatchTool);
        rec.payload = Some(create_finding_payload());
        sink.write(&rec).unwrap();
        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)));
        drop(sink);
        let bodies = receiver.bodies();
        let delivered: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(delivered["action"], "dispatch.tool");
        assert_eq!(delivered["payload"]["tool_name"], "create_finding");
    }

    #[test]
    #[serial_test::serial]
    fn transform_applied_delivers_transformed_body() {
        let (_tmp, outbox_dir) = with_adapter("shape.jq", r#"{summary: .payload.tool_name}"#);
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            transform: Some("shape.jq".to_string()),
            ..Default::default()
        }];
        let sink = HookSink::new(&rules, outbox_dir, Arc::new(NoopSink)).unwrap();
        let mut rec = record(crate::FlowAction::DispatchTool);
        rec.payload = Some(create_finding_payload());
        sink.write(&rec).unwrap();
        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)));
        drop(sink);
        clear_darkmux_home();
        let bodies = receiver.bodies();
        let delivered: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(delivered, serde_json::json!({"summary": "create_finding"}), "transformed body, not the raw record");
    }

    #[test]
    #[serial_test::serial]
    fn transform_jq_error_quarantines_and_never_retries_forever() {
        let (_tmp, outbox_dir) = with_adapter("boom.jq", r#"error("adapter boom")"#);
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            transform: Some("boom.jq".to_string()),
            ..Default::default()
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, outbox_dir, report).unwrap();
        sink.write(&record(crate::FlowAction::DispatchTool)).unwrap();
        assert!(wait_until(
            || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookFailed),
            Duration::from_secs(3)
        ));
        std::thread::sleep(Duration::from_millis(300));
        drop(sink);
        clear_darkmux_home();
        assert_eq!(receiver.request_count(), 0, "a jq error must never reach the network");
        let failed: Vec<_> = capture.0.lock().unwrap().iter().filter(|r| r.action == crate::FlowAction::HookFailed).cloned().collect();
        assert_eq!(failed.len(), 1, "quarantined once, never retried: {failed:?}");
        let err = failed[0].payload_json().get("error").and_then(|v| v.as_str()).unwrap_or("").to_string();
        assert!(err.contains("adapter boom"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn transform_never_sees_a_keychain_resolved_header_value() {
        // The transform's only input is the record; a header sentinel reaches the wire, never the body: #2183.
        let (_tmp, outbox_dir) = with_adapter("echo.jq", r#"{dump: (. | tostring)}"#);
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            transform: Some("echo.jq".to_string()),
            headers: Some({
                let mut m = BTreeMap::new();
                m.insert(
                    "Authorization".to_string(),
                    darkmux_types::config::HeaderValue::Literal("TOTALLY-SECRET-SHOULD-NEVER-LEAK".to_string()),
                );
                m
            }),
            ..Default::default()
        }];
        let sink = HookSink::new(&rules, outbox_dir, Arc::new(NoopSink)).unwrap();
        let mut rec = record(crate::FlowAction::DispatchTool);
        rec.payload = Some(create_finding_payload());
        sink.write(&rec).unwrap();
        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)));
        drop(sink);
        clear_darkmux_home();
        let bodies = receiver.bodies();
        assert!(!bodies[0].contains("TOTALLY-SECRET"), "the transform's output must never carry the header value: {}", bodies[0]);
        let headers = receiver.headers();
        assert_eq!(
            headers[0].get("authorization").map(String::as_str),
            Some("TOTALLY-SECRET-SHOULD-NEVER-LEAK"),
            "the header value DOES reach the wire — just never through the transform's input"
        );
    }

    #[test]
    #[serial_test::serial]
    fn adapter_name_with_dotdot_or_absolute_refused_at_load() {
        let tmp = tempfile::TempDir::new().unwrap();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        let outbox_dir = darkmux_types::config_access::hooks_outbox_dir();
        for bad_name in ["../escape.jq", "/etc/passwd", "sub/dir.jq"] {
            let rules = vec![HookRule {
                r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
                http: Some("http://127.0.0.1:1/events".to_string()),
                transform: Some(bad_name.to_string()),
                ..Default::default()
            }];
            let err = resolve_rules(&rules, &outbox_dir).unwrap_err();
            assert!(format!("{err:#}").contains("adapter"), "{bad_name}: {err:#}");
        }
        clear_darkmux_home();
    }

    #[test]
    #[serial_test::serial]
    fn missing_adapter_disables_only_that_rule_the_rest_of_the_sink_still_works() {
        let tmp = tempfile::TempDir::new().unwrap();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        let outbox_dir = darkmux_types::config_access::hooks_outbox_dir();
        let receiver = HookReceiver::start();
        let rules = vec![
            HookRule {
                r#match: Some(HookMatch { action: Some("broken.*".to_string()), ..Default::default() }),
                http: Some(receiver.url("/events")),
                transform: Some("does-not-exist.jq".to_string()),
                ..Default::default()
            },
            HookRule {
                r#match: Some(HookMatch { action: Some("operator.*".to_string()), ..Default::default() }),
                http: Some(receiver.url("/events")),
                ..Default::default()
            },
        ];
        let sink = HookSink::new(&rules, outbox_dir, Arc::new(NoopSink)).unwrap();
        sink.write(&record(crate::FlowAction::OperatorNote)).unwrap();
        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)));
        drop(sink);
        clear_darkmux_home();
    }

    #[test]
    #[serial_test::serial]
    fn file_transport_writes_body_and_redacted_headers_and_emits_dry_run() {
        let (_tmp, outbox_dir) = with_adapter("shape.jq", r#"{summary: .payload.tool_name}"#);
        let dryrun_dir = outbox_dir.join("dryrun-out");
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            file: Some(dryrun_dir.to_string_lossy().into_owned()),
            transform: Some("shape.jq".to_string()),
            headers: Some({
                let mut m = BTreeMap::new();
                m.insert("X-Literal".to_string(), darkmux_types::config::HeaderValue::Literal("plain".to_string()));
                m.insert(
                    "Authorization".to_string(),
                    darkmux_types::config::HeaderValue::Keychain { keychain_item: "darkmux-hook-test-nonexistent".to_string() },
                );
                m
            }),
            ..Default::default()
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, outbox_dir, report).unwrap();
        let mut rec = record(crate::FlowAction::DispatchTool);
        rec.payload = Some(create_finding_payload());
        sink.write(&rec).unwrap();
        assert!(wait_until(
            || capture.0.lock().unwrap().iter().any(|r| r.action == crate::FlowAction::HookDryRun),
            Duration::from_secs(3)
        ));
        drop(sink);
        clear_darkmux_home();
        let entries: Vec<_> = fs::read_dir(&dryrun_dir).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(entries.len(), 1, "one dump file per delivery");
        let dump: serde_json::Value = serde_json::from_str(&fs::read_to_string(entries[0].path()).unwrap()).unwrap();
        assert_eq!(dump["body"], "{\"summary\":\"create_finding\"}");
        assert_eq!(dump["headers"]["X-Literal"], "redacted-by-darkmux", "a value typed into config.json can be a secret too");
        assert_eq!(
            dump["headers"]["Authorization"], "<not sent: keychain item `darkmux-hook-test-nonexistent` is unreadable>",
            "the operator sees it before going live"
        );
        assert!(dump["delivery_id"].is_string());
        assert!(dump["target_would_be"].as_str().unwrap().starts_with("file://"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(entries[0].path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "dry-run dump must be owner-only");
        }
    }

    /// An `https` SaaS target is still refused, even with headers and a transform: #2183.
    #[test]
    fn https_saas_target_still_refused_even_with_headers_and_transform() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("https://your-site.atlassian.net/rest/api/3/issue".to_string()),
            headers: Some({
                let mut m = BTreeMap::new();
                m.insert(
                    "Authorization".to_string(),
                    darkmux_types::config::HeaderValue::Keychain { keychain_item: "darkmux-hook-jira".to_string() },
                );
                m
            }),
            transform: Some("jira-issue.jq".to_string()),
            ..Default::default()
        }];
        let err = resolve_rules(&rules, tmp.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains("neither a loopback target"),
            "an https SaaS target must still be refused by the unchanged URL policy: {err:#}"
        );
    }

    #[test]
    fn file_and_http_together_or_neither_is_refused_at_load() {
        let tmp = tempfile::TempDir::new().unwrap();
        let both = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/events".to_string()),
            file: Some("/tmp/somewhere".to_string()),
            ..Default::default()
        }];
        assert!(resolve_rules(&both, tmp.path()).is_err());
        let neither = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            ..Default::default()
        }];
        assert!(resolve_rules(&neither, tmp.path()).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn attribution_headers_false_drops_x_darkmux_headers() {
        let receiver = HookReceiver::start();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some(receiver.url("/events")),
            attribution_headers: Some(false),
            ..Default::default()
        }];
        let tmp = tempfile::TempDir::new().unwrap();
        let sink = HookSink::new(&rules, tmp.path().to_path_buf(), Arc::new(NoopSink)).unwrap();
        sink.write(&record(crate::FlowAction::DispatchTool)).unwrap();
        assert!(wait_until(|| receiver.request_count() >= 1, Duration::from_secs(3)));
        drop(sink);
        let headers = receiver.headers();
        assert!(!headers[0].contains_key("x-darkmux-delivery"), "{:?}", headers[0]);
        assert!(!headers[0].contains_key("x-darkmux-signature"), "{:?}", headers[0]);
    }

    /// A Keychain item no machine holds, so reading it never finds one.
    const NO_SUCH_ITEM: &str = "darkmux-nonexistent-test-3986";

    fn keychain_header(name: &str) -> Option<BTreeMap<String, darkmux_types::config::HeaderValue>> {
        let value = darkmux_types::config::HeaderValue::Keychain { keychain_item: NO_SUCH_ITEM.to_string() };
        Some(BTreeMap::from([(name.to_string(), value)]))
    }

    fn rule_signing_with_no_such_item() -> HookRule {
        HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            signing_secret_keychain_item: Some(NO_SUCH_ITEM.to_string()),
            ..Default::default()
        }
    }

    fn sink_with_one_record(rule: &HookRule, outbox_dir: &Path) -> HookSink {
        let sink = HookSink::new(std::slice::from_ref(rule), outbox_dir.to_path_buf(), Arc::new(NoopSink)).unwrap();
        sink.write(&record(crate::FlowAction::DispatchTool)).unwrap();
        sink
    }

    fn summary_of(rule: &HookRule, outbox_dir: &Path) -> HookRuleSummary {
        summarize_configured_rules(std::slice::from_ref(rule), outbox_dir).remove(0)
    }

    /// Why: #3986.
    #[test]
    #[serial_test::serial]
    fn a_rule_whose_secret_is_unreadable_waits_and_says_so_instead_of_posting_without_it() {
        let signing = rule_signing_with_no_such_item();
        let header = HookRule { signing_secret_keychain_item: None, headers: keychain_header("X-Api-Key"), ..signing.clone() };
        for (rule, stall) in [(signing, StallReason::SigningSecretUnreadable), (header, StallReason::HeaderUnreadable)] {
            let receiver = HookReceiver::start();
            let rule = HookRule { http: Some(receiver.url("/events")), ..rule };
            let tmp = tempfile::TempDir::new().unwrap();
            let sink = sink_with_one_record(&rule, tmp.path());
            assert!(wait_until(|| summary_of(&rule, tmp.path()).stall == Some(stall), Duration::from_secs(20)), "{stall:?}");
            drop(sink);
            let after = summary_of(&rule, tmp.path());
            assert_eq!((receiver.request_count(), after.undelivered), (0, 1), "{stall:?}: nothing sent, nothing lost");
            assert!(after.last_error.is_some_and(|e| e.contains(NO_SUCH_ITEM)), "{stall:?}: the error names the item");
        }
    }

    /// One pass of the drainer, on this thread, with no backoff to wait out.
    fn drain_now(rt: &RuleRuntime) {
        *rt.next_attempt.lock().unwrap() = Instant::now();
        drain_rule(rt, &NoopSink);
    }

    fn runtime_for(rule: &HookRule, outbox_dir: &Path) -> RuleRuntime {
        after_first_read(RuleRuntime::new(resolve_one_rule(0, rule, outbox_dir).unwrap()))
    }

    /// As a drainer leaves it once its first record asked for the secrets.
    fn after_first_read(rt: RuleRuntime) -> RuleRuntime {
        if rt.known_secrets().unread() {
            rt.secrets_now();
            finish_read(&rt);
            rt.secrets_now();
        }
        rt
    }

    fn enqueue(rt: &RuleRuntime) {
        append_outbox_line(&rt.rule.outbox_path, &serde_json::to_string(&record(crate::FlowAction::DispatchTool)).unwrap()).unwrap();
    }

    /// A Keychain whose answer a test sets; `None` is unreadable.
    type FakeKeychain = Arc<Mutex<Option<&'static str>>>;

    fn answer(keychain: &FakeKeychain, item: &str) -> crate::ResolvedHookSecret {
        match *keychain.lock().unwrap() {
            Some(v) => crate::ResolvedHookSecret::Ready(crate::RawHookSecret::new(v.to_string())),
            None => crate::ResolvedHookSecret::Unreadable { item: item.to_string() },
        }
    }

    fn runtime_reading(rule: &HookRule, outbox_dir: &Path, keychain: &FakeKeychain) -> RuleRuntime {
        after_first_read(runtime_at_load(rule, outbox_dir, keychain))
    }

    fn runtime_at_load(rule: &HookRule, outbox_dir: &Path, keychain: &FakeKeychain) -> RuleRuntime {
        let keychain = keychain.clone();
        let resolved = resolve_one_rule(0, rule, outbox_dir).unwrap();
        RuleRuntime::with_secret_reader(resolved, Arc::new(move |item| answer(&keychain, item)))
    }

    /// Waits for the read in flight and leaves its result for the next poll.
    fn finish_read(rt: &RuleRuntime) {
        let mut store = rt.secrets.lock().unwrap();
        let result = store.reading.take().expect("a read is in flight").recv_timeout(Duration::from_secs(30)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(result).unwrap();
        store.reading = Some(rx);
    }

    /// A pass that starts a read, its result, and the pass that takes it in.
    fn drain_through_a_read(rt: &RuleRuntime) {
        if rt.secrets.lock().unwrap().reading.is_none() {
            drain_now(rt);
        }
        finish_read(rt);
        drain_now(rt);
    }

    /// Why: #3986.
    #[test]
    #[serial_test::serial]
    fn a_waiting_rule_stays_stalled_until_its_secret_reads_then_keeps_it() {
        let signing = rule_signing_with_no_such_item();
        let header = HookRule { signing_secret_keychain_item: None, headers: keychain_header("X-Api-Key"), ..signing.clone() };
        for (rule, stall, sent) in [
            (signing, StallReason::SigningSecretUnreadable, "x-darkmux-signature"),
            (header, StallReason::HeaderUnreadable, "x-api-key"),
        ] {
            let receiver = HookReceiver::start();
            let rule = HookRule { http: Some(receiver.url("/events")), ..rule };
            let tmp = tempfile::TempDir::new().unwrap();
            let keychain = FakeKeychain::default();
            let rt = runtime_reading(&rule, tmp.path(), &keychain);
            enqueue(&rt);
            drain_now(&rt);
            assert!(rt.secrets.lock().unwrap().reading.is_none(), "the first just failed: the next waits out the backoff");
            let backoff = *rt.backoff.lock().unwrap();
            drain_through_a_read(&rt);
            assert_eq!((rt.stall(), receiver.request_count()), (Some(stall), 0), "a read that failed clears nothing");
            assert!(*rt.backoff.lock().unwrap() > backoff, "it waits longer each time");

            *keychain.lock().unwrap() = Some("k");
            drain_through_a_read(&rt);
            *keychain.lock().unwrap() = None;
            enqueue(&rt);
            drain_now(&rt);

            assert_eq!(receiver.request_count(), 2, "the second goes with the secret already read");
            assert!(receiver.headers().iter().all(|h| h.contains_key(sent)), "{:?}", receiver.headers());
            let after = summary_of(&rule, tmp.path());
            assert_eq!((after.stall, after.last_error, after.undelivered), (None, None, 0));
        }
    }

    /// Why: #3986.
    #[test]
    #[serial_test::serial]
    fn a_keychain_that_never_answers_holds_only_the_rule_that_needs_it() {
        let receiver = HookReceiver::start();
        let healthy = HookRule { http: Some(receiver.url("/healthy")), signing_secret_keychain_item: None, ..rule_signing_with_no_such_item() };
        let waiting = HookRule { http: Some(receiver.url("/waiting")), ..rule_signing_with_no_such_item() };
        let tmp = tempfile::TempDir::new().unwrap();
        let (let_go, held) = std::sync::mpsc::channel::<()>();
        let (held, reads) = (Mutex::new(held), Arc::new(AtomicU32::new(0)));
        let counted = reads.clone();
        let stuck: SecretReader = Arc::new(move |_| {
            counted.fetch_add(1, Ordering::AcqRel);
            let _ = held.lock().unwrap().recv();
            crate::ResolvedHookSecret::Ready(crate::RawHookSecret::new("k".to_string()))
        });
        let waiting = Arc::new(RuleRuntime::with_secret_reader(resolve_one_rule(0, &waiting, tmp.path()).unwrap(), stuck));
        let healthy = Arc::new(RuleRuntime::new(resolve_one_rule(1, &healthy, tmp.path()).unwrap()));
        enqueue(&waiting);
        let (first_pass, passed) = (waiting.clone(), std::sync::mpsc::channel());
        std::thread::spawn(move || {
            drain_now(&first_pass);
            drain_now(&first_pass);
            passed.0.send(())
        });
        passed.1.recv_timeout(Duration::from_secs(20)).expect("a pass returns while the read is held");

        for sent in 1..=3 {
            enqueue(&healthy);
            drain_now(&waiting);
            drain_now(&healthy);
            assert_eq!(receiver.request_count(), sent, "the healthy rule keeps sending, the waiting one sends nothing");
        }
        assert!(wait_until(|| reads.load(Ordering::Acquire) == 1, Duration::from_secs(20)));
        assert!(waiting.secrets.lock().unwrap().reading.is_some(), "the one read is still in flight");

        let_go.send(()).unwrap();
        finish_read(&waiting);
        drain_now(&waiting);
        assert_eq!((receiver.request_count(), reads.load(Ordering::Acquire)), (4, 1), "one read, then the record goes");
    }

    /// An idle rule reads nothing until it has a record to send. Why: #3986.
    #[test]
    fn a_rule_with_nothing_to_send_does_not_read_the_keychain() {
        let rule = HookRule { http: Some("http://127.0.0.1:1/events".to_string()), ..rule_signing_with_no_such_item() };
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = runtime_at_load(&rule, tmp.path(), &FakeKeychain::default());
        drain_now(&rt);
        assert!(rt.secrets.lock().unwrap().reading.is_none());
    }

    /// Why: #4022.
    #[test]
    #[serial_test::serial]
    fn the_first_record_starts_the_first_read_and_goes_out_with_what_it_finds() {
        let receiver = HookReceiver::start();
        let rule = HookRule { http: Some(receiver.url("/events")), headers: keychain_header("X-Api-Key"), ..rule_signing_with_no_such_item() };
        let tmp = tempfile::TempDir::new().unwrap();
        let keychain = FakeKeychain::default();
        *keychain.lock().unwrap() = Some("k");
        let rt = runtime_at_load(&rule, tmp.path(), &keychain);
        enqueue(&rt);
        write_cursor_write_status(&rt.rule.last_status_path, 0, Some(StallReason::SigningSecretUnreadable));
        drain_now(&rt);
        assert_eq!((rt.stall(), receiver.request_count()), (None, 0), "nothing is sent, and nothing is said to have failed");
        assert_eq!(*rt.backoff.lock().unwrap(), INITIAL_BACKOFF, "a read that runs is looked at on every poll");
        let left = summary_of(&rule, tmp.path()).stall;
        assert_eq!(left, Some(StallReason::SigningSecretUnreadable), "it cannot tell yet whether that has passed");

        finish_read(&rt);
        drain_now(&rt);
        assert!(receiver.headers()[0].contains_key("x-darkmux-signature") && receiver.headers()[0].contains_key("x-api-key"));
        let after = summary_of(&rule, tmp.path());
        assert_eq!((after.stall, after.undelivered), (None, 0));
    }

    /// What a short command waits for: not a send that failed, and not before a send has written its result. Why: #4022.
    #[test]
    #[serial_test::serial]
    fn a_first_send_runs_until_its_result_is_written_or_an_attempt_failed() {
        let keychain = FakeKeychain::default();
        *keychain.lock().unwrap() = Some("k");
        let tmp = tempfile::TempDir::new().unwrap();
        let receiver = HookReceiver::start();
        let up = HookRule { http: Some(receiver.url("/events")), ..rule_signing_with_no_such_item() };
        for rule in [up, waiting_rule_with_no_receiver()] {
            let rt = runtime_at_load(&rule, tmp.path(), &keychain);
            assert!(!rt.first_send_runs(), "nothing to send");
            enqueue(&rt);
            assert!(rt.first_send_runs());
            drain_through_a_read(&rt);
            assert!(!rt.first_send_runs(), "it was sent, or it failed");
            reset_backoff(&rt);
            write_cursor(&rt.rule.cursor_path, fs::metadata(&rt.rule.outbox_path).unwrap().len()).unwrap();
            let sending = darkmux_types::flock::try_lock_exclusive(&rt.rule.drain_lock_path).unwrap();
            assert!(rt.first_send_runs(), "the cursor has moved, the status is not written yet");
            drop(sending);
            assert!(!rt.first_send_runs());
        }
    }

    /// The receiver is down in these, so no delivery rewrites the status.
    fn waiting_rule_with_no_receiver() -> HookRule {
        HookRule { http: Some("http://127.0.0.1:1/events".to_string()), ..rule_signing_with_no_such_item() }
    }

    /// Why: #3986.
    #[test]
    fn status_drops_a_cause_that_has_passed_before_the_next_delivery_succeeds() {
        let rule = waiting_rule_with_no_receiver();
        let tmp = tempfile::TempDir::new().unwrap();
        let keychain = FakeKeychain::default();
        let rt = runtime_reading(&rule, tmp.path(), &keychain);
        *keychain.lock().unwrap() = Some("k");
        enqueue(&rt);
        drain_now(&rt);
        assert!(summary_of(&rule, tmp.path()).last_error.is_some(), "it waits first");
        drain_through_a_read(&rt);

        let after = summary_of(&rule, tmp.path());
        assert_eq!((after.stall, after.last_error, after.undelivered), (None, None, 1));
    }

    /// A restart with the secret in the environment. Why: #3986.
    #[test]
    fn a_new_process_that_can_send_clears_the_secret_stall_the_last_one_left() {
        let rule = waiting_rule_with_no_receiver();
        let tmp = tempfile::TempDir::new().unwrap();
        let before = runtime_reading(&rule, tmp.path(), &FakeKeychain::default());
        enqueue(&before);
        drain_now(&before);
        runtime_reading(&rule, tmp.path(), &FakeKeychain::default()).clear_leftover_secret_stall();
        assert_eq!(summary_of(&rule, tmp.path()).stall, Some(StallReason::SigningSecretUnreadable), "one that cannot send leaves it");

        let mut resolved = resolve_one_rule(0, &rule, tmp.path()).unwrap();
        resolved.secrets.signing = crate::ResolvedHookSecret::Ready(crate::RawHookSecret::new("k".to_string()));
        drain_now(&RuleRuntime::new(resolved));

        let after = summary_of(&rule, tmp.path());
        assert_eq!((after.stall, after.last_error, after.undelivered), (None, None, 1));
    }

    /// Why: #3986.
    #[test]
    fn a_rule_still_waiting_puts_its_stall_back_when_another_process_cleared_it() {
        let rule = waiting_rule_with_no_receiver();
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = runtime_reading(&rule, tmp.path(), &FakeKeychain::default());
        enqueue(&rt);
        drain_now(&rt);
        write_cursor_write_status(&rt.rule.last_status_path, 0, None);

        drain_through_a_read(&rt);
        let shown = summary_of(&rule, tmp.path());
        assert_eq!(shown.stall, Some(StallReason::SigningSecretUnreadable));
        assert!(shown.last_error.is_some_and(|e| e.contains(NO_SUCH_ITEM)));

        // The same answer again is not written again.
        let marked = fs::read_to_string(&rt.rule.last_status_path).unwrap() + " ";
        fs::write(&rt.rule.last_status_path, &marked).unwrap();
        drain_through_a_read(&rt);
        assert_eq!(fs::read_to_string(&rt.rule.last_status_path).unwrap(), marked);
    }

    /// Another process delivered everything, so this one waits for nothing. Why: #3986.
    #[test]
    fn a_waiting_rule_with_nothing_undelivered_writes_no_stall() {
        let rule = waiting_rule_with_no_receiver();
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = runtime_reading(&rule, tmp.path(), &FakeKeychain::default());
        enqueue(&rt);
        drain_now(&rt);
        write_cursor(&rt.rule.cursor_path, fs::metadata(&rt.rule.outbox_path).unwrap().len()).unwrap();
        write_cursor_write_status(&rt.rule.last_status_path, 0, None);

        drain_through_a_read(&rt);
        let shown = summary_of(&rule, tmp.path());
        assert_eq!((shown.stall, shown.last_error, shown.undelivered), (None, None, 0));
    }

    /// Why: #3986.
    #[test]
    fn a_rule_that_can_send_looks_again_for_a_stall_another_process_left_but_not_on_every_poll() {
        let rule = HookRule { signing_secret_keychain_item: None, ..waiting_rule_with_no_receiver() };
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = runtime_for(&rule, tmp.path());
        drain_now(&rt);
        write_cursor_write_status(&rt.rule.last_status_path, 0, Some(StallReason::SigningSecretUnreadable));
        drain_now(&rt);
        assert_eq!(summary_of(&rule, tmp.path()).stall, Some(StallReason::SigningSecretUnreadable), "not due yet");
        let mut next = rt.next_leftover_check.lock().unwrap();
        assert!(*next <= Instant::now() + Duration::from_secs(60), "due again within a minute");
        *next = Instant::now();
        drop(next);
        drain_now(&rt);
        assert_eq!(summary_of(&rule, tmp.path()).stall, None);
    }

    /// Why: #3986.
    #[test]
    #[serial_test::serial]
    fn a_secret_read_that_panics_is_tried_again() {
        let receiver = HookReceiver::start();
        let rule = HookRule { http: Some(receiver.url("/events")), ..rule_signing_with_no_such_item() };
        let tmp = tempfile::TempDir::new().unwrap();
        let reads = AtomicU32::new(0);
        let reader: SecretReader = Arc::new(move |_| {
            assert!(reads.fetch_add(1, Ordering::AcqRel) > 0, "the first read panics");
            crate::ResolvedHookSecret::Ready(crate::RawHookSecret::new("k".to_string()))
        });
        let rt = RuleRuntime::with_secret_reader(resolve_one_rule(0, &rule, tmp.path()).unwrap(), reader);
        enqueue(&rt);
        let waits_longer = || {
            drain_now(&rt);
            *rt.backoff.lock().unwrap() > INITIAL_BACKOFF
        };
        assert!(wait_until(waits_longer, Duration::from_secs(20)), "not on every poll");
        let delivered = || {
            drain_now(&rt);
            receiver.request_count() == 1
        };
        assert!(wait_until(delivered, Duration::from_secs(20)));
    }

    /// Why: #3986.
    #[test]
    fn a_stall_whose_cause_changes_shows_the_cause_it_has_now() {
        let rule = waiting_rule_with_no_receiver();
        for first in [StallReason::CursorWrite, StallReason::TransformBacklog] {
            let tmp = tempfile::TempDir::new().unwrap();
            let keychain = FakeKeychain::default();
            let rt = runtime_reading(&rule, tmp.path(), &keychain);
            // What the read will find; the first found nothing.
            *keychain.lock().unwrap() = Some("k");
            enqueue(&rt);
            rt.set_stall(Some(first));
            write_cursor_write_status(&rt.rule.last_status_path, 3, Some(first));
            drain_now(&rt);
            assert_eq!(summary_of(&rule, tmp.path()).stall, Some(StallReason::SigningSecretUnreadable), "after {first:?}");

            finish_read(&rt);
            set_force_cursor_write_failure(&rt.rule.cursor_path, true);
            drain_now(&rt);
            set_force_cursor_write_failure(&rt.rule.cursor_path, false);
            let shown = summary_of(&rule, tmp.path());
            assert_eq!((shown.stall, shown.last_error), (Some(StallReason::CursorWrite), None), "then the cursor");
            assert!(shown.cursor_write_failures > 0);
        }
    }

    /// Why: #3986.
    #[test]
    fn a_transform_backlog_that_ends_on_an_unwritable_cursor_shows_the_cursor() {
        let rule = HookRule { signing_secret_keychain_item: None, ..waiting_rule_with_no_receiver() };
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = runtime_for(&rule, tmp.path());
        let backlog = Some(StallReason::TransformBacklog);
        rt.set_stall(backlog);
        write_cursor_write_status(&rt.rule.last_status_path, 0, backlog);
        set_force_cursor_write_failure(&rt.rule.cursor_path, true);
        drain_now(&rt);
        set_force_cursor_write_failure(&rt.rule.cursor_path, false);
        assert_eq!(summary_of(&rule, tmp.path()).stall, Some(StallReason::CursorWrite));
    }

    /// Why: #3986.
    #[test]
    fn a_cursor_stall_that_clears_keeps_an_error_that_was_not_its_own() {
        let rule = HookRule { signing_secret_keychain_item: None, ..waiting_rule_with_no_receiver() };
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = runtime_for(&rule, tmp.path());
        rt.set_stall(Some(StallReason::CursorWrite));
        write_last_status(&rt, false, Some("4xx response"));
        drain_now(&rt);
        let after = summary_of(&rule, tmp.path());
        assert_eq!((after.stall, after.last_error.as_deref()), (None, Some("4xx response")));
    }

    /// Why: #3986.
    #[test]
    fn a_file_rule_never_waits_and_its_dump_shows_what_would_not_be_sent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let out = tmp.path().join("dumps");
        let rule = HookRule {
            file: Some(out.display().to_string()),
            headers: keychain_header("Authorization"),
            ..rule_signing_with_no_such_item()
        };
        let rt = runtime_for(&rule, tmp.path());
        enqueue(&rt);
        drain_now(&rt);

        let dumps: Vec<PathBuf> = fs::read_dir(&out).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!((rt.stall(), dumps.len()), (None, 1));
        let dump: serde_json::Value = serde_json::from_str(&fs::read_to_string(&dumps[0]).unwrap()).unwrap();
        for header in ["Authorization", "X-Darkmux-Signature"] {
            assert_eq!(dump["headers"][header], format!("<not sent: keychain item `{NO_SUCH_ITEM}` is unreadable>"));
        }
    }

    /// Why: #3986.
    #[test]
    #[serial_test::serial]
    fn a_rule_that_sends_no_signature_does_not_wait_for_its_secret() {
        let receiver = HookReceiver::start();
        let rule = HookRule {
            http: Some(receiver.url("/events")),
            attribution_headers: Some(false),
            ..rule_signing_with_no_such_item()
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = runtime_for(&rule, tmp.path());
        enqueue(&rt);
        drain_now(&rt);
        assert_eq!((rt.stall(), receiver.request_count()), (None, 1));
        let shown = summary_of(&rule, tmp.path());
        assert_eq!((shown.signed, shown.signature_left_out), (false, true), "nothing it sends is signed");
    }

    /// Why: #2183.
    #[test]
    fn a_secret_that_was_read_is_sent_and_shown_as_redacted() {
        let ready = |v: &str| crate::ResolvedHookSecret::Ready(crate::RawHookSecret::new(v.to_string()));
        let secrets = RuleSecrets {
            signing: ready("signing-value"),
            headers: vec![("Authorization".into(), true, ready("header-value")), ("X-Plain".into(), false, ready("plain"))],
        };
        let h = build_delivery_headers("{}", None, "d", &secrets, true);
        assert_eq!(h.extra, [("Authorization".to_string(), "header-value".to_string()), ("X-Plain".into(), "plain".into())]);
        assert_eq!(h.extra_shown, [("Authorization".to_string(), "redacted-by-darkmux".to_string()), ("X-Plain".into(), "redacted-by-darkmux".into())]);
        assert!(h.signature.as_deref().is_some_and(|s| s.starts_with("sha256=")));
        assert_eq!(h.signature_shown, h.signature);
    }

    fn header_rule(receiver: &HookReceiver) -> HookRule {
        HookRule {
            http: Some(receiver.url("/events")),
            signing_secret_keychain_item: None,
            headers: keychain_header("Authorization"),
            ..rule_signing_with_no_such_item()
        }
    }

    /// Why: #3792.
    #[test]
    #[serial_test::serial]
    fn a_secret_header_longer_than_256_characters_arrives_whole() {
        const LONG: &str = concat!("Bearer ", "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789",
            "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789",
            "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789");
        let receiver = HookReceiver::start();
        let tmp = tempfile::TempDir::new().unwrap();
        let keychain = FakeKeychain::default();
        let rt = runtime_reading(&header_rule(&receiver), tmp.path(), &keychain);
        enqueue(&rt);
        drain_now(&rt);
        *keychain.lock().unwrap() = Some(LONG);
        drain_through_a_read(&rt);
        assert_eq!(receiver.headers()[0].get("authorization").map(String::as_str), Some(LONG));

        let plain = RuleSecrets {
            signing: crate::ResolvedHookSecret::NotConfigured,
            headers: vec![("X-Plain".into(), false, crate::ResolvedHookSecret::Ready(crate::RawHookSecret::new(LONG.into())))],
        };
        assert_eq!(build_delivery_headers("{}", None, "d", &plain, true).extra[0].1.len(), 256, "a plain header is still cut");
    }

    /// Why: #3792.
    #[test]
    #[serial_test::serial]
    fn a_secret_no_header_can_carry_holds_only_its_rule_and_goes_out_once_it_is_fixed() {
        let receiver = HookReceiver::start();
        let rule = header_rule(&receiver);
        let tmp = tempfile::TempDir::new().unwrap();
        let keychain = FakeKeychain::default();
        *keychain.lock().unwrap() = Some("Bearer top\r\nX-Injected: 1");
        let rt = runtime_reading(&rule, tmp.path(), &keychain);
        enqueue(&rt);
        drain_now(&rt);
        drain_through_a_read(&rt);

        let held = summary_of(&rule, tmp.path());
        assert_eq!((held.stall, held.undelivered, receiver.request_count()), (Some(StallReason::HeaderInvalid), 1, 0));
        let error = held.last_error.unwrap();
        assert!(error.contains("`Authorization`") && error.contains(NO_SUCH_ITEM) && error.contains("line break"), "{error}");
        let status = fs::read_to_string(&rt.rule.last_status_path).unwrap();
        assert!(!status.contains("Bearer") && !status.contains("Injected"), "never the value: {status}");
        assert!(!format!("{:?}", rt.secrets.lock().unwrap().known).contains("Bearer"));

        let healthy = HookRule { headers: None, http: Some(receiver.url("/healthy")), ..rule.clone() };
        let healthy = RuleRuntime::new(resolve_one_rule(1, &healthy, tmp.path()).unwrap());
        enqueue(&healthy);
        drain_now(&healthy);
        assert_eq!(receiver.request_count(), 1, "the other rule still sends");

        *keychain.lock().unwrap() = Some("Bearer top");
        drain_through_a_read(&rt);
        assert_eq!(receiver.headers()[1].get("authorization").map(String::as_str), Some("Bearer top"));
        let after = summary_of(&rule, tmp.path());
        assert_eq!((after.stall, after.last_error, after.undelivered), (None, None, 0));
    }

    /// Why: #3792, #2135.
    #[test]
    fn a_fixed_header_drops_its_cause_before_a_delivery_and_a_signing_secret_reads_trimmed() {
        let rule = HookRule { headers: keychain_header("Authorization"), ..waiting_rule_with_no_receiver() };
        let tmp = tempfile::TempDir::new().unwrap();
        let keychain = FakeKeychain::default();
        *keychain.lock().unwrap() = Some(" k ");
        let rt = runtime_reading(&rule, tmp.path(), &keychain);
        enqueue(&rt);
        drain_now(&rt);
        drain_through_a_read(&rt);
        assert_eq!(summary_of(&rule, tmp.path()).stall, Some(StallReason::HeaderInvalid), "the signing secret is fine");
        let signing = rt.secrets.lock().unwrap().known.signing.clone();
        assert!(matches!(signing, crate::ResolvedHookSecret::Ready(s) if s.expose_for_hmac() == "k"));

        *keychain.lock().unwrap() = Some("k");
        drain_through_a_read(&rt);
        let after = summary_of(&rule, tmp.path());
        assert_eq!((after.stall, after.last_error, after.undelivered), (None, None, 1));
    }

    /// Through a stand-in `security`; a host with no Keychain cannot read the item at all. Why: #3792.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_bad_header_secret_stops_neither_its_sink_nor_the_other_rules() {
        use std::os::unix::fs::PermissionsExt;
        darkmux_types::run_in_own_process!();
        let tmp = tempfile::TempDir::new().unwrap();
        let bin = tmp.path().join("security");
        fs::write(&bin, "#!/bin/sh\necho 'password: \" Bearer top\"' >&2\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        unsafe {
            std::env::set_var("PATH", format!("{}:{path}", tmp.path().display()));
            std::env::set_var("USER", "nobody");
        }
        let bad = HookRule { signing_secret_keychain_item: None, headers: keychain_header("Authorization"), ..waiting_rule_with_no_receiver() };
        let signed = HookRule { headers: None, ..waiting_rule_with_no_receiver() };
        let rules = [bad.clone(), HookRule { headers: None, ..bad }, signed];
        let mut resolved = resolve_isolating_rules(&rules, tmp.path()).unwrap();
        assert_eq!(resolved.iter().map(|r| r.secrets.unread()).collect::<Vec<_>>(), [true, false, true], "#4022");
        for rule in &mut resolved {
            rule.secrets.read_missing(&crate::keychain_backed);
        }
        if let crate::ResolvedHookSecret::Ready(s) = &resolved[2].secrets.signing {
            assert_eq!(s.expose_for_hmac(), "Bearer top", "a signing secret is trimmed");
        }
        let (stall, why) = match crate::keychain_backed("any") {
            crate::ResolvedHookSecret::Ready(_) => (StallReason::HeaderInvalid, "starts or ends with a space"),
            _ => (StallReason::HeaderUnreadable, "is unreadable"),
        };
        let held = resolved[0].secrets.unreadable().unwrap();
        assert!(held.0 == stall && held.1.contains(why), "{held:?}");
        assert!(resolved[1].secrets.unreadable().is_none());
    }

    /// Why: #3792.
    #[test]
    fn a_dump_says_why_an_unusable_header_would_not_be_sent() {
        let secrets = RuleSecrets {
            signing: crate::ResolvedHookSecret::NotConfigured,
            headers: vec![(
                "Authorization".into(),
                true,
                crate::ResolvedHookSecret::InvalidHeader { item: "it".into(), why: "it is empty" },
            )],
        };
        let h = build_delivery_headers("{}", None, "d", &secrets, true);
        assert_eq!(h.extra, []);
        assert_eq!(h.extra_shown[0].1, "<not sent: keychain item `it` holds a value no header can carry: it is empty>");
    }

    /// Why: #3986.
    #[test]
    fn a_stall_with_no_reason_in_its_sidecar_is_the_cursors() {
        let older: LastStatus = serde_json::from_str(r#"{"ts":"t","ok":false,"cursor_write_failures":3,"stalled":true}"#).unwrap();
        assert_eq!(older.stall(), Some(StallReason::CursorWrite));
        let running: LastStatus = serde_json::from_str(r#"{"ts":"t","ok":true}"#).unwrap();
        assert_eq!(running.stall(), None);
        let newer = r#"{"ts":"t","ok":false,"error":"why","stalled":true,"stall_reason":"from_the_future"}"#;
        let newer: LastStatus = serde_json::from_str(newer).unwrap();
        assert_eq!((newer.stall(), newer.error.as_deref()), (Some(StallReason::Unknown), Some("why")));
    }

    #[test]
    // `#[serial]`: the orphan-backlog test below mutates `DARKMUX_HOOKS_JQ_TIMEOUT_MS`: #2643.
    #[serial_test::serial]
    fn wall_clock_and_output_caps_are_wired_from_config_defaults() {
        assert_eq!(darkmux_types::config_access::hooks_jq_timeout_ms(), 5_000);
        assert_eq!(darkmux_types::config_access::hooks_jq_max_output_bytes(), 1_048_576);
    }

    /// Non-terminating evaluations fill the orphan cap; the rule must warn and stall, not go silent: #2183.
    #[test]
    #[serial_test::serial]
    fn orphan_backlog_stalls_the_rule_and_warns_instead_of_going_silent() {
        let prev_timeout = std::env::var("DARKMUX_HOOKS_JQ_TIMEOUT_MS").ok();
        unsafe { std::env::set_var("DARKMUX_HOOKS_JQ_TIMEOUT_MS", "100") };
        let (_tmp, outbox_dir) = with_adapter("loops.jq", "def rec: rec; rec");
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
            http: Some("http://127.0.0.1:1/unused".to_string()),
            transform: Some("loops.jq".to_string()),
            ..Default::default()
        }];
        #[derive(Default)]
        struct CapturingSink(Mutex<Vec<FlowRecord>>);
        impl FlowSink for CapturingSink {
            fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
                self.0.lock().unwrap().push(record.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Capturing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let capture = Arc::new(CapturingSink::default());
        let report: Arc<dyn FlowSink> = capture.clone();
        let sink = HookSink::new(&rules, outbox_dir.clone(), report).unwrap();
        // The first two records pin the orphan counter at the cap; the rest return `Busy` on the same line.
        for _ in 0..5 {
            sink.write(&record(crate::FlowAction::DispatchTool)).unwrap();
        }
        assert!(
            wait_until(
                || capture
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| r.action == crate::FlowAction::HookFailed
                        && r.payload_json().get("error").and_then(|v| v.as_str())
                            .is_some_and(|e| e.contains("transform backlogged"))),
                Duration::from_secs(5)
            ),
            "expected a hook.failed naming the transform backlog"
        );
        assert!(
            wait_until(
                || summarize_configured_rules(&rules, &outbox_dir).first().is_some_and(|s| s.stall == Some(StallReason::TransformBacklog)),
                Duration::from_secs(10)
            ),
            "expected the rule to be promoted to `stalled` after repeated Busy outcomes"
        );
        // The orphan counter has not drained: those threads never stop.
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(
            sink.rules[0].orphaned_transforms.load(Ordering::Acquire),
            crate::hook_transform::MAX_ORPHANED_TRANSFORM_THREADS_PER_RULE,
            "the orphan counter must still be pinned at the cap — these threads never finish"
        );
        drop(sink);
        clear_darkmux_home();
        unsafe {
            match prev_timeout {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_JQ_TIMEOUT_MS", v),
                None => std::env::remove_var("DARKMUX_HOOKS_JQ_TIMEOUT_MS"),
            }
        }
    }
}
