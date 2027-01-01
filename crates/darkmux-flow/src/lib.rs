//! Flow observability: per-day JSONL records under `flows_dir()`, written through a `FlowSink`: #162.

mod action;
pub mod daemon_probe;
pub(crate) mod hmac_sha256;
pub use hmac_sha256::sha256_hex;
pub mod hook_transform;
pub mod hooks;
pub mod live;
pub mod payload;
pub mod presence;
pub mod presence_reconciler;
pub mod reader;
pub mod session_presence;
#[cfg(any(test, feature = "test-support"))]
pub mod test_redis;

mod bookend;
mod hub_link;
mod hub_route;
pub use hub_route::{heartbeat_rides_hub, is_prompt_phase_heartbeat, stays_off_hub, HubRelayGate, HUB_GENERATION_BEAT_INTERVAL_MS};
mod integrity;
mod schema;
mod status;

pub use action::{Bookend, Edge, FlowAction, FlowScope, Grain, HubStream, UnknownAction};
pub use payload::{OpenPayload, Payload, UnreadPayload};
pub use bookend::*;
pub use hub_link::{HubLink, SinkPolicy};
pub use integrity::*;
pub use schema::*;
pub use status::*;

use crate::integrity::{audit_record_at, schema_header_line};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};


/// Structured snapshot of a sink's identity + config for diagnostics
/// (`darkmux flow status`, `darkmux doctor` flow-sink-health). The
/// tree mirrors the sink composition: a TeeSink reports its `children`,
/// leaf sinks report empty `children`.
///
/// `config` is intentionally a flat key→string map (not a typed enum
/// per sink) so a new sink kind can be added without touching every
/// downstream consumer — the human formatter prints whatever's in
/// `config`; the JSON serializer is a pass-through.
#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SinkInfo {
    pub kind: String,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub config: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<SinkInfo>,
    /// Credential-bearing identifier that must round-trip through the
    /// in-process probe path (e.g., `RedisSink` URL) without ever
    /// leaving the process. Never serialized — `config` carries the
    /// redacted display form for any external surface (CLI JSON, daemon
    /// HTTP endpoint). See `find_redis_cfg` for the consumer side. (#216)
    #[serde(skip)]
    pub raw_url: Option<String>,
}

// Hand-written so `{:?}` never prints `raw_url` (the Redis password): #3074.
impl std::fmt::Debug for SinkInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let raw_url = self.raw_url.as_ref().map(|_| "<redacted>");
        f.debug_struct("SinkInfo")
            .field("kind", &self.kind)
            .field("config", &self.config)
            .field("children", &self.children)
            .field("raw_url", &raw_url)
            .finish()
    }
}

pub trait FlowSink: Send + Sync {
    /// Implemented, never called: callers write through [`FlowSinkWrite::write`], the one check: #2990.
    fn persist(&self, record: CheckedRecord<'_>) -> Result<()>;

    fn info(&self) -> SinkInfo;

    fn hub_link(&self) -> Option<HubLink> {
        None
    }

    fn tick(&self) {}
}

/// Only [`FlowSinkWrite::write`] makes one: #2990.
#[derive(Clone, Copy)]
pub struct CheckedRecord<'a>(&'a FlowRecord);

impl<'a> CheckedRecord<'a> {
    fn check(record: &'a FlowRecord) -> Result<Self> {
        match &record.action {
            FlowAction::Other(unknown) => {
                anyhow::bail!("refusing to write a flow record whose action `{}` is not one darkmux knows", unknown.as_str())
            }
            known if known.grain() == Some(Grain::Execution) && record.execution_id.is_none() => {
                anyhow::bail!("refusing to write a `{}` record with no execution id: it is a record of a role execution", known.as_str())
            }
            _ => Self::check_payload(record).map(|()| Self(record)),
        }
    }

    /// Why a payload is written only as its own action's type: #3000.
    fn check_payload(record: &FlowRecord) -> Result<()> {
        match &record.payload {
            None => Ok(()),
            Some(Payload::Unread(_)) => anyhow::bail!(
                "refusing to write a `{}` record with an unread payload: build it from the action's payload type",
                record.action.as_str()
            ),
            Some(payload) if payload.action() != record.action => anyhow::bail!(
                "refusing to write a `{}` record carrying a `{}` payload",
                record.action.as_str(),
                payload.action().as_str()
            ),
            Some(_) => Ok(()),
        }
    }

    pub fn get(self) -> &'a FlowRecord {
        self.0
    }
}

/// Blanket-implemented, so no sink supplies its own: #2990.
pub trait FlowSinkWrite {
    fn write(&self, record: &FlowRecord) -> Result<()>;
}

impl<S: FlowSink + ?Sized> FlowSinkWrite for S {
    fn write(&self, record: &FlowRecord) -> Result<()> {
        match CheckedRecord::check(record) {
            Ok(checked) => self.persist(checked),
            Err(refusal) => {
                report_refusal(&record.action, &refusal);
                Err(refusal)
            }
        }
    }
}

pub fn first_refusal(key: &str) -> bool {
    static SEEN: OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key.to_string())
}

/// Why a refused write is said on stderr, once per action: #3000.
fn report_refusal(action: &FlowAction, refusal: &anyhow::Error) {
    say_once(&format!("flow-write-refused:{}", action.as_str()), || {
        format!("darkmux: flow record refused ({refusal}); further refusals of `{}` are not repeated", action.as_str())
    });
}

fn say_once(key: &str, line: impl FnOnce() -> String) {
    if !first_refusal(key) {
        return;
    }
    let line = line();
    eprintln!("{line}");
    #[cfg(test)]
    LINES_SAID.with(|said| said.borrow_mut().push(line));
}

#[cfg(test)]
thread_local! {
    static LINES_SAID: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn lines_said() -> Vec<String> {
    LINES_SAID.with(|said| said.borrow().clone())
}

/// Resolves the flows dir per write, not at construction: #507.
pub struct LocalFileSink;

impl LocalFileSink {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LocalFileSink {
    fn default() -> Self {
        Self::new()
    }
}

/// The fallback tier already isolates test builds, so no branch here: #2101, #1355.
fn local_sink_dir() -> PathBuf {
    flows_dir()
}

/// Why a failed local write is said on stderr: #3650.
fn report_local_write_failure(path: &Path, err: &anyhow::Error) {
    say_once(&format!("flow-local-write-failed:{}", path.display()), || {
        format!(
            "darkmux: flow records cannot be written to {}: {err:#}. The work goes on, but its records \
             are lost until this is fixed; `darkmux doctor` checks the flows directory. Further failures \
             writing this file are not repeated.",
            path.display()
        )
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayFileAccess {
    Append,
    ReadWrite,
}

/// What is probed, and why a full disk is not: #3650.
pub fn day_file_write_problem(dir: &Path, day: &str, access: DayFileAccess) -> Option<String> {
    dir_write_problem(dir).or_else(|| existing_day_file_problem(&dir.join(format!("{day}.jsonl")), access))
}

fn dir_write_problem(dir: &Path) -> Option<String> {
    let nearest = dir.ancestors().find(|a| a.symlink_metadata().is_ok())?;
    if !nearest.exists() {
        return Some(format!("{} is a symlink to a missing target", nearest.display()));
    }
    if !nearest.is_dir() {
        return Some(format!("{} is not a directory", nearest.display()));
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let probe = nearest.join(format!(".darkmux-write-probe-{}-{nanos}", std::process::id()));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            None
        }
        Err(e) => Some(format!("cannot create a file in {}: {e}", nearest.display())),
    }
}

/// A symlink to a missing target counts as there: #3650.
fn existing_day_file_problem(file: &Path, access: DayFileAccess) -> Option<String> {
    file.symlink_metadata().ok()?;
    if !file.exists() {
        return Some(format!("{} is a symlink to a missing target", file.display()));
    }
    let mut options = fs::OpenOptions::new();
    match access {
        DayFileAccess::Append => options.append(true),
        DayFileAccess::ReadWrite => options.read(true).write(true),
    };
    options.open(file).err().map(|e| format!("cannot open {} for writing: {e}", file.display()))
}

impl FlowSink for LocalFileSink {
    // Why the dir resolves per write: #507. One `write_all` under `O_APPEND`, so concurrent
    // writers never tear a line: #667
    fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
        let dir = local_sink_dir();
        let day = day_utc_now();
        let path = dir.join(format!("{day}.jsonl"));
        record_at(record, &path).inspect_err(|e| report_local_write_failure(&path, e))
    }

    fn info(&self) -> SinkInfo {
        let mut config = std::collections::BTreeMap::new();
        config.insert("flows_dir".to_string(), local_sink_dir().display().to_string());
        SinkInfo { kind: "LocalFile".to_string(), config, children: vec![], raw_url: None }
    }
}

// AuditFileSink: a BLAKE3 chain plus flock, unix only: #163. It does not detect
// records removed from the end of a day file: #3062.

pub fn audit_dir() -> PathBuf {
    darkmux_types::config_access::audit_dir_override().unwrap_or_else(audit_dir_default)
}

/// Why derived from the darkmux root: #2359.
#[cfg(not(any(test, feature = "test-support")))]
fn audit_dir_default() -> PathBuf {
    darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser)
        .root
        .join("audit")
}

/// Test builds never default onto the real audit dir: #2359.
#[cfg(any(test, feature = "test-support"))]
fn audit_dir_default() -> PathBuf {
    let resolved = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return darkmux_types::paths::test_isolated_dir("audit");
    }
    resolved.root.join("audit")
}

/// Edit-detecting, not append-only: the chain is un-anchored: #899.
#[cfg(unix)]
pub struct AuditFileSink {
    // Why captured at construction: #507.
    dir: PathBuf,
}

#[cfg(unix)]
impl AuditFileSink {
    pub fn new() -> Self {
        Self { dir: audit_dir() }
    }

    pub fn with_dir(dir: PathBuf) -> Self {
        Self { dir }
    }
}

#[cfg(unix)]
impl Default for AuditFileSink {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
impl FlowSink for AuditFileSink {
    fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
        let day = day_utc_now();
        let path = self.dir.join(format!("{day}.jsonl"));
        audit_record_at(record, &path)
    }

    fn info(&self) -> SinkInfo {
        let mut config = std::collections::BTreeMap::new();
        config.insert("audit_dir".to_string(), self.dir.display().to_string());
        config.insert("hash".to_string(), "blake3".to_string());
        SinkInfo { kind: "AuditFile".to_string(), config, children: vec![], raw_url: None }
    }
}


/// Redacted on `Display`; raw bytes only through `expose_for_probe`: #229.
#[derive(Clone)]
pub struct RawRedisUrl(String);

// Hand-written so `{:?}` cannot leak the password: #661.
impl std::fmt::Debug for RawRedisUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RawRedisUrl({})", redact_url_creds(&self.0))
    }
}

impl RawRedisUrl {
    pub fn new(url: String) -> Self {
        Self(url)
    }

    pub fn expose_for_probe(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RawRedisUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&redact_url_creds(&self.0))
    }
}

/// Why 15 seconds: #1311, #1276.
pub const KEYCHAIN_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

const KEYCHAIN_READ_POLL: std::time::Duration = std::time::Duration::from_millis(20);

pub enum KeychainRead {
    /// Byte for byte as stored.
    Found(String),
    /// Read, but not text. Why: #4026.
    NotText,
    Absent,
    TimedOut,
    Unavailable,
}

impl KeychainRead {
    /// The outcome alone, never the value.
    fn tag(&self) -> &'static str {
        match self {
            Self::Found(_) => "found",
            Self::NotText => "not-text",
            Self::Absent => "absent",
            Self::TimedOut => "timeout",
            Self::Unavailable => "unavailable",
        }
    }
}

// Hand-written so `{:?}` cannot show the value: #4026.
impl std::fmt::Debug for KeychainRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.tag())
    }
}

/// The one read of a Keychain secret, bounded: #1311, #4026.
pub fn read_keychain_bounded(
    item: &str,
    account: Option<&str>,
    timeout: std::time::Duration,
) -> KeychainRead {
    let mut cmd = std::process::Command::new("security");
    cmd.arg("find-generic-password");
    if let Some(user) = account {
        cmd.args(["-a", user]);
    }
    // Never `-w`, whose output cannot tell a value it wrote as hex from one that is hex. Why: #4026.
    cmd.args(["-s", item, "-g"]);
    run_security_bounded(cmd, timeout)
}

/// Why the outcome is decided apart from the exit status: #1965.
fn keychain_outcome(exit_success: bool, drained: Option<Vec<u8>>) -> KeychainRead {
    if !exit_success {
        return KeychainRead::Absent;
    }
    match drained.and_then(|written| stored_value(&written)) {
        Some(value) => String::from_utf8(value).map_or(KeychainRead::NotText, KeychainRead::Found),
        None => KeychainRead::Unavailable,
    }
}

/// The value in what `security … -g` writes to stderr: `password: "<value>"`, `password: 0x<hex>  "<shown>"` for
/// one with any other byte than plain printable ASCII, or `password: ` for an empty one. Why: #4026.
fn stored_value(written: &[u8]) -> Option<Vec<u8>> {
    let shown = written.split(|b| *b == b'\n').find_map(|line| line.strip_prefix(b"password: "))?;
    if let Some(hex) = shown.strip_prefix(b"0x") {
        return bytes_of_hex(hex.split(|b| *b == b' ').next()?);
    }
    if shown.is_empty() {
        return Some(Vec::new());
    }
    shown.strip_prefix(b"\"")?.strip_suffix(b"\"").map(<[u8]>::to_vec)
}

fn bytes_of_hex(hex: &[u8]) -> Option<Vec<u8>> {
    let digit = |b: &u8| char::from(*b).to_digit(16);
    hex.chunks(2)
        .map(|pair| match pair {
            [high, low] => u8::try_from(digit(high)? * 16 + digit(low)?).ok(),
            _ => None,
        })
        .collect()
}

fn run_security_bounded(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
) -> KeychainRead {
    use std::io::Read;
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    let spawned = darkmux_types::child_registry::spawn_until_exit(&mut cmd);
    #[cfg(not(unix))]
    let spawned = cmd.spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(_) => return KeychainRead::Unavailable,
    };
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    // The value's stream, never inherited or logged; a read error is propagated, never discarded: #1311, #1965.
    let value_handle = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        if let Some(mut p) = err_pipe {
            p.read_to_end(&mut buf)?;
        }
        Ok(buf)
    });
    // The item's attributes, drained so `security` never blocks on a full pipe.
    let attributes_handle = std::thread::spawn(move || {
        if let Some(mut p) = out_pipe {
            let _ = p.read_to_end(&mut Vec::new());
        }
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let drained = value_handle.join().ok().and_then(|r| r.ok());
                let _ = attributes_handle.join();
                return keychain_outcome(status.success(), drained);
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait(); // reap — the kill must not leave a zombie
                    return KeychainRead::TimedOut;
                }
                std::thread::sleep(KEYCHAIN_READ_POLL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return KeychainRead::Unavailable;
            }
        }
    }
}

/// What a Keychain read that timed out means for its caller. Why: #3986.
#[derive(Debug, Clone, Copy)]
pub enum WithoutSecret {
    FeatureOff,
    HookSendsNothing,
}

pub fn keychain_timeout_warning(item: &str, elapsed_ms: u128, without_it: WithoutSecret) -> String {
    let then = match without_it {
        WithoutSecret::FeatureOff => {
            "Continuing WITHOUT it (this optional integration is disabled for this run). Unlock it \
             (`security unlock-keychain`) or use the env override."
        }
        WithoutSecret::HookSendsNothing => {
            "The hook rule that names it sends nothing without it, and darkmux reads it again later. Unlock it \
             (`security unlock-keychain`)."
        }
    };
    format!(
        "[darkmux] WARNING: Keychain read for `{item}` timed out after {}s \
         ({elapsed_ms}ms elapsed) — is the login keychain locked on this machine? {then} (#1311)",
        KEYCHAIN_READ_TIMEOUT.as_secs()
    )
}

/// Names the item, never the value. Why: #4026.
pub fn keychain_not_text(item: &str) -> String {
    format!("Keychain item `{item}` holds bytes that are not UTF-8 text, so it is not used: store the value again")
}

/// Surrounding whitespace is dropped, and an empty item reads as none.
fn trimmed_secret(stored: String) -> Option<String> {
    Some(stored.trim().to_string()).filter(|v| !v.is_empty())
}

/// As stored. Marks liveness before the read, warns loudly and degrades to `None` on a timeout;
/// never logs the value: #1311, #563.
#[cfg(target_os = "macos")]
fn read_optional_keychain_secret(item: &str, without_it: WithoutSecret) -> Option<String> {
    let user = std::env::var("USER").ok()?;
    let mark = |detail: &str| {
        // This crate's own tests look up items that do not exist, on threads that can outlive them. Why: #2717.
        if !cfg!(test) {
            darkmux_types::dispatch_liveness::liveness_detail(&format!("credential-read:{item}"), "flow-sink-init", detail);
        }
    };
    mark("");
    let start = std::time::Instant::now();
    let outcome = read_keychain_bounded(item, Some(&user), KEYCHAIN_READ_TIMEOUT);
    let ms = start.elapsed().as_millis();
    mark(&format!("done tier=keychain outcome={} elapsed_ms={ms}", outcome.tag()));
    match outcome {
        KeychainRead::Found(v) => Some(v),
        KeychainRead::NotText => {
            eprintln!("[darkmux] WARNING: {}", keychain_not_text(item));
            None
        }
        KeychainRead::Absent | KeychainRead::Unavailable => None,
        KeychainRead::TimedOut => {
            eprintln!("{}", keychain_timeout_warning(item, ms, without_it));
            None
        }
    }
}

/// The Homebrew wrapper's `darkmux-redis` item; non-macOS reads `None`: #661.
#[cfg(target_os = "macos")]
fn keychain_redis_password() -> Option<String> {
    static PW: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PW.get_or_init(|| read_optional_keychain_secret("darkmux-redis", WithoutSecret::FeatureOff).and_then(trimmed_secret)).clone()
}
#[cfg(not(target_os = "macos"))]
fn keychain_redis_password() -> Option<String> {
    None
}

/// Why the URL-structural characters are encoded, and `%` is not: #661.
fn encode_redis_password(pw: &str) -> String {
    let mut out = String::with_capacity(pw.len());
    for c in pw.chars() {
        match c {
            '@' => out.push_str("%40"),
            ':' => out.push_str("%3A"),
            '/' => out.push_str("%2F"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            '&' => out.push_str("%26"),
            _ => out.push(c),
        }
    }
    out
}

fn assemble_redis_url(host: &str, port: u16, db: Option<u8>, password: Option<&str>) -> String {
    let auth = match password {
        Some(pw) => format!(":{}@", encode_redis_password(pw)),
        None => String::new(),
    };
    let db_suffix = db.map(|d| format!("/{d}")).unwrap_or_default();
    format!("redis://{auth}{host}:{port}{db_suffix}")
}

/// Three tiers: env URL verbatim, then config plus Keychain password, then off: #661.
pub fn redis_url() -> Option<RawRedisUrl> {
    // Why: #2643.
    #[cfg(any(test, feature = "test-support"))]
    darkmux_types::env_audit::audit_env_read("DARKMUX_REDIS_URL");
    if let Some(url) = std::env::var("DARKMUX_REDIS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        return Some(RawRedisUrl::new(url));
    }
    if darkmux_types::config_access::redis_enabled() {
        if let Some(host) = darkmux_types::config_access::redis_host() {
            let url = assemble_redis_url(
                &host,
                darkmux_types::config_access::redis_port(),
                darkmux_types::config_access::redis_db(),
                keychain_redis_password().as_deref(),
            );
            return Some(RawRedisUrl::new(url));
        }
    }
    None
}

/// Boolean only, never the password: #661.
pub fn redis_keychain_password_present() -> bool {
    keychain_redis_password().is_some()
}

// Why the serve token lives in this crate: #881.

#[derive(Clone)]
pub struct RawServeToken(String);

impl std::fmt::Debug for RawServeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RawServeToken(***)")
    }
}
impl std::fmt::Display for RawServeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}
impl RawServeToken {
    pub fn new(token: String) -> Self {
        Self(token)
    }
    pub fn expose_for_compare(&self) -> &str {
        &self.0
    }
}

/// The `darkmux-serve-token` Keychain item; non-macOS reads `None`: #881.
#[cfg(target_os = "macos")]
fn keychain_serve_token() -> Option<String> {
    static TOK: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    TOK.get_or_init(|| read_optional_keychain_secret("darkmux-serve-token", WithoutSecret::FeatureOff).and_then(trimmed_secret)).clone()
}
#[cfg(not(target_os = "macos"))]
fn keychain_serve_token() -> Option<String> {
    None
}

/// Env token, then the gated Keychain item, then none: #881. Read auth: #2988.
pub fn serve_token() -> Option<RawServeToken> {
    // Why: #2643.
    #[cfg(any(test, feature = "test-support"))]
    darkmux_types::env_audit::audit_env_read("DARKMUX_SERVE_TOKEN");
    if let Some(tok) = std::env::var("DARKMUX_SERVE_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(RawServeToken::new(tok));
    }
    if darkmux_types::config_access::serve_token_keychain() {
        if let Some(tok) = keychain_serve_token() {
            return Some(RawServeToken::new(tok));
        }
    }
    None
}

/// Boolean only, never the token: #881.
pub fn serve_token_present() -> bool {
    serve_token().is_some()
}

// Why a rule's Keychain item is read uncached, and only once the rule has a record to send: #2135, #4022.

#[derive(Clone)]
pub struct RawHookSecret(String);

impl std::fmt::Debug for RawHookSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RawHookSecret(***)")
    }
}
impl std::fmt::Display for RawHookSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}
impl RawHookSecret {
    pub fn new(secret: String) -> Self {
        Self(secret)
    }
    pub fn expose_for_hmac(&self) -> &str {
        &self.0
    }
}

#[cfg(target_os = "macos")]
fn keychain_hook_secret(item: &str) -> Option<String> {
    read_optional_keychain_secret(item, WithoutSecret::HookSendsNothing)
}
#[cfg(not(target_os = "macos"))]
fn keychain_hook_secret(_item: &str) -> Option<String> {
    None
}

/// Not configured and unreadable are different answers, so a rule set to sign never posts unsigned. Why: #3986.
#[derive(Debug, Clone)]
pub enum ResolvedHookSecret {
    NotConfigured,
    /// Named, and not read yet. Why: #4022.
    Unread { item: String },
    Ready(RawHookSecret),
    Unreadable { item: String },
    /// Read, but no header can carry it; `why` never quotes the value. Why: #3792.
    InvalidHeader { item: String, why: &'static str },
}

impl ResolvedHookSecret {
    /// A signing secret as #2135 defined it: surrounding whitespace is dropped, and an empty one is unreadable.
    fn for_signing(self, item: &str) -> Self {
        match self {
            Self::Ready(secret) => trimmed_secret(secret.0)
                .map_or_else(|| Self::Unreadable { item: item.to_string() }, |v| Self::Ready(RawHookSecret::new(v))),
            other => other,
        }
    }

    /// Checked, never changed: a cut or rewritten credential reaches its receiver as a wrong one. Why: #3792.
    fn for_header(self, item: &str) -> Self {
        match self {
            Self::Ready(secret) => match header_value_fault(&secret.0) {
                Some(why) => Self::InvalidHeader { item: item.to_string(), why },
                None => Self::Ready(secret),
            },
            other => other,
        }
    }
}

/// Why an HTTP header cannot carry `value`: visible ASCII, with spaces and tabs only inside. Why: #3792.
fn header_value_fault(value: &str) -> Option<&'static str> {
    let edge = |c: Option<char>| matches!(c, Some(' ' | '\t'));
    if value.is_empty() {
        Some("it is empty")
    } else if value.contains(['\r', '\n']) {
        Some("it has a line break")
    } else if !value.chars().all(|c| matches!(c, ' '..='~' | '\t')) {
        Some("it has a character that is not visible ASCII")
    } else if edge(value.chars().next()) || edge(value.chars().next_back()) {
        Some("it starts or ends with a space or a tab")
    } else {
        None
    }
}

/// Env secret, then the rule's Keychain item (not read here), then not configured: #2135, #3986, #4022.
pub fn resolve_hook_signing_secret(rule_index: usize, keychain_item: Option<&str>) -> ResolvedHookSecret {
    let env_key = format!("DARKMUX_HOOK_SECRET_{rule_index}");
    // Why: #2643.
    #[cfg(any(test, feature = "test-support"))]
    darkmux_types::env_audit::audit_env_read(&env_key);
    if let Some(tok) = std::env::var(&env_key).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return ResolvedHookSecret::Ready(RawHookSecret::new(tok));
    }
    let Some(item) = keychain_item.map(str::trim).filter(|s| !s.is_empty()) else {
        return ResolvedHookSecret::NotConfigured;
    };
    ResolvedHookSecret::Unread { item: item.to_string() }
}

/// As stored: the caller takes it [`ResolvedHookSecret::for_signing`] or [`ResolvedHookSecret::for_header`].
pub(crate) fn keychain_backed(item: &str) -> ResolvedHookSecret {
    match keychain_hook_secret(item) {
        Some(secret) => ResolvedHookSecret::Ready(RawHookSecret::new(secret)),
        None => ResolvedHookSecret::Unreadable { item: item.to_string() },
    }
}

// Why header values reuse `RawHookSecret`, with `is_secret` beside it: #2183.

/// `true` for a Keychain value, which no dump may show and which is not read here: #2183, #3986, #4022.
pub fn resolve_hook_header_secret(v: &darkmux_types::config::HeaderValue) -> (bool, ResolvedHookSecret) {
    match v {
        darkmux_types::config::HeaderValue::Literal(s) => {
            (false, ResolvedHookSecret::Ready(RawHookSecret::new(s.clone())))
        }
        darkmux_types::config::HeaderValue::Keychain { keychain_item } => {
            (true, ResolvedHookSecret::Unread { item: keychain_item.clone() })
        }
    }
}

/// Ephemeral by design (MAXLEN drops old records), never the audit substrate: #162, #163.
pub struct RedisSink {
    client: redis::Client,
    url: RawRedisUrl,
    stream: String,
    max_len: Option<usize>,
    /// Kept apart from `stream` so samples never evict work records: #2101.
    telemetry_stream: String,
    telemetry_max_len: Option<usize>,
    /// Why: #388.
    consecutive_failures: AtomicU32,
    /// Why a tripped sink skips writes silently: #388.
    disabled: AtomicBool,
    policy: SinkPolicy,
    probe_backoff: hub_link::ProbeBackoff,
    /// Why one connection, dropped on any error: #3073.
    conn: std::sync::Mutex<Option<redis::Connection>>,
    /// Why: #3075.
    backfill_gate: std::sync::Mutex<()>,
    backfill_dir: Option<PathBuf>,
    link: std::sync::Mutex<hub_link::LinkState>,
    watermark: hub_link::OutageWatermark,
    watermark_read: AtomicBool,
    watermark_seen: std::sync::Mutex<Option<(std::time::SystemTime, u64)>>,
}

/// Why 3: #388.
const REDIS_DISABLE_THRESHOLD: u32 = 3;

const LATE_FIELD: &str = "late";

const BACKFILL_PIPELINE_CHUNK: usize = 500;

/// Why 500ms: #278.
pub const REDIS_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Why 1s, and why "bounded" means bounded against silence only: #1570, #2227, #2243.
/// A new call site is unbounded until it applies this; grep `get_connection`: #2227.
pub const REDIS_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);

/// Why: #278. It never touches `DARKMUX_AUDIT_DIR`: #463.
// Why `test-support` too: #463.
#[cfg(any(test, feature = "test-support"))]
pub fn isolate_test_env_once() {
    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        // The config tier is already empty in test builds; only the env tier needs this: #811.
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            // Why `DARKMUX_AUDIT_DIR` is left alone: #463.
        }
    });
}

/// Why a thread and `timeout * 2`: #278. Why `pub`: #2243.
pub fn open_redis_connection_bounded(
    client: &redis::Client,
    timeout: std::time::Duration,
) -> Result<redis::Connection> {
    let client_clone = client.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("redis-connect-bounded".to_string())
        .spawn(move || {
            let result = client_clone.get_connection_with_timeout(timeout);
            // A thread wedged on a half-open peer leaks until its socket gives up: #278.
            let _ = tx.send(result);
        })
        .map_err(|e| anyhow::anyhow!("spawning redis-connect thread: {e}"))?;
    match rx.recv_timeout(timeout * 2) {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(e)) => Err(anyhow::anyhow!("redis connect failed: {e}")),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(anyhow::anyhow!(
            "redis connect exceeded {}ms wall-clock budget — peer may be \
             reachable at TCP but silent at Redis handshake",
            (timeout * 2).as_millis()
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(anyhow::anyhow!(
            "redis-connect background thread panicked or exited without sending result"
        )),
    }
}

/// Why the write path needs a response deadline: #2227; why `pub`: #2243. It overwrites
/// the read deadline with 1s, so never use it on a blocking read (`XREADGROUP BLOCK`): #2243.
pub fn bound_redis_response(conn: &redis::Connection) {
    let _ = conn.set_read_timeout(Some(REDIS_RESPONSE_TIMEOUT));
    let _ = conn.set_write_timeout(Some(REDIS_RESPONSE_TIMEOUT));
}

/// Longer than the tests' ~3s ceilings, or they pass with the deadline removed: #2227.
#[cfg(test)]
pub(crate) const SILENT_PEER_HOLD: std::time::Duration =
    std::time::Duration::from_millis(REDIS_RESPONSE_TIMEOUT.as_millis() as u64 * 5);

#[cfg(any(test, feature = "test-support"))]
pub fn spawn_acking_redis_peer() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().unwrap().port();
    let accept_log = std::sync::Arc::clone(&log);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let log = std::sync::Arc::clone(&accept_log);
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let _ = stream.write_all(b"+OK\r\n+OK\r\n");
                let _ = stream.flush();
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = [0u8; 8192];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            log.lock().unwrap_or_else(|e| e.into_inner()).push(String::from_utf8_lossy(&buf[..n]).into_owned());
                            if stream.write_all(b"+OK\r\n").and_then(|_| stream.flush()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    (port, log)
}

/// Why a fixture port, not a dropped `bind(0)`: #3125.
#[cfg(any(test, feature = "test-support"))]
pub fn refused_redis_port() -> u16 {
    darkmux_types::test_ports::fixture_port()
}

#[cfg(test)]
mod refused_redis_port_tests {
    use darkmux_types::test_ports::{reserve, FIXTURE_PORT_RANGE};

    #[test]
    fn the_refused_port_cannot_be_handed_to_another_listener() {
        let port = super::refused_redis_port();
        assert!(FIXTURE_PORT_RANGE.contains(&port), "{port} is an ephemeral port another bind(0) can be given");
        assert!(reserve(port).is_none(), "{port} is not reserved, so another test process can be handed it");
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err(), "something answers on {port}");
    }
}

/// Completes the handshake, then answers nothing, so tests reach the command phase: #2227.
/// The listener stays bound for the binary's life: #2227.
#[cfg(test)]
pub(crate) fn spawn_silent_redis_peer(max_connections: usize) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(max_connections) {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                use std::io::Write;
                // Two `+OK` for the two `CLIENT SETINFO` redis-rs 0.27 sends: #2227.
                let _ = stream.write_all(b"+OK\r\n+OK\r\n");
                let _ = stream.flush();
                std::thread::sleep(SILENT_PEER_HOLD);
                drop(stream);
            });
        }
    });
    // A settling margin only; `bind` already listens: #2227.
    std::thread::sleep(std::time::Duration::from_millis(50));
    port
}

/// Why the connect must succeed first: #2227.
#[cfg(test)]
pub(crate) fn assert_silent_peer_reaches_command_phase(port: u16) {
    let client = redis::Client::open(format!("redis://127.0.0.1:{port}").as_str())
        .expect("open client against the fake peer");
    let mut conn = open_redis_connection_bounded(&client, REDIS_CONNECT_TIMEOUT).expect(
        "the fake peer must COMPLETE redis-rs's connection-setup pipeline — if \
         the connect fails, every wall-clock assertion in the caller is passing \
         vacuously against the CONNECT phase (#278's territory) rather than the \
         command phase #2227 is about",
    );
    bound_redis_response(&conn);
    let res: redis::RedisResult<String> = redis::cmd("PING").query(&mut conn);
    assert!(
        res.is_err(),
        "the fake peer answered a command; it must go silent after the \
         handshake or the caller is not exercising a command-phase stall"
    );
}

/// A lab run's records stay on this machine and reach no hook: #3074, contract 3.
pub fn is_lab_session(session_id: Option<&str>) -> bool {
    session_id
        .and_then(|wire| darkmux_types::session_id::SessionId::parse(wire).ok())
        .is_some_and(|s| s.run_id().kind() == darkmux_types::session_id::RunIdKind::Lab)
}

#[derive(Debug)]
enum Delivery {
    Sent,
    /// The sink disabled itself while the writer waited: #3075.
    Skipped,
}

struct BackfillPlan {
    lines: Vec<String>,
    marked: Option<hub_link::Marked>,
}

/// A poisoned lock is taken: it guards a connection slot or a gate: #3075.
fn lock_unless_busy<T>(lock: &std::sync::Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    match lock.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

fn is_dead_connection(err: &anyhow::Error) -> bool {
    err.downcast_ref::<redis::RedisError>().is_some_and(|e| e.is_io_error() && !e.is_timeout())
}

impl RedisSink {
    pub fn new(url: &str, stream: &str, max_len: Option<usize>) -> Result<Self> {
        let url = RawRedisUrl::new(url.to_string());
        let client = redis::Client::open(url.expose_for_probe()).with_context(|| {
            format!("opening Redis connection to {url}")
        })?;
        Ok(Self {
            client,
            url,
            stream: stream.to_string(),
            max_len,
            telemetry_stream: format!("{stream}{}", darkmux_types::config_access::REDIS_TELEMETRY_STREAM_SUFFIX),
            telemetry_max_len: max_len,
            consecutive_failures: AtomicU32::new(0),
            disabled: AtomicBool::new(false),
            policy: SinkPolicy::OneShot,
            probe_backoff: hub_link::ProbeBackoff::default(),
            conn: std::sync::Mutex::new(None),
            backfill_gate: std::sync::Mutex::new(()),
            backfill_dir: None,
            link: std::sync::Mutex::new(hub_link::LinkState::new()),
            watermark: hub_link::OutageWatermark::new(hub_link::default_watermark_path()),
            watermark_read: AtomicBool::new(false),
            watermark_seen: std::sync::Mutex::new(None),
        })
    }

    /// Why apart from the work stream: #2101.
    pub fn with_telemetry(mut self, stream: &str, max_len: Option<usize>) -> Self {
        self.telemetry_stream = stream.to_string();
        self.telemetry_max_len = max_len;
        self
    }

    pub fn with_policy(mut self, policy: SinkPolicy) -> Self {
        self.policy = policy;
        self
    }

    #[cfg(test)]
    fn with_test_recovery(mut self, dir: PathBuf, min: std::time::Duration, max: std::time::Duration) -> Self {
        self.watermark = hub_link::OutageWatermark::new(dir.join("hub-outage.json"));
        self.backfill_dir = Some(dir);
        self.probe_backoff = hub_link::ProbeBackoff { min, max };
        self
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Acquire)
    }

    fn link_state(&self) -> std::sync::MutexGuard<'_, hub_link::LinkState> {
        self.link.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn mark_outage(&self, record_ts: &str) {
        if let Err(e) = self.watermark.record(record_ts) {
            eprintln!("flow::RedisSink: could not persist the hub outage watermark: {e:#}");
        }
    }

    /// Marked even over an earlier mark, which a running backfill may be about to clear. Work only, as a
    /// backfill sends. Why: #3736.
    fn leave_to_backfill(&self, record: &FlowRecord, hub_stream: HubStream) {
        if hub_stream == HubStream::Work {
            self.mark_outage(&record.ts);
        }
    }

    /// Why: #388.
    fn note_failure(&self, err: &anyhow::Error, record_ts: &str) -> bool {
        self.note_failure_of(err, record_ts, "write")
    }

    fn note_failure_of(&self, err: &anyhow::Error, record_ts: &str, what: &str) -> bool {
        let n = self.consecutive_failures.fetch_add(1, Ordering::AcqRel) + 1;
        self.mark_outage(record_ts);
        let mut link = self.link_state();
        link.record_failure(record_ts, err.root_cause().to_string());
        let flipped = n >= REDIS_DISABLE_THRESHOLD && !self.disabled.swap(true, Ordering::AcqRel);
        if flipped {
            let outlook = match self.policy {
                SinkPolicy::OneShot => "disabling Redis flow sink for this process",
                SinkPolicy::LongLived => "disabling Redis flow sink until the peer answers again",
            };
            eprintln!(
                "flow::RedisSink: {} unreachable after {n} consecutive failures \
                 (last: {what}: {err:#}); {outlook}. LocalFileSink is unaffected.",
                self.url
            );
        }
        let probing = self.policy == SinkPolicy::LongLived && self.is_disabled();
        if probing && (flipped || link.probe_due(std::time::Instant::now())) {
            link.schedule_probe(std::time::Instant::now(), self.probe_backoff);
        }
        flipped
    }

    fn note_success(&self) {
        self.consecutive_failures.store(0, Ordering::Release);
        self.link_state().record_success();
        if self.disabled.swap(false, Ordering::AcqRel) {
            eprintln!("flow::RedisSink: {} answered again; Redis flow sink re-enabled.", self.url);
        }
    }

    fn should_attempt(&self) -> bool {
        if !self.is_disabled() {
            return true;
        }
        match self.policy {
            SinkPolicy::OneShot => false,
            SinkPolicy::LongLived => self.link_state().probe_due(std::time::Instant::now()),
        }
    }

    /// Bounded by `REDIS_CONNECT_TIMEOUT`: #278.
    pub fn connect(&self) -> Result<redis::Connection> {
        let conn = open_redis_connection_bounded(&self.client, REDIS_CONNECT_TIMEOUT)
            .with_context(|| format!("connecting to Redis at {}", self.url))?;
        // Commands are bounded too, so a diagnostic caller cannot hang on a silent peer: #2227.
        bound_redis_response(&conn);
        Ok(conn)
    }

    pub fn url(&self) -> &str { self.url.expose_for_probe() }
    pub fn stream(&self) -> &str { &self.stream }
    pub fn max_len(&self) -> Option<usize> { self.max_len }
    pub fn telemetry_stream(&self) -> &str { &self.telemetry_stream }
    pub fn telemetry_max_len(&self) -> Option<usize> { self.telemetry_max_len }
}

impl FlowSink for RedisSink {
    fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
        // Which records ride the hub: #2101, #3210; a lab run's stay local: #3074. One rule: `hub_route`.
        let Some(hub_stream) = crate::hub_route::hub_stream_of_record(record) else {
            return Ok(());
        };
        // Not due: skipped, and still Ok, never masking the local sink's result: #388.
        let delivery = if self.should_attempt() { self.deliver(record, hub_stream) } else { Ok(Delivery::Skipped) };
        match delivery {
            Ok(Delivery::Sent) => self.note_success(),
            // The hub was not asked (#3075), so the daemon's backfill owes it the record: #3736.
            Ok(Delivery::Skipped) => self.leave_to_backfill(record, hub_stream),
            // Swallowed: Redis is coordination, not the durable record: #388.
            Err(e) => {
                self.note_failure(&e, &record.ts);
            }
        }
        Ok(())
    }

    fn info(&self) -> SinkInfo {
        self.sink_info()
    }

    fn hub_link(&self) -> Option<HubLink> {
        Some(self.link_state().link())
    }

    fn tick(&self) {
        self.catch_up_watermark();
    }
}

impl RedisSink {
    fn deliver(&self, record: &FlowRecord, hub_stream: HubStream) -> Result<Delivery> {
        let payload = serde_json::to_string(record)
            .context("serializing FlowRecord for Redis")?;
        if self.policy == SinkPolicy::LongLived {
            self.run_backfill(&payload, false)?;
        }
        // Why a busy connection is not queued behind: #3075.
        let Some(mut slot) = lock_unless_busy(&self.conn) else {
            self.xadd_once(&mut self.open_bounded()?, hub_stream, &payload)?;
            return Ok(Delivery::Sent);
        };
        if !self.should_attempt() {
            return Ok(Delivery::Skipped);
        }
        self.xadd_on_cached(&mut slot, hub_stream, &payload)?;
        Ok(Delivery::Sent)
    }

    fn open_bounded(&self) -> Result<redis::Connection> {
        let conn = open_redis_connection_bounded(&self.client, REDIS_CONNECT_TIMEOUT)
            .context("getting Redis connection")?;
        bound_redis_response(&conn);
        Ok(conn)
    }

    /// Why one cached connection: #3073. A closed reused one is retried once, a timeout never: #3075.
    fn xadd_on_cached(&self, slot: &mut Option<redis::Connection>, hub_stream: HubStream, payload: &str) -> Result<()> {
        let cached = slot.take();
        let reused = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.open_bounded()?,
        };
        let mut out = self.xadd_once(&mut conn, hub_stream, payload);
        if reused && out.as_ref().err().is_some_and(is_dead_connection) {
            conn = self.open_bounded()?;
            out = self.xadd_once(&mut conn, hub_stream, payload);
        }
        if out.is_ok() {
            *slot = Some(conn);
        }
        out
    }

    fn xadd_once(&self, conn: &mut redis::Connection, hub_stream: HubStream, payload: &str) -> Result<()> {
        self.xadd(hub_stream, payload, false)
            .query::<String>(conn)
            .with_context(|| format!("XADD to Redis stream `{}`", self.stream_for(hub_stream).0))?;
        Ok(())
    }

    /// Re-sends only when the watermark file changed since the last tick: #3062.
    fn catch_up_watermark(&self) {
        if self.policy != SinkPolicy::LongLived || self.is_disabled() {
            return;
        }
        let sig = self.watermark.signature();
        {
            let mut seen = self.watermark_seen.lock().unwrap_or_else(|p| p.into_inner());
            if *seen == sig {
                return;
            }
            *seen = sig;
        }
        if self.watermark.load().is_none() {
            return;
        }
        let result = self.run_backfill("", true);
        if let Err(e) = result {
            self.note_failure_of(&e, &schema::ts_utc_now(), "backfill");
        }
    }

    fn stream_for(&self, hub_stream: HubStream) -> (&str, Option<usize>) {
        match hub_stream {
            HubStream::Work => (&self.stream, self.max_len),
            HubStream::Telemetry => (&self.telemetry_stream, self.telemetry_max_len),
        }
    }

    /// Why two fields, and `late=1` on a backfilled entry: #3023.
    fn xadd(&self, hub_stream: HubStream, payload: &str, late: bool) -> redis::Cmd {
        let (stream, max_len) = self.stream_for(hub_stream);
        let mut cmd = redis::cmd("XADD");
        cmd.arg(stream);
        if let Some(n) = max_len {
            cmd.arg("MAXLEN").arg("~").arg(n);
        }
        cmd.arg("*"); // auto-generated ID
        cmd.arg("schema").arg(FLOW_SCHEMA_VERSION);
        cmd.arg("record").arg(payload);
        if late {
            cmd.arg(LATE_FIELD).arg("1");
        }
        cmd
    }

    /// Why its own connection, one backfill at a time: #3075.
    fn run_backfill(&self, payload: &str, check_file: bool) -> Result<()> {
        let Some(_running) = lock_unless_busy(&self.backfill_gate) else {
            return Ok(());
        };
        let Some(plan) = self.plan_backfill(payload, check_file) else {
            return Ok(());
        };
        if !plan.lines.is_empty() {
            self.send_backfill(&mut self.open_bounded()?, &plan.lines)?;
        }
        if let Some(m) = plan.marked {
            if let Err(e) = self.watermark.clear_if(m.seq) {
                eprintln!("flow::RedisSink: could not clear the hub outage watermark: {e:#}");
            }
        }
        Ok(())
    }

    /// Starts at the earlier of this process's outage and the persisted watermark; at-least-once,
    /// readers de-duplicate by record identity: #3075.
    fn plan_backfill(&self, payload: &str, check_file: bool) -> Option<BackfillPlan> {
        let own = self.link_state().outage_since().map(str::to_string);
        let first = !self.watermark_read.swap(true, Ordering::AcqRel);
        let marked = if own.is_some() || first || check_file { self.watermark.load() } else { None };
        let since = own.into_iter().chain(marked.as_ref().map(|m| m.since.clone())).min()?;
        let skip = reader::parse_value(payload).map(|v| flow_record_identity(&v)).unwrap_or_default();
        let dir = self.backfill_dir.clone().unwrap_or_else(local_sink_dir);
        let uid = darkmux_hardware::machine_uid();
        let lines = hub_link::Backfill {
            dir: &dir,
            now_secs: current_epoch_secs(),
            since: &since,
            own_uid: uid,
            skip_identity: &skip,
            cap: self.max_len,
        }
        .lines();
        Some(BackfillPlan { lines, marked })
    }

    fn send_backfill(&self, conn: &mut redis::Connection, lines: &[String]) -> Result<()> {
        for chunk in lines.chunks(BACKFILL_PIPELINE_CHUNK) {
            let mut pipe = redis::pipe();
            for line in chunk {
                pipe.add_command(self.xadd(HubStream::Work, line, true)).ignore();
            }
            pipe.query::<()>(conn)
                .with_context(|| format!("backfilling {} record(s) to Redis stream `{}`", lines.len(), self.stream))?;
        }
        Ok(())
    }

    fn sink_info(&self) -> SinkInfo {
        let mut config = std::collections::BTreeMap::new();
        // The displayed URL is redacted; the raw one rides skip-serialized `raw_url`: #216.
        config.insert("url".to_string(), self.url.to_string());
        config.insert("stream".to_string(), self.stream.clone());
        config.insert(
            "max_len".to_string(),
            self.max_len.map(|n| n.to_string()).unwrap_or_else(|| "unbounded".to_string()),
        );
        config.insert("telemetry_stream".to_string(), self.telemetry_stream.clone());
        config.insert(
            "telemetry_max_len".to_string(),
            self.telemetry_max_len.map(|n| n.to_string()).unwrap_or_else(|| "unbounded".to_string()),
        );
        // Why the self-disable is reported: #2227.
        config.insert("disabled".to_string(), self.is_disabled().to_string());
        config.insert("policy".to_string(), self.policy.as_str().to_string());
        SinkInfo {
            kind: "Redis".to_string(),
            config,
            children: vec![],
            raw_url: Some(self.url.expose_for_probe().to_string()),
        }
    }
}


/// Why an audit failure must be detectable: #877.
pub(crate) const AUDIT_SINK_KIND: &str = "AuditFile";
/// A different path from the audit dir, so likely still writable: #877.
pub(crate) const LOCAL_SINK_KIND: &str = "LocalFile";

pub(crate) struct TeeSink {
    sinks: Vec<Arc<dyn FlowSink>>,
}

impl TeeSink {
    pub fn new(sinks: Vec<Arc<dyn FlowSink>>) -> Self {
        Self { sinks }
    }

    /// Why a breadcrumb: a dropped audit record leaves the chain verifying clean: #877.
    fn emit_audit_failure_breadcrumb(&self, dropped: &FlowRecord, err_msg: &str) {
        let Some(local) = self.sinks.iter().find(|s| s.info().kind == LOCAL_SINK_KIND) else {
            return;
        };
        let mut bc = dropped.clone();
        bc.level = crate::schema::Level::Error;
        bc.category = crate::schema::Category::Audit;
        bc.action = crate::FlowAction::AuditWriteFailed;
        bc.prev_hash = None;
        bc.hash = None;
        bc.payload = Some(Payload::AuditWriteFailed(payload::AuditWriteFailedPayload {
            dropped_action: dropped.action.as_str().to_string(),
            dropped_session_id: dropped.session_id.clone(),
            error: err_msg.to_string(),
        }));
        if let Err(e) = local.write(&bc) {
            say_once("flow-tee-breadcrumb-failed", || {
                format!(
                    "flow::TeeSink: audit-failure breadcrumb ALSO failed to write to the \
                     local sink: {e:#} (original audit-write failure is unrecorded durably; \
                     further failures are not repeated)"
                )
            });
        }
    }
}

impl FlowSink for TeeSink {
    fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
        // Every child is attempted; the first error returns, the rest go to stderr: #162.
        let mut first_err: Option<anyhow::Error> = None;
        let mut audit_err: Option<String> = None;
        for (i, sink) in self.sinks.iter().enumerate() {
            if let Err(e) = sink.write(record) {
                // Once per child per process: a full disk fails every record.
                say_once(&format!("flow-tee-child-failed:{i}"), || {
                    format!("flow::TeeSink: sink #{i} write failed: {e:#} (further failures of this sink are not repeated)")
                });
                if sink.info().kind == AUDIT_SINK_KIND {
                    audit_err = Some(format!("{e:#}"));
                }
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        // After every sink, so the record reached the others first: #877.
        if let Some(err_msg) = audit_err {
            self.emit_audit_failure_breadcrumb(record, &err_msg);
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn info(&self) -> SinkInfo {
        SinkInfo {
            kind: "Tee".to_string(),
            config: std::collections::BTreeMap::new(),
            children: self.sinks.iter().map(|s| s.info()).collect(),
            raw_url: None,
        }
    }

    fn tick(&self) {
        self.sinks.iter().for_each(|s| s.tick());
    }

    fn hub_link(&self) -> Option<HubLink> {
        self.sinks.iter().find_map(|s| s.hub_link())
    }
}


/// The Redis sink as `config_access` resolves it; a `0` cap is unbounded: #2101.
fn redis_sink_from_config(url: &str) -> Result<RedisSink> {
    use darkmux_types::config_access as c;
    let cap = |n: usize| (n != 0).then_some(n);
    Ok(RedisSink::new(url, &c::redis_stream(), cap(c::redis_maxlen()))?
        .with_policy(sink_policy())
        .with_telemetry(&c::redis_telemetry_stream(), cap(c::redis_telemetry_maxlen())))
}

/// Why a test build writes audit only under an OS temp root: #2730.
fn audit_dir_allowed_here(dir: &std::path::Path) -> bool {
    if !cfg!(any(test, feature = "test-support")) {
        return true;
    }
    let allowed = under_a_temp_root(dir);
    if !allowed {
        eprintln!("flow: test build: audit sink off, {} is outside every temp root (#2730)", dir.display());
    }
    allowed
}

fn under_a_temp_root(dir: &std::path::Path) -> bool {
    let tmp = std::env::temp_dir();
    let mut roots = vec![std::fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone()), tmp];
    roots.extend(["/tmp", "/private/tmp", "/var/folders", "/private/var/folders"].map(std::path::PathBuf::from));
    roots.iter().any(|root| dir.starts_with(root))
}

fn audit_layer_enabled() -> bool {
    darkmux_types::config_access::audit_enabled() && audit_dir_allowed_here(&audit_dir())
}

fn build_default_sink() -> Arc<dyn FlowSink> {
    let mut sinks: Vec<Arc<dyn FlowSink>> = Vec::new();

    // Audit first, then local, then Redis: #162, #163. A config-only `audit.enabled` counts: #875.
    let audit_enabled = audit_layer_enabled();
    if audit_enabled {
        #[cfg(unix)]
        {
            let path = audit_dir().display().to_string();
            darkmux_types::diag_eprintln!("flow: AuditFileSink enabled: audit_dir={path} (hash-chained, flock-serialized)");
            sinks.push(Arc::new(AuditFileSink::new()));
        }
        #[cfg(not(unix))]
        {
            eprintln!(
                "flow: DARKMUX_AUDIT_DIR set, but AuditFileSink is POSIX-only — skipping on this platform. \
                 Casual + Redis sinks remain active."
            );
        }
    }

    sinks.push(Arc::new(LocalFileSink::new()));

    if let Some(raw_url) = redis_url() {
        // Why: #875.
        let sink = redis_sink_from_config(raw_url.expose_for_probe());
        match sink {
            Ok(redis_sink) => {
                let (stream, max_len) = (redis_sink.stream().to_string(), redis_sink.max_len());
                let (telemetry_stream, telemetry_max_len) = (redis_sink.telemetry_stream().to_string(), redis_sink.telemetry_max_len());
                // The URL is deliberately not printed (host:port is a leak vector): #1955.
                darkmux_types::diag_eprintln!(
                    "flow: Redis sink enabled: stream={stream} \
                     max_len={max_len:?} telemetry_stream={telemetry_stream} \
                     telemetry_max_len={telemetry_max_len:?} (composed via TeeSink)"
                );
                sinks.push(Arc::new(redis_sink));
            }
            Err(e) => {
                eprintln!(
                    "flow: Redis sink construction failed ({e:#}); continuing without it. \
                     Other sinks intact."
                );
            }
        }
    }

    // Why hooks are composed after Redis, against the sinks so far: #2093.
    if darkmux_types::config_access::hooks_enabled() {
        let rules = darkmux_types::config_access::hooks_rules();
        let outbox_dir = darkmux_types::config_access::hooks_outbox_dir();
        let report_sink: Arc<dyn FlowSink> = if sinks.len() == 1 {
            sinks[0].clone()
        } else {
            Arc::new(TeeSink::new(sinks.clone()))
        };
        match hooks::HookSink::new(&rules, outbox_dir, report_sink) {
            Ok(hook_sink) => {
                darkmux_types::diag_eprintln!(
                    "flow: Hooks sink enabled: {} rule(s), outbox={}",
                    rules.len(),
                    hook_sink.outbox_dir().display()
                );
                sinks.push(Arc::new(hook_sink));
            }
            Err(e) => {
                eprintln!(
                    "flow: Hooks sink construction failed ({e:#}); continuing without it. \
                     Other sinks intact."
                );
            }
        }
    }

    if sinks.len() == 1 {
        sinks.into_iter().next().unwrap()
    } else {
        Arc::new(TeeSink::new(sinks))
    }
}

/// Test builds scrub `DARKMUX_REDIS_URL` before the singleton freezes: #278, #1355.
fn default_sink() -> Arc<dyn FlowSink> {
    #[cfg(any(test, feature = "test-support"))]
    isolate_test_env_once();

    static SINK: OnceLock<Arc<dyn FlowSink>> = OnceLock::new();
    SINK.get_or_init(build_default_sink).clone()
}

static SINK_POLICY: OnceLock<SinkPolicy> = OnceLock::new();

/// Reading it freezes it, so it is read exactly when the singleton is built: #3023.
fn sink_policy() -> SinkPolicy {
    *SINK_POLICY.get_or_init(|| SinkPolicy::OneShot)
}

pub fn set_sink_policy(policy: SinkPolicy) -> Result<()> {
    match SINK_POLICY.set(policy) {
        Ok(()) => Ok(()),
        Err(_) if sink_policy() == policy => Ok(()),
        Err(_) => anyhow::bail!(
            "the flow sink was already built as {}; set the policy before the first flow record",
            sink_policy().as_str()
        ),
    }
}

/// On its own thread, so a slow hub cannot delay the reconciler: #3062.
pub fn spawn_hub_catch_up_thread() -> Option<std::thread::JoinHandle<()>> {
    redis_url()?;
    Some(hub_link::spawn_tick_thread(
        default_sink(),
        std::time::Duration::from_secs(presence_reconciler::RECONCILE_INTERVAL_SECS),
        Arc::new(AtomicBool::new(false)),
    ))
}

pub fn hub_link() -> Option<HubLink> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(link) = hub_link_override().clone() {
        return Some(link);
    }
    default_sink().hub_link()
}

#[cfg(any(test, feature = "test-support"))]
fn hub_link_override() -> std::sync::MutexGuard<'static, Option<HubLink>> {
    static OVERRIDE: std::sync::Mutex<Option<HubLink>> = std::sync::Mutex::new(None);
    OVERRIDE.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_hub_link_for_tests(link: Option<HubLink>) {
    *hub_link_override() = link;
}

/// One definition, or a merge double-counts this machine's work: #3023.
pub fn flow_record_identity(r: &serde_json::Value) -> String {
    let f = |k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    [
        f("ts"),
        f("machine_uid"),
        f("session_id"),
        f("action"),
        f("source"),
        f("handle"),
        f("level"),
        f("stage"),
        r.get("payload").map(|p| p.to_string()).unwrap_or_default(),
    ]
    .join("\u{1f}")
}

pub(crate) fn default_sink_info() -> SinkInfo {
    default_sink().info()
}

pub fn record_via(sink: &dyn FlowSink, record: &FlowRecord) -> Result<()> {
    sink.write(record)
}

/// `machine_id` fills only when the caller left it `None`: #167.
pub fn record(record: FlowRecord) -> Result<()> {
    record_to(default_sink().as_ref(), record)
}

/// Why split from `record()`: #507.
pub(crate) fn record_to(sink: &dyn FlowSink, record: FlowRecord) -> Result<()> {
    let mut rec = record;
    if rec.machine_id.is_none() {
        rec.machine_id = resolve_machine_id();
    }
    if rec.machine_uid.is_none() {
        // Why: #640.
        rec.machine_uid = darkmux_hardware::machine_uid().map(str::to_string);
    }
    sink.write(&rec)
}

/// The creator appends the header and its record in one write, then `sync_all`. A racing writer's record can
/// land first, so the header is not always line 1. Why: #66, #3735.
pub(crate) fn record_at(record: &FlowRecord, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating flows dir {}", parent.display()))?;
        }
    }

    // Shared so both sinks write byte-identical headers (audit's seed hash): #163.
    let header_line = schema_header_line()?;
    let record_line = serde_json::to_string(record)?;

    // Owner-only on the create that wins the race; an existing 0o644 file is not chmod'ed: #2451.
    // Appending, so it never writes over a racing writer's record: #3735.
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new().create_new(true).append(true).mode(0o600).open(path)
    };
    #[cfg(not(unix))]
    let opened = fs::OpenOptions::new().create_new(true).append(true).open(path);
    match opened {
        Ok(mut file) => {
            file.write_all(format!("{header_line}\n{record_line}\n").as_bytes())
                .with_context(|| format!("writing initial flow log {}", path.display()))?;
            file.sync_all()
                .with_context(|| format!("syncing flow log {}", path.display()))?;
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let mut file = fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening flow log for append {}", path.display()))?;
            // One `write_all`, not `writeln!`, so concurrent appenders never fuse lines: #667.
            file.write_all(format!("{}{record_line}\n", line_start(&file)).as_bytes())
                .with_context(|| format!("appending to flow log {}", path.display()))?;
            file.sync_all()
                .with_context(|| format!("syncing flow log {}", path.display()))?;
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("creating flow log {}", path.display())),
    }
}

/// A newline when the file ends in a torn line, so the next record is not lost with it. Two writers may both add one;
/// readers skip a blank line. Why: #3988.
fn line_start(mut file: &fs::File) -> &'static str {
    use std::io::{Read, Seek, SeekFrom};
    let mut last = [0u8];
    let read = file.seek(SeekFrom::End(-1)).and_then(|_| file.read_exact(&mut last));
    if read.is_ok() && last != *b"\n" { "\n" } else { "" }
}

#[cfg(test)]
mod hub_link_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::env;
    use tempfile::TempDir;

    use crate::schema::{epoch_to_hhmmss, epoch_to_yyyymmdd};

    // Why: #1311, #563.
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// Asserts the decision, since a mid-read I/O failure cannot be reproduced: #1965.
    #[test]
    fn a_failed_stdout_read_is_never_reported_as_a_found_secret() {
        let out = super::keychain_outcome(true, None);
        assert!(
            !matches!(out, KeychainRead::Found(_)),
            "a partial read must not present as a complete secret, got {out:?}"
        );
        assert!(matches!(out, KeychainRead::Unavailable), "got {out:?}");
    }

    #[test]
    fn a_timed_out_read_says_what_its_own_caller_does_without_the_secret() {
        let off = super::keychain_timeout_warning("i", 15_010, super::WithoutSecret::FeatureOff);
        assert_eq!(
            off,
            "[darkmux] WARNING: Keychain read for `i` timed out after 15s (15010ms elapsed) — is the login keychain \
             locked on this machine? Continuing WITHOUT it (this optional integration is disabled for this run). \
             Unlock it (`security unlock-keychain`) or use the env override. (#1311)"
        );
        let hook = super::keychain_timeout_warning("i", 15_010, super::WithoutSecret::HookSendsNothing);
        assert!(hook.contains("sends nothing without it, and darkmux reads it again later"), "{hook}");
        assert!(!hook.contains("Continuing WITHOUT") && !hook.contains("disabled for this run"), "{hook}");
    }

    #[test]
    fn a_panicked_drain_thread_is_also_not_a_found_secret() {
        assert!(matches!(
            super::keychain_outcome(true, None),
            KeychainRead::Unavailable
        ));
    }

    /// Why: #3735.
    #[test]
    fn concurrent_first_writes_to_new_day_file_never_lose_or_corrupt_records() {
        let dir = TempDir::new().unwrap();
        for round in 0..40 {
            let path = dir.path().join(format!("day-{round}.jsonl"));
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let p = path.clone();
                    let b = barrier.clone();
                    std::thread::spawn(move || {
                        let run = darkmux_types::session_id::RunId::standalone(format!("s-{round}-{i}")).unwrap();
                        let session = darkmux_types::session_id::SessionId::adhoc(run, "coder", "n");
                        let rec = FlowRecord::for_session(
                            &session,
                            Level::Info,
                            Category::Work,
                            Stage::Dispatch,
                            FlowAction::DispatchStart,
                            format!("worker-{i}"),
                        );
                        b.wait();
                        record_at(&rec, &p).unwrap();
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            let content = fs::read_to_string(&path).unwrap();
            let mut seen = std::collections::BTreeSet::new();
            for line in content.lines() {
                let v: Value = serde_json::from_str(line)
                    .unwrap_or_else(|e| panic!("round {round} had unparseable line `{line}`: {e}"));
                if let Some(w) = v.get("handle").and_then(|x| x.as_str()) {
                    seen.insert(w.to_string());
                }
            }
            assert_eq!(seen.len(), 8, "round {round} lost record(s): {seen:?}\n{content}");
        }
    }

    /// Why: #3792.
    #[test]
    fn a_header_secret_is_refused_for_what_a_header_cannot_carry_and_never_changed() {
        let ready = |v: &str| ResolvedHookSecret::Ready(RawHookSecret::new(v.to_string()));
        for good in ["Bearer a.b-c_d~!", "Basic\tdXNlcg==", "x"] {
            assert!(matches!(ready(good).for_header("i"), ResolvedHookSecret::Ready(s) if s.expose_for_hmac() == good), "{good:?}");
        }
        for (bad, says) in [
            ("", "empty"),
            ("a\nb", "line break"),
            ("a\r", "line break"),
            ("a\0b", "not visible ASCII"),
            ("a\u{7f}", "not visible ASCII"),
            ("caf\u{e9}", "not visible ASCII"),
            (" a", "space or a tab"),
            ("a\t", "space or a tab"),
        ] {
            let got = ready(bad).for_header("i");
            assert!(matches!(&got, ResolvedHookSecret::InvalidHeader { item, why } if item == "i" && why.contains(says)), "{bad:?}: {got:?}");
        }
        assert!(matches!(ResolvedHookSecret::NotConfigured.for_header("i"), ResolvedHookSecret::NotConfigured));
    }

    /// Why: #2135.
    #[test]
    fn a_signing_secret_still_loses_its_surrounding_whitespace() {
        let ready = |v: &str| ResolvedHookSecret::Ready(RawHookSecret::new(v.to_string()));
        assert!(matches!(ready(" k\n").for_signing("i"), ResolvedHookSecret::Ready(s) if s.expose_for_hmac() == "k"));
        assert!(matches!(ready(" \n").for_signing("i"), ResolvedHookSecret::Unreadable { item } if item == "i"));
    }

    /// A file where the folder should be, so the case holds for root too. Why: #3987.
    #[test]
    #[serial_test::serial]
    fn integrity_check_all_errs_unless_the_audit_dir_is_absent() {
        let dir = TempDir::new().unwrap();
        let not_a_dir = dir.path().join("audit");
        fs::write(&not_a_dir, "x").unwrap();
        let prev = env::var("DARKMUX_AUDIT_DIR").ok();
        let walk = |at: &Path| {
            unsafe { env::set_var("DARKMUX_AUDIT_DIR", at) };
            integrity_check_all()
        };
        let absent = walk(&dir.path().join("does-not-exist"));
        let unreadable = walk(&not_a_dir);
        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_AUDIT_DIR", v),
                None => env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
        assert!(absent.unwrap().is_empty(), "no folder yet: nothing to check");
        let why = format!("{:#}", unreadable.unwrap_err());
        assert!(why.contains(&not_a_dir.display().to_string()), "{why}");
    }

    /// Why: #3987.
    #[test]
    fn an_audit_folder_entry_that_cannot_be_read_fails_the_walk() {
        let dir = Path::new("/a");
        let day = |n: &str| Ok(dir.join(n));
        let read = crate::integrity::audit_files_in(dir, [day("2.jsonl"), day("1.jsonl"), day("1.jsonl.torn-9")].into_iter());
        assert_eq!(read.unwrap(), [dir.join("1.jsonl"), dir.join("2.jsonl")]);
        let gone = std::io::Error::other("the volume went away");
        let why = format!("{:#}", crate::integrity::audit_files_in(dir, [day("1.jsonl"), Err(gone)].into_iter()).unwrap_err());
        assert!(why.contains("/a") && why.contains("the volume went away"), "{why}");
    }

    #[test]
    fn a_clean_read_still_yields_the_secret() {
        match super::keychain_outcome(true, Some(b"password: \"super-secret-value\"\n".to_vec())) {
            KeychainRead::Found(v) => assert_eq!(v, "super-secret-value"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    /// As `security` writes them, recorded from a throwaway keychain file. Why: #4026.
    #[test]
    fn a_value_written_as_hex_is_decoded_and_one_that_is_hex_is_not() {
        let read = |written: &[u8]| super::keychain_outcome(true, Some([b"a warning\n", written, b"\n"].concat()));
        for (written, value) in [
            (r#"password: "42656172657220636166c3a9""#, "42656172657220636166c3a9"),
            (r#"password: 0x42656172657220636166C3A9  "Bearer caf\303\251""#, "Bearer caf\u{e9}"),
            (r#"password: "0x4265""#, "0x4265"),
            (r#"password: 0x610A62  "a\012b""#, "a\nb"),
            ("password: ", ""),
        ] {
            assert!(matches!(read(written.as_bytes()), KeychainRead::Found(v) if v == value), "{written}");
        }
        assert!(matches!(read(br#"password: 0xFFFE61  "\377\376a""#), KeychainRead::NotText));
        for unknown in ["password: 0x4", "password: 0xZZ", "password: \"open", "secret: \"v\""] {
            assert!(matches!(read(unknown.as_bytes()), KeychainRead::Unavailable), "{unknown}");
        }
        assert_eq!(format!("{:?}", read(br#"password: "v""#)), "found");
    }

    #[test]
    fn a_nonzero_exit_is_absent_regardless_of_what_was_read() {
        // Absent must stay Absent: callers treat it apart from Unavailable: #1965.
        assert!(matches!(
            super::keychain_outcome(false, None),
            KeychainRead::Absent
        ));
        assert!(matches!(
            super::keychain_outcome(false, Some(b"noise".to_vec())),
            KeychainRead::Absent
        ));
    }

    #[test]
    fn run_security_bounded_times_out_on_a_hung_read() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let start = Instant::now();
        let outcome = run_security_bounded(cmd, Duration::from_millis(300));
        assert!(matches!(outcome, KeychainRead::TimedOut), "got {outcome:?}");
        assert!(start.elapsed() < Duration::from_secs(5), "did not fail fast: {:?}", start.elapsed());
    }

    #[test]
    fn run_security_bounded_returns_the_value_from_stderr_on_success() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo 'password: \"an attribute\"'; echo 'password: \"super-secret-value\"' >&2"]);
        match run_security_bounded(cmd, Duration::from_secs(5)) {
            KeychainRead::Found(v) => assert_eq!(v, "super-secret-value"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn run_security_bounded_reports_absent_on_nonzero_exit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 1"]);
        assert!(matches!(run_security_bounded(cmd, Duration::from_secs(5)), KeychainRead::Absent));
    }

    #[test]
    fn run_security_bounded_reports_unavailable_when_binary_missing() {
        let cmd = Command::new("darkmux-no-such-binary-xyz");
        assert!(matches!(
            run_security_bounded(cmd, Duration::from_secs(5)),
            KeychainRead::Unavailable
        ));
    }


    #[test]
    fn an_unknown_action_is_refused_on_write_and_a_known_one_is_not() {
        struct Counting(std::sync::atomic::AtomicUsize);
        impl FlowSink for Counting {
            fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Counting".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let sink = Counting(Default::default());
        let mut unknown = minimal_record();
        unknown.action = FlowAction::from_wire("future.thing");
        assert!(record_via(&sink, &unknown).is_err());
        assert!(record_to(&sink, unknown).is_err());
        let mut retired = minimal_record();
        // flow-action-guard:allow — a retired action the sink must refuse
        retired.action = FlowAction::from_wire("telemetry.process");
        assert!(matches!(retired.action, FlowAction::Other(_)));
        assert!(record_via(&sink, &retired).is_err());
        assert!(record_to(&sink, retired).is_err());
        assert_eq!(sink.0.load(std::sync::atomic::Ordering::Relaxed), 0, "no sink saw the unknown or retired action");
        assert!(record_via(&sink, &minimal_record()).is_ok());
        assert_eq!(sink.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn a_refused_record_is_reported_once_per_action() {
        struct Never;
        impl FlowSink for Never {
            fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
                panic!("a refused record reached a sink")
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Never".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let unread = |action: FlowAction| {
            let mut r = minimal_record();
            r.payload = Some(Payload::settle(&action, serde_json::json!({"items": "not a number"})));
            r.action = action;
            r
        };
        let grow = unread(FlowAction::MissionGrow);
        assert!(record_via(&Never, &grow).is_err());
        assert!(record_via(&Never, &grow).is_err());
        let said = crate::lines_said();
        assert_eq!(said.len(), 1, "once per action: {said:?}");
        assert!(said[0].contains("mission.grow") && said[0].contains("unread payload"), "{said:?}");

        assert!(record_via(&Never, &unread(FlowAction::HookFired)).is_err());
        let said = crate::lines_said();
        assert_eq!(said.len(), 2, "another action is said again: {said:?}");
        assert!(said[1].contains("hook.fired"), "{said:?}");
    }

    #[serial_test::serial]
    #[test]
    fn a_local_write_failure_is_said_once_naming_the_file_and_the_os_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let blocker = tmp.path().join("a-regular-file");
        std::fs::write(&blocker, "").unwrap();
        let flows = blocker.join("flows");
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", &flows) };
        let sink = LocalFileSink::new();
        let first = sink.write(&minimal_record());
        let second = sink.write(&minimal_record());
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        assert!(first.is_err() && second.is_err(), "the failure is still returned to the caller");
        let file = flows.join(format!("{}.jsonl", day_utc_now())).display().to_string();
        let said = crate::lines_said();
        let about: Vec<&String> = said.iter().filter(|l| l.contains(&file)).collect();
        assert_eq!(about.len(), 1, "said once, naming the day file: {said:?}");
        assert!(about[0].contains("os error"), "the OS error is named: {about:?}");
    }

    fn day_file_write_problem_today(dir: &std::path::Path) -> Option<String> {
        day_file_write_problem(dir, "2026-11-17", DayFileAccess::Append)
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_fails_a_day_file_its_sink_cannot_open() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("2026-11-17.jsonl");
        std::fs::write(&file, "kept\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        let problem = day_file_write_problem(tmp.path(), "2026-11-17", DayFileAccess::Append).expect("a read-only day file cannot take an append");
        assert!(problem.contains(&file.display().to_string()) && problem.contains("os error"), "{problem}");
        assert_eq!(day_file_write_problem(tmp.path(), "2026-11-18", DayFileAccess::Append), None, "another day's file is not today's");

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).unwrap();
        assert_eq!(day_file_write_problem(tmp.path(), "2026-11-17", DayFileAccess::Append), None, "append needs no read");
        let audit = day_file_write_problem(tmp.path(), "2026-11-17", DayFileAccess::ReadWrite).expect("the audit sink reads its tail");
        assert!(audit.contains(&file.display().to_string()), "{audit}");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept\n", "the probe never writes to the day file");
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_fails_a_dangling_day_file_link() {
        let tmp = tempfile::TempDir::new().unwrap();
        let link = tmp.path().join("2026-11-17.jsonl");
        std::os::unix::fs::symlink(tmp.path().join("gone.jsonl"), &link).unwrap();
        for access in [DayFileAccess::Append, DayFileAccess::ReadWrite] {
            let problem = day_file_write_problem(tmp.path(), "2026-11-17", access).expect("a dangling day-file link is not writable");
            assert!(problem.contains(&link.display().to_string()) && problem.contains("missing target"), "{problem}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_fails_a_dangling_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let link = tmp.path().join("flows");
        std::os::unix::fs::symlink(tmp.path().join("gone"), &link).unwrap();
        for dir in [link.clone(), link.join("nested")] {
            let problem = day_file_write_problem_today(&dir).expect("a dangling link is not writable");
            assert!(problem.contains(&link.display().to_string()) && problem.contains("missing target"), "{problem}");
        }
    }

    #[test]
    fn the_flows_dir_probe_names_what_blocks_a_write() {
        let tmp = tempfile::TempDir::new().unwrap();
        let blocker = tmp.path().join("a-regular-file");
        std::fs::write(&blocker, "").unwrap();
        let problem = day_file_write_problem_today(&blocker.join("flows")).expect("a dir under a regular file is not writable");
        assert!(problem.contains(&blocker.display().to_string()) && problem.contains("not a directory"), "{problem}");
        assert_eq!(day_file_write_problem_today(&blocker), Some(format!("{} is not a directory", blocker.display())));

        let existing = tmp.path().join("flows");
        std::fs::create_dir(&existing).unwrap();
        assert_eq!(day_file_write_problem_today(&existing), None);
        assert_eq!(std::fs::read_dir(&existing).unwrap().count(), 0, "the probe leaves nothing behind");
        assert_eq!(day_file_write_problem_today(&tmp.path().join("not-yet").join("flows")), None, "created on the first write");
        assert!(!tmp.path().join("not-yet").exists(), "the probe creates no directory");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let read_only = tmp.path().join("read-only");
            std::fs::create_dir(&read_only).unwrap();
            std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o500)).unwrap();
            let problem = day_file_write_problem_today(&read_only);
            std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o700)).unwrap();
            let problem = problem.expect("a read-only dir is not writable");
            assert!(problem.contains(&read_only.display().to_string()) && problem.contains("os error"), "{problem}");
        }
    }

    #[test]
    fn a_tee_says_a_failing_child_once() {
        struct Failing;
        impl FlowSink for Failing {
            fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
                Err(anyhow::anyhow!("no space left on device (test)"))
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Failing".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        let tee = TeeSink::new(vec![Arc::new(Failing), Arc::new(Failing)]);
        for _ in 0..3 {
            assert!(tee.write(&minimal_record()).is_err());
        }
        let said: Vec<String> = crate::lines_said().into_iter().filter(|l| l.contains("no space left")).collect();
        assert_eq!(said.len(), 2, "once per failing child: {said:?}");
    }

    /// Why: #2954.
    #[test]
    fn the_retired_pause_resume_and_added_actions_read_but_cannot_be_written() {
        struct Never;
        impl FlowSink for Never {
            fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
                panic!("a retired action reached a sink");
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: "Never".into(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        // flow-action-guard:allow-start — the retired spellings are this test's input
        // drift-guard:allow mission pause — the retired spelling is this test's input
        // drift-guard:allow mission resume — same
        for wire in ["mission.pause", "mission pause", "mission.resume", "mission resume", "phase.added", "phase added", "sprint added"] {
            assert!(!FlowAction::KNOWN_WIRE.contains(&wire), "{wire} is still a current action");
            let mut r = minimal_record();
            r.action = FlowAction::from_wire(wire);
            assert!(matches!(r.action, FlowAction::Other(_)), "{wire} must read as unknown");
            assert!(record_via(&Never, &r).is_err(), "{wire}");
            assert!(record_to(&Never, r).is_err(), "{wire}");
        }
        // flow-action-guard:allow-end
    }

    fn minimal_record() -> FlowRecord {
        FlowRecord {
            ts: "2025-01-15T12:34:56Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Dispatch,
            action: crate::FlowAction::OperatorNote,
            handle: "t".to_string(),
            phase_id: None,
            session_id: None,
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
        }
    }

    const TS: &str = "2025-01-15T12:34:56Z";

    fn unreachable_sink() -> RedisSink {
        // A port with no listener now, so a developer's real Redis is never dialed.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        RedisSink::new(&format!("redis://127.0.0.1:{port}"), "darkmux:test", None).unwrap()
    }

    #[test]
    fn redis_sink_disables_after_threshold_consecutive_failures() {
        let sink = unreachable_sink();
        let e = anyhow::anyhow!("synthetic connect failure");
        assert!(!sink.note_failure(&e, TS));
        assert!(!sink.is_disabled());
        assert!(!sink.note_failure(&e, TS));
        assert!(!sink.is_disabled());
        assert!(sink.note_failure(&e, TS), "3rd failure should flip to disabled");
        assert!(sink.is_disabled());
        assert!(!sink.note_failure(&e, TS));
    }

    /// Why: #2101, #3210.
    #[test]
    fn a_heartbeat_is_not_xadded_but_a_tool_record_is() {
        let record = |action: FlowAction| {
            let mut r = minimal_record();
            r.action = action;
            r.execution_id = Some(darkmux_types::execution_id::ExecutionId::mint());
            r.session_id = Some("sess-2101".to_string());
            r
        };
        let beat = unreachable_sink();
        for _ in 0..3 {
            let r = record(FlowAction::DispatchTurnHeartbeat);
            let checked = CheckedRecord::check(&r).expect("a heartbeat is a valid record");
            beat.persist(checked).unwrap();
        }
        assert!(!beat.is_disabled(), "skipped heartbeats must never attempt (or fail against) the hub");

        let tool = unreachable_sink();
        for _ in 0..3 {
            let r = record(FlowAction::DispatchTool);
            let checked = CheckedRecord::check(&r).expect("a tool record is valid");
            tool.persist(checked).unwrap();
        }
        assert!(tool.is_disabled(), "a tool record is attempted, and 3 failures trip the sink");
        assert_eq!(FlowAction::DispatchTurnHeartbeat.hub_stream(), None);
        assert_eq!(FlowAction::MachineTelemetry.hub_stream(), Some(HubStream::Telemetry));
        assert_eq!(FlowAction::DispatchTool.hub_stream(), Some(HubStream::Work));
    }

    /// Why: #2101.
    #[test]
    #[serial_test::serial]
    fn the_configured_telemetry_cap_is_the_one_applied() {
        let vars = ["DARKMUX_REDIS_STREAM", "DARKMUX_REDIS_MAXLEN", "DARKMUX_REDIS_TELEMETRY_MAXLEN"];
        unsafe {
            std::env::set_var("DARKMUX_REDIS_STREAM", "t:flow");
            std::env::set_var("DARKMUX_REDIS_MAXLEN", "111");
            std::env::set_var("DARKMUX_REDIS_TELEMETRY_MAXLEN", "222");
        }
        let sink = redis_sink_from_config("redis://127.0.0.1:1").unwrap();
        unsafe { std::env::set_var("DARKMUX_REDIS_TELEMETRY_MAXLEN", "0") };
        let unbounded = redis_sink_from_config("redis://127.0.0.1:1").unwrap();
        for v in vars {
            unsafe { std::env::remove_var(v) };
        }
        assert_eq!((sink.stream(), sink.max_len()), ("t:flow", Some(111)));
        assert_eq!((sink.telemetry_stream(), sink.telemetry_max_len()), ("t:flow:telemetry", Some(222)));
        assert_eq!(unbounded.telemetry_max_len(), None, "0 is unbounded");
    }

    #[test]
    fn redis_sink_success_resets_failure_streak() {
        let sink = unreachable_sink();
        let e = anyhow::anyhow!("x");
        sink.note_failure(&e, TS);
        sink.note_failure(&e, TS);
        sink.note_success(); // a single success clears the streak
        sink.note_failure(&e, TS);
        sink.note_failure(&e, TS);
        assert!(!sink.is_disabled(), "2 failures after a reset must not disable");
        assert!(sink.note_failure(&e, TS), "3 consecutive post-reset failures disable");
        assert!(sink.is_disabled());
    }

    #[test]
    fn one_shot_sink_disable_is_permanent_for_process() {
        let sink = unreachable_sink();
        let e = anyhow::anyhow!("x");
        sink.note_failure(&e, TS);
        sink.note_failure(&e, TS);
        assert!(sink.note_failure(&e, TS));
        assert!(sink.is_disabled());
        assert!(!sink.should_attempt(), "a OneShot sink never probes again");
        assert!(!sink.note_failure(&e, TS), "no re-flip / re-log after disable");
        assert!(sink.is_disabled());
    }

    #[test]
    fn long_lived_sink_disables_then_probes_and_a_success_re_enables() {
        let sink = unreachable_sink().with_policy(SinkPolicy::LongLived);
        let e = anyhow::anyhow!("x");
        sink.note_failure(&e, TS);
        sink.note_failure(&e, TS);
        assert!(sink.note_failure(&e, TS));
        assert!(sink.is_disabled());
        assert!(!sink.should_attempt(), "the first probe waits out the minimum backoff");
        sink.link_state().schedule_probe(
            std::time::Instant::now() - std::time::Duration::from_secs(3600),
            hub_link::ProbeBackoff::default(),
        );
        assert!(sink.should_attempt(), "a LongLived sink probes once the interval has elapsed");
        sink.note_success();
        assert!(!sink.is_disabled(), "a success re-enables a LongLived sink");
        assert_eq!(sink.hub_link(), Some(HubLink::Connected));
    }

    #[test]
    fn redis_sink_disabled_write_is_a_fast_noop() {
        let sink = unreachable_sink();
        let e = anyhow::anyhow!("x");
        sink.note_failure(&e, TS);
        sink.note_failure(&e, TS);
        sink.note_failure(&e, TS);
        assert!(sink.is_disabled());
        // No ~500ms connect timeout proves no connection was tried.
        let start = std::time::Instant::now();
        assert!(sink.write(&minimal_record()).is_ok());
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "disabled write must skip the connection attempt, not pay the timeout"
        );
    }

    #[serial_test::serial]
    #[test]
    fn creates_file_with_schema_header_on_first_record() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2025-01-15.jsonl");

        let record = FlowRecord {
            ts: "2025-01-15T12:34:56Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Dispatch,
            action: crate::FlowAction::OperatorNote,
            handle: "test-1".to_string(),
            phase_id: None,
            session_id: None,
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
        };

        record_at(&record, &path).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 lines: header + record");

        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["_type"], "schema");

        let second: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["level"], "info");
    }

    #[serial_test::serial]
    #[test]
    fn appends_to_existing_file_without_re_emitting_header() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2025-01-15.jsonl");

        let r = |handle: &str| FlowRecord {
            ts: "2025-01-15T12:34:56Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Dispatch,
            action: crate::FlowAction::OperatorNote,
            handle: handle.to_string(),
            phase_id: None,
            session_id: None,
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
        };

        record_at(&r("first"), &path).unwrap();
        record_at(&r("second"), &path).unwrap();
        record_at(&r("third"), &path).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 4, "expected 4 lines: header + 3 records");

        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["_type"], "schema");

        for line in &lines[1..] {
            let line: Value = serde_json::from_str(line).unwrap();
            assert!(
                line.get("_type").is_none(),
                "record line should not contain _type"
            );
        }
    }

    /// Why: #3988.
    #[test]
    fn a_record_after_a_torn_tail_starts_its_own_line() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2025-01-15.jsonl");
        let note = |handle: &str| {
            reader::parse_record(&format!(
                r#"{{"ts":"2025-01-15T12:34:56Z","level":"info","category":"work","tier":"operator","stage":"dispatch","action":"operator.note","handle":"{handle}"}}"#
            ))
            .unwrap()
        };
        record_at(&note("first"), &path).unwrap();
        record_at(&note("second"), &path).unwrap();
        let healthy = fs::read(&path).unwrap();
        assert!(!healthy.windows(2).any(|w| w == b"\n\n"), "a whole file gets no blank line");

        fs::write(&path, [healthy.as_slice(), b"{\"handle\":\"caf\xc3"].concat()).unwrap();
        record_at(&note("third"), &path).unwrap();
        record_at(&note("fourth"), &path).unwrap();
        let handles: Vec<String> =
            reader::day_file_records(&path).iter().filter_map(|r| Some(r.get("handle")?.as_str()?.to_string())).collect();
        assert_eq!(handles, ["first", "second", "third", "fourth"]);
    }

    /// Why one `write_all`: #667. Not `#[serial]`: it drives concurrency against one
    /// file it owns.
    #[test]
    fn concurrent_appends_never_tear_lines() {
        use std::collections::HashSet;
        use std::thread;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2025-01-15.jsonl");
        let threads = 8;
        let per_thread = 40;

        // Pre-created, so every thread takes the append path.
        record_at(&minimal_record(), &path).unwrap();

        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let path = path.clone();
                thread::spawn(move || {
                    for i in 0..per_thread {
                        let mut rec = minimal_record();
                        rec.handle = format!("thr{t}-rec{i}");
                        record_at(&rec, &path).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let contents = fs::read_to_string(&path).unwrap();
        let mut markers = HashSet::new();
        // A writer that sees another's append half done adds a blank line, which every reader skips. Why: #3988.
        for (n, line) in contents.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
            let v: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("torn line {n}: {e}: {line:?}"));
            if let Some(a) = v["handle"].as_str() {
                markers.insert(a.to_string());
            }
        }
        for t in 0..threads {
            for i in 0..per_thread {
                assert!(markers.contains(&format!("thr{t}-rec{i}")), "missing thr{t}-rec{i}");
            }
        }
    }

    #[test]
    fn record_serializes_with_expected_shape() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2025-01-15.jsonl");

        let record = FlowRecord {
            ts: "2025-06-01T08:00:00Z".to_string(),
            level: Level::Warn,
            category: Category::Audit,
            tier: Tier::Darkmux,
            stage: Stage::Review,
            action: crate::FlowAction::OperatorNote,
            handle: "handle-42".to_string(),
            phase_id: Some("sp-100".to_string()),
            session_id: Some("sess-abc".to_string()),
            execution_id: None,
            source: Some(FlowSource::Detector),
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: None,
            machine_uid: None,
            prev_hash: None,
            hash: None,
            payload: None,
        };

        record_at(&record, &path).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        let rec_line = lines[1];

        let parsed: Value = serde_json::from_str(rec_line).unwrap();

        assert_eq!(parsed["ts"], "2025-06-01T08:00:00Z");
        assert_eq!(parsed["level"], "warn");
        assert_eq!(parsed["category"], "audit");
        assert_eq!(parsed["tier"], "darkmux");
        assert_eq!(parsed["stage"], "review");
        assert_eq!(parsed["action"], "operator.note");
        assert_eq!(parsed["handle"], "handle-42");

        let phase_id = parsed.get("phase_id").expect("expected phase_id");
        assert_eq!(phase_id, "sp-100");

        let session_id = parsed.get("session_id").expect("expected session_id");
        assert_eq!(session_id, "sess-abc");

        let source = parsed.get("source").expect("expected source");
        assert_eq!(source, "detector");

        let roundtrip: FlowRecord = serde_json::from_str(rec_line).unwrap();
        assert_eq!(roundtrip.action, crate::FlowAction::OperatorNote);
        assert_eq!(roundtrip.handle, "handle-42");
    }

    #[serial_test::serial]
    #[test]
    fn record_at_uses_explicit_path() {
        let tmp = TempDir::new().unwrap();

        let prev = env::var("DARKMUX_FLOWS_DIR").ok();

        record_at(
            &FlowRecord {
                ts: "2025-03-21T14:00:00Z".to_string(),
                level: Level::Trace,
                category: Category::Review,
                tier: Tier::Frontier,
                stage: Stage::Scope,
                action: crate::FlowAction::OperatorNote,
                handle: "ex-path-1".to_string(),
                phase_id: None,
                session_id: None,
                execution_id: None,
                source: Some(FlowSource::Manual),
                model: None,
                reasoning: None,
                mission_id: None,
                machine_id: None,
                machine_uid: None,
                prev_hash: None,
                hash: None,
                payload: None,
            },
            &tmp.path().join("custom.jsonl"),
        )
        .unwrap();

        match prev {
            Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
            None => env::remove_var("DARKMUX_FLOWS_DIR"),
        }

        let contents = fs::read_to_string(tmp.path().join("custom.jsonl")).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2); // header + record

        let parsed: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(parsed["action"], "operator.note");
    }

    #[serial_test::serial]
    #[test]
    fn optional_fields_omit_when_none() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2025-01-01.jsonl");

        let record = FlowRecord {
            ts: "2025-01-01T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Ship,
            action: crate::FlowAction::OperatorNote,
            handle: "ship-1".to_string(),
            phase_id: None,
            session_id: None,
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
        };

        record_at(&record, &path).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        let rec_line = lines[1];

        let parsed: Value = serde_json::from_str(rec_line).unwrap();

        assert!(parsed.get("phase_id").is_none());
        assert!(parsed.get("session_id").is_none());
        assert!(parsed.get("source").is_none());

        assert!(parsed.get("ts").is_some());
        assert!(parsed.get("level").is_some());
        assert!(parsed.get("action").is_some());
    }

    #[serial_test::serial]
    #[test]
    fn flows_dir_respects_env_override() {
        isolate_test_env_once();
        let tmp = TempDir::new().unwrap();

        // SAFETY: serialized via `#[serial_test::serial]` on every test that
        // mutates this env var. Outside that lock, `set_var` is unsafe in
        // 2024 edition (race with other readers); serial-tests serializes it.
        let prev = env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { env::set_var("DARKMUX_FLOWS_DIR", tmp.path()); }

        let rec = FlowRecord {
            ts: "2025-04-10T10:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Review,
            action: crate::FlowAction::OperatorNote,
            handle: "ev-1".to_string(),
            phase_id: None,
            session_id: None,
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
        };

        // The day key is taken before `record()`, for a midnight crossing.
        let day_before = day_utc_now();
        super::record(rec).unwrap();
        let day_after = day_utc_now();

        // SAFETY: same — serialized via the test attribute.
        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
                None => env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        let candidates = if day_before == day_after {
            vec![tmp.path().join(format!("{day_before}.jsonl"))]
        } else {
            vec![
                tmp.path().join(format!("{day_before}.jsonl")),
                tmp.path().join(format!("{day_after}.jsonl")),
            ]
        };
        let found = candidates.iter().find(|p| p.exists()).cloned();
        assert!(
            found.is_some(),
            "file should exist in env-override dir under {} or {}",
            day_before,
            day_after
        );

        let contents = fs::read_to_string(found.unwrap()).unwrap();
        assert!(contents.contains("ev-1"));
    }

    #[test]
    fn epoch_to_yyyymmdd_known_dates() {
        let (y, m, d) = epoch_to_yyyymmdd(0);
        assert_eq!((y, m, d), (1970, 1, 1));

        let (y, m, d) = epoch_to_yyyymmdd(1_709_164_800);
        assert_eq!((y, m, d), (2024, 2, 29));

        let (y, m, d) = epoch_to_yyyymmdd(1_735_689_600);
        assert_eq!((y, m, d), (2025, 1, 1));

        let (y, m, d) = epoch_to_yyyymmdd(1_720_051_200);
        assert_eq!((y, m, d), (2024, 7, 4));
    }

    #[test]
    fn epoch_to_hhmmss_known_times() {
        assert_eq!(epoch_to_hhmmss(0), (0, 0, 0));
        assert_eq!(epoch_to_hhmmss(1_704_067_200), (0, 0, 0));
        assert_eq!(epoch_to_hhmmss(1_704_067_200 + 45_296), (12, 34, 56));
        assert_eq!(epoch_to_hhmmss(86_400 - 1), (23, 59, 59));
        assert_eq!(epoch_to_hhmmss(1_720_051_200 + 43_200), (12, 0, 0));
    }

    #[test]
    fn ts_utc_now_returns_iso8601_datetime() {
        let ts = ts_utc_now();
        let bytes = ts.as_bytes();
        assert_eq!(ts.len(), 20, "expected YYYY-MM-DDTHH:MM:SSZ (20 chars), got {ts:?}");
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[7], b'-');
        assert_eq!(bytes[10], b'T');
        assert_eq!(bytes[13], b':');
        assert_eq!(bytes[16], b':');
        assert_eq!(bytes[19], b'Z');
        for &i in &[0usize, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18] {
            assert!(
                bytes[i].is_ascii_digit(),
                "expected digit at index {i} in {ts:?}",
            );
        }
    }

    #[test]
    fn day_utc_now_returns_date_only() {
        let day = day_utc_now();
        let bytes = day.as_bytes();
        assert_eq!(day.len(), 10, "expected YYYY-MM-DD (10 chars), got {day:?}");
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[7], b'-');
        for &i in &[0usize, 1, 2, 3, 5, 6, 8, 9] {
            assert!(
                bytes[i].is_ascii_digit(),
                "expected digit at index {i} in {day:?}",
            );
        }
    }


    #[test]
    #[serial_test::serial] // (#902) mutates the process-global DARKMUX_FLOWS_DIR — must
    fn local_file_sink_writes_through_to_per_day_jsonl() {
        use std::env;
        let tmp = TempDir::new().unwrap();
        let prev = env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { env::set_var("DARKMUX_FLOWS_DIR", tmp.path()); }

        let sink = LocalFileSink::new();
        let rec = FlowRecord {
            ts: "2025-01-01T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        sink.write(&rec).unwrap();

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));
        assert!(path.exists(), "sink should have created per-day file");
        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert!(lines[0].contains("\"_type\":\"schema\""), "line 1 = header");
        assert!(lines[1].contains("\"action\":\"operator.note\""), "line 2 = record");

        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
                None => env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    struct InMemorySink {
        captured: std::sync::Mutex<Vec<FlowRecord>>,
    }
    impl InMemorySink {
        fn new() -> Self {
            Self { captured: std::sync::Mutex::new(Vec::new()) }
        }
        fn count(&self) -> usize {
            self.captured.lock().unwrap().len()
        }
    }
    impl FlowSink for InMemorySink {
        fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
        let record = record.get();
            self.captured.lock().unwrap().push(record.clone());
            Ok(())
        }
        fn info(&self) -> SinkInfo {
            SinkInfo { kind: "InMemory".to_string(), config: Default::default(), children: vec![], raw_url: None }
        }
    }

    #[test]
    fn teesink_audit_failure_drops_breadcrumb_into_local_sink() {
        // Why: #877.
        struct KindedRecorder {
            kind: &'static str,
            captured: std::sync::Mutex<Vec<FlowRecord>>,
        }
        impl FlowSink for KindedRecorder {
            fn persist(&self, r: crate::CheckedRecord<'_>) -> Result<()> {
        let r = r.get();
                self.captured.lock().unwrap().push(r.clone());
                Ok(())
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: self.kind.to_string(), config: Default::default(), children: vec![], raw_url: None }
            }
        }
        struct FailingAudit;
        impl FlowSink for FailingAudit {
            fn persist(&self, _r: crate::CheckedRecord<'_>) -> Result<()> {
                Err(anyhow::anyhow!("audit dir unwritable (test)"))
            }
            fn info(&self) -> SinkInfo {
                SinkInfo { kind: AUDIT_SINK_KIND.to_string(), config: Default::default(), children: vec![], raw_url: None }
            }
        }

        let local = Arc::new(KindedRecorder {
            kind: LOCAL_SINK_KIND,
            captured: std::sync::Mutex::new(Vec::new()),
        });
        let tee = TeeSink::new(vec![
            local.clone() as Arc<dyn FlowSink>,
            Arc::new(FailingAudit),
        ]);

        let mut rec = minimal_record();
        rec.action = crate::FlowAction::DispatchComplete;
        rec.session_id = Some("sess-1".to_string());
        rec.execution_id = Some(darkmux_types::execution_id::ExecutionId::mint());

        assert!(tee.write(&rec).is_err(), "audit-child failure surfaces an Err");

        let captured = local.captured.lock().unwrap();
        assert_eq!(
            captured.len(),
            2,
            "local sink should hold the original record + the audit-failure breadcrumb"
        );
        assert_eq!(captured[0].action, crate::FlowAction::DispatchComplete, "original first");
        assert_eq!(captured[1].action, crate::FlowAction::AuditWriteFailed, "breadcrumb second");
        assert!(matches!(captured[1].level, Level::Error));
        assert!(matches!(captured[1].category, Category::Audit));
        assert!(captured[1].prev_hash.is_none() && captured[1].hash.is_none());
        let Some(Payload::AuditWriteFailed(payload)) = captured[1].payload.as_ref() else {
            panic!("the breadcrumb carries its payload");
        };
        assert_eq!(payload.dropped_action, "dispatch.complete");
        assert_eq!(payload.dropped_session_id.as_deref(), Some("sess-1"));
    }

    /// Why: #2101.
    #[serial_test::serial]
    #[test]
    fn the_local_sink_writes_under_a_scoped_darkmux_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_FLOWS_DIR");
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let dir = local_sink_dir();
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        assert_eq!(dir, tmp.path().join("flows"));
    }

    #[test]
    fn sink_kind_consts_match_real_sinks() {
        // The breadcrumb keys on these exact kinds; a rename would disable it silently: #877.
        assert_eq!(LocalFileSink::new().info().kind, LOCAL_SINK_KIND);
        #[cfg(unix)]
        assert_eq!(
            AuditFileSink::with_dir(std::path::PathBuf::from("/tmp/dm-kind-check")).info().kind,
            AUDIT_SINK_KIND
        );
    }

    #[test]
    fn record_via_dispatches_through_explicit_sink() {
        let sink = InMemorySink::new();
        let rec = FlowRecord {
            ts: "2025-01-01T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };

        record_via(&sink, &rec).unwrap();
        record_via(&sink, &rec).unwrap();
        assert_eq!(sink.count(), 2);
    }

    #[test]
    fn tee_sink_writes_to_all_children() {
        let a = Arc::new(InMemorySink::new());
        let b = Arc::new(InMemorySink::new());
        let tee = TeeSink::new(vec![
            a.clone() as Arc<dyn FlowSink>,
            b.clone() as Arc<dyn FlowSink>,
        ]);

        let rec = FlowRecord {
            ts: "2025-01-01T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        tee.write(&rec).unwrap();
        tee.write(&rec).unwrap();

        assert_eq!(a.count(), 2);
        assert_eq!(b.count(), 2);
    }

    struct FailingSink;
    impl FlowSink for FailingSink {
        fn persist(&self, _record: crate::CheckedRecord<'_>) -> Result<()> {
            anyhow::bail!("simulated sink failure for test")
        }
        fn info(&self) -> SinkInfo {
            SinkInfo { kind: "Failing".to_string(), config: Default::default(), children: vec![], raw_url: None }
        }
    }

    #[test]
    fn tee_sink_continues_writing_when_one_child_fails() {
        let good = Arc::new(InMemorySink::new());
        let bad = Arc::new(FailingSink);
        let tee = TeeSink::new(vec![
            bad as Arc<dyn FlowSink>,
            good.clone() as Arc<dyn FlowSink>,
        ]);

        let rec = FlowRecord {
            ts: "2025-01-01T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        let err = tee.write(&rec).unwrap_err();
        assert!(err.to_string().contains("simulated sink failure"));
        assert_eq!(good.count(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn record_default_path_uses_local_file_sink() {
        use std::env;
        isolate_test_env_once();
        let tmp = TempDir::new().unwrap();
        let prev = env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { env::set_var("DARKMUX_FLOWS_DIR", tmp.path()); }

        let rec = FlowRecord {
            ts: "2025-01-01T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        super::record(rec).unwrap();

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));
        assert!(path.exists(), "default sink should have written to {}", path.display());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"action\":\"operator.note\""));

        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
                None => env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    #[test]
    fn flow_schema_version_is_pinned_so_a_bump_is_deliberate() {
        // Pins the schema version: a bump is a deliberate change here. History: CHANGELOG.md and
        // each bump's issue.
        assert_eq!(FLOW_SCHEMA_VERSION, "2.12.0");
    }

    #[test]
    fn telemetry_category_serializes_to_lowercase_word() {
        // The viewer keys on `category: "telemetry"`, so a rename must fail here: #557.
        let v = serde_json::to_value(crate::schema::Category::Telemetry).unwrap();
        assert_eq!(v, serde_json::json!("telemetry"));
    }

    #[test]
    fn a_retired_stage_reads_as_unknown_and_is_never_written() {
        let parsed: Stage = serde_json::from_str("\"estimate\"").unwrap();
        assert!(matches!(parsed, Stage::Unknown), "{parsed:?}");
        assert_eq!(serde_json::to_string(&Stage::Unknown).unwrap(), "\"unknown\"");
    }

    #[test]
    fn stage_tier_decision_round_trips_as_kebab_case() {
        for (variant, expected) in [
            (Stage::Scope, "scope"),
            (Stage::Dispatch, "dispatch"),
            (Stage::Review, "review"),
            (Stage::Ship, "ship"),
            (Stage::Debrief, "debrief"),
            (Stage::TierDecision, "tier-decision"),
        ] {
            let serialized = serde_json::to_string(&variant).unwrap();
            assert_eq!(serialized.trim_matches('"'), expected,
                "{variant:?} should serialize as {expected}");
            let parsed: Stage = serde_json::from_str(&serialized).unwrap();
            assert_eq!(format!("{parsed:?}"), format!("{variant:?}"));
        }
    }

    #[test]
    fn reasoning_and_mission_id_omit_when_none() {
        let rec = FlowRecord {
            ts: "2025-01-01T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        let serialized = serde_json::to_string(&rec).unwrap();
        assert!(!serialized.contains("reasoning"),
            "absent reasoning leaked into JSON: {serialized}");
        assert!(!serialized.contains("mission_id"),
            "absent mission_id leaked into JSON: {serialized}");
    }

    #[test]
    fn schema_header_contains_version_and_darkmux_version() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2025-01-01.jsonl");

        record_at(
            &FlowRecord {
                ts: "2025-01-01T00:00:00Z".to_string(),
                level: Level::Info,
                category: Category::Work,
                tier: Tier::Operator,
                stage: Stage::Dispatch,
                action: crate::FlowAction::OperatorNote,
                handle: "schema-check".to_string(),
                phase_id: None,
                session_id: None,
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
            &path,
        )
        .unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        let header: Value = serde_json::from_str(lines[0]).unwrap();

        assert_eq!(header["version"], FLOW_SCHEMA_VERSION);
        let ver: &str = header["darkmux_version"].as_str().unwrap();
        assert!(!ver.is_empty());
    }


    #[test]
    fn summarize_sink_flat_local() {
        let info = LocalFileSink::new().info();
        let (kinds, composition) = summarize_sink(&info);
        assert_eq!(kinds, vec!["LocalFile"]);
        assert_eq!(composition, "LocalFile");
    }

    #[test]
    fn summarize_sink_nested_tee() {
        let info = SinkInfo {
            kind: "Tee".to_string(),
            config: Default::default(),
            children: vec![
                LocalFileSink::new().info(),
                SinkInfo {
                    kind: "Redis".to_string(),
                    config: Default::default(),
                    children: vec![],
                    raw_url: None,
                },
            ],
            raw_url: None,
        };
        let (kinds, composition) = summarize_sink(&info);
        assert_eq!(kinds, vec!["LocalFile", "Redis"]);
        assert_eq!(composition, "Tee([LocalFile, Redis])");
    }

    /// Why the OS's temp roots count, not only this process's: #2730.
    #[test]
    fn os_temp_roots_count_whatever_this_process_tmpdir_is() {
        for dir in ["/tmp/.tmpesZ2Ke", "/private/tmp/x", "/var/folders/ab/T/.tmpX", "/private/var/folders/ab/T/x"] {
            assert!(under_a_temp_root(std::path::Path::new(dir)), "{dir}");
        }
        for dir in ["/Users/someone/.darkmux/audit", "/home/someone/.darkmux/audit", "/tmpfoo/audit", "relative/audit"] {
            assert!(!under_a_temp_root(std::path::Path::new(dir)), "{dir}");
        }
    }

    #[serial_test::serial]
    #[test]
    fn a_test_build_default_sink_never_audits_outside_the_temp_dir() {
        isolate_test_env_once();
        let prev = std::env::var("DARKMUX_AUDIT_DIR").ok();
        let real = std::path::PathBuf::from("/darkmux-real-audit-2730-never-created");
        unsafe { std::env::set_var("DARKMUX_AUDIT_DIR", &real) };
        let (outside, _) = summarize_sink(&build_default_sink().info());
        let tmp = tempfile::TempDir::new().unwrap();
        unsafe { std::env::set_var("DARKMUX_AUDIT_DIR", tmp.path()) };
        let (inside, _) = summarize_sink(&build_default_sink().info());
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_AUDIT_DIR", v),
                None => std::env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
        assert!(!outside.contains(&"AuditFile".to_string()), "an audit dir outside temp is never written: {outside:?}");
        assert!(inside.contains(&"AuditFile".to_string()), "a test's temp audit dir still is: {inside:?}");
        assert!(!real.exists(), "nothing was created at the outside dir");
    }

    #[serial_test::serial]
    #[test]
    fn build_default_sink_composes_hooks_when_enabled() {
        isolate_test_env_once();
        let prev = std::env::var("DARKMUX_HOOKS_ENABLED").ok();
        unsafe { std::env::set_var("DARKMUX_HOOKS_ENABLED", "true"); }

        let sink = build_default_sink();
        let (kinds, _composition) = summarize_sink(&sink.info());
        assert!(kinds.contains(&"Hooks".to_string()), "kinds: {kinds:?}");
        assert!(kinds.contains(&"LocalFile".to_string()), "LocalFile stays present alongside Hooks");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_ENABLED", v),
                None => std::env::remove_var("DARKMUX_HOOKS_ENABLED"),
            }
        }
    }

    #[test]
    fn find_redis_cfg_walks_into_tee() {
        // Why the raw URL, not `config["url"]`: #216.
        let info = SinkInfo {
            kind: "Tee".to_string(),
            config: Default::default(),
            children: vec![
                LocalFileSink::new().info(),
                {
                    let mut m = std::collections::BTreeMap::new();
                    m.insert("url".to_string(), "redis://x:***".to_string());
                    m.insert("stream".to_string(), "test:stream".to_string());
                    m.insert("max_len".to_string(), "5000".to_string());
                    SinkInfo {
                        kind: "Redis".to_string(),
                        config: m,
                        children: vec![],
                        raw_url: Some("redis://x:1234".to_string()),
                    }
                },
            ],
            raw_url: None,
        };
        let cfg = find_redis_cfg(&info).expect("redis cfg should be found");
        assert_eq!(cfg.url.expose_for_probe(), "redis://x:1234");
        assert_eq!(cfg.stream, "test:stream");
        assert_eq!(cfg.max_len, Some(5000));
    }

    #[test]
    fn find_redis_cfg_returns_none_when_absent() {
        let info = LocalFileSink::new().info();
        assert!(find_redis_cfg(&info).is_none());
    }

    #[test]
    fn collect_status_produces_serializable_snapshot() {
        let status = collect_status();
        let json = serde_json::to_string(&status).expect("FlowStatus must be serializable");
        let parsed: FlowStatus =
            serde_json::from_str(&json).expect("FlowStatus must round-trip");
        assert_eq!(parsed.schema_version, FLOW_SCHEMA_VERSION);
        assert!(!parsed.sinks.active_kinds.is_empty());
    }


    #[serial_test::serial]
    #[test]
    fn machine_id_resolves_from_env_var() {
        let prev = env::var("DARKMUX_MACHINE_ID").ok();
        unsafe { env::set_var("DARKMUX_MACHINE_ID", "studio"); }
        assert_eq!(resolve_machine_id().as_deref(), Some("studio"));
        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_MACHINE_ID", v),
                None => env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn machine_id_env_var_trims_whitespace() {
        let prev = env::var("DARKMUX_MACHINE_ID").ok();
        unsafe { env::set_var("DARKMUX_MACHINE_ID", "  named  "); }
        assert_eq!(resolve_machine_id().as_deref(), Some("named"));
        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_MACHINE_ID", v),
                None => env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }
        // The whitespace-only fall-through is untested here: the cached hostname makes it order-dependent.
    }

    #[test]
    fn schema_1_4_fields_omit_when_none() {
        // Skip-serialized when None: #167.
        let rec = FlowRecord {
            ts: "2026-05-17T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "y".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        let s = serde_json::to_string(&rec).unwrap();
        assert!(!s.contains("machine_id"), "machine_id should omit when None: {s}");
    }

    #[test]
    fn schema_1_4_fields_round_trip_when_set() {
        let rec = FlowRecord {
            ts: "2026-05-17T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "y".to_string(),
            phase_id: None,
            session_id: None,
            execution_id: None,
            source: None,
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: Some("studio".to_string()),
            machine_uid: None,
            prev_hash: None,
            hash: None,
            payload: None,
        };
        let s = serde_json::to_string(&rec).unwrap();
        let parsed: FlowRecord = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed.machine_id.as_deref(), Some("studio"));
    }

    struct ProvenanceSink(std::sync::Mutex<Vec<(Option<String>, Option<String>)>>);
    impl FlowSink for ProvenanceSink {
        fn persist(&self, record: crate::CheckedRecord<'_>) -> Result<()> {
            let r = record.get();
            self.0.lock().unwrap().push((r.machine_id.clone(), r.machine_uid.clone()));
            Ok(())
        }
        fn info(&self) -> SinkInfo {
            SinkInfo { kind: "Provenance".into(), config: Default::default(), children: vec![], raw_url: None }
        }
    }

    #[serial_test::serial]
    #[test]
    fn record_to_keeps_a_preset_machine_id_and_uid_and_stamps_absent_ones() {
        isolate_test_env_once();
        let prev = env::var("DARKMUX_MACHINE_ID").ok();
        unsafe { env::set_var("DARKMUX_MACHINE_ID", "local-machine") };
        let sink = ProvenanceSink(Default::default());

        let mut forwarded = minimal_record();
        forwarded.machine_id = Some("peer-machine".to_string());
        forwarded.machine_uid = Some("PEER-UID".to_string());
        record_to(&sink, forwarded).unwrap();
        record_to(&sink, minimal_record()).unwrap();

        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_MACHINE_ID", v),
                None => env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }
        let seen = sink.0.lock().unwrap().clone();
        assert_eq!(seen[0], (Some("peer-machine".to_string()), Some("PEER-UID".to_string())), "a preset identity wins");
        assert_eq!(
            seen[1],
            (Some("local-machine".to_string()), darkmux_hardware::machine_uid().map(str::to_string)),
            "an absent identity is stamped with this machine's"
        );
    }

    #[serial_test::serial]
    #[test]
    fn record_auto_populates_machine_id() {
        isolate_test_env_once();
        let tmp = TempDir::new().unwrap();
        let prev_flows = env::var("DARKMUX_FLOWS_DIR").ok();
        let prev_machine = env::var("DARKMUX_MACHINE_ID").ok();
        unsafe {
            env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
            env::set_var("DARKMUX_MACHINE_ID", "test-machine");
        }

        let rec = FlowRecord {
            ts: "2026-05-17T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        super::record(rec).unwrap();

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));
        let content = std::fs::read_to_string(&path).unwrap();
        let record_line = content.lines().nth(1).expect("record line");
        let parsed: serde_json::Value = serde_json::from_str(record_line).unwrap();
        assert_eq!(parsed["machine_id"], "test-machine");

        unsafe {
            match prev_flows {
                Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
                None => env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_machine {
                Some(v) => env::set_var("DARKMUX_MACHINE_ID", v),
                None => env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }
    }


    #[test]
    fn audit_hash_excludes_hash_field() {
        let base = FlowRecord {
            ts: "2026-05-17T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "y".to_string(),
            phase_id: None,
            session_id: None,
            execution_id: None,
            source: None,
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: None,
            machine_uid: None,
            prev_hash: Some("seed".to_string()),
            hash: None,
            payload: None,
        };
        let mut other = base.clone();
        other.hash = Some("anything".to_string());

        let h1 = audit_hash_of(&base).unwrap();
        let h2 = audit_hash_of(&other).unwrap();
        assert_eq!(h1, h2, "hash should not depend on the hash field itself");
    }

    #[test]
    fn audit_hash_changes_when_content_changes() {
        let base = FlowRecord {
            ts: "2026-05-17T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "y".to_string(),
            phase_id: None,
            session_id: None,
            execution_id: None,
            source: None,
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: None,
            machine_uid: None,
            prev_hash: Some("seed".to_string()),
            hash: None,
            payload: None,
        };
        let h1 = audit_hash_of(&base).unwrap();

        let mut diff_handle = base.clone();
        diff_handle.handle = "z".to_string();
        assert_ne!(audit_hash_of(&diff_handle).unwrap(), h1);

        let mut diff_prev = base.clone();
        diff_prev.prev_hash = Some("different-seed".to_string());
        assert_ne!(audit_hash_of(&diff_prev).unwrap(), h1);
    }

    #[serial_test::serial]
    #[test]
    fn audit_file_sink_writes_chained_records() {
        let tmp = TempDir::new().unwrap();
        let prev_audit = env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe { env::set_var("DARKMUX_AUDIT_DIR", tmp.path()); }

        let sink = AuditFileSink::new();
        for i in 0..3u32 {
            let rec = FlowRecord {
                ts: format!("2026-05-17T00:00:0{i}Z"),
                level: Level::Info,
                category: Category::Work,
                tier: Tier::Operator,
                stage: Stage::Scope,
                action: crate::FlowAction::OperatorNote,
                handle: format!("rec-{i}"),
                phase_id: None,
                session_id: None,
                execution_id: None,
                source: None,
                model: None,
                reasoning: None,
                mission_id: None,
                machine_id: None,
                machine_uid: None,
                prev_hash: None, // sink stamps this
                hash: None,      // sink stamps this
                payload: None,
            };
            sink.write(&rec).unwrap();
        }

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "chain should validate; reason: {report:?}");
        assert_eq!(report.records_checked, 3);

        unsafe {
            match prev_audit {
                Some(v) => env::set_var("DARKMUX_AUDIT_DIR", v),
                None => env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn integrity_check_detects_edited_record() {
        let tmp = TempDir::new().unwrap();
        let prev_audit = env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe { env::set_var("DARKMUX_AUDIT_DIR", tmp.path()); }

        let sink = AuditFileSink::new();
        for i in 0..3u32 {
            let rec = FlowRecord {
                ts: format!("2026-05-17T00:00:0{i}Z"),
                level: Level::Info,
                category: Category::Work,
                tier: Tier::Operator,
                stage: Stage::Scope,
                action: crate::FlowAction::OperatorNote,
                handle: format!("rec-{i}"),
                phase_id: None,
                session_id: None,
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
            };
            sink.write(&rec).unwrap();
        }

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));

        let contents = std::fs::read_to_string(&path).unwrap();
        let tampered = contents.replace("rec-1", "rec-1-EDITED");
        std::fs::write(&path, tampered).unwrap();

        let report = integrity_check_file(&path).unwrap();
        assert!(!report.chain_valid, "tampered record should break the chain");
        assert!(report.break_at_line.is_some());

        unsafe {
            match prev_audit {
                Some(v) => env::set_var("DARKMUX_AUDIT_DIR", v),
                None => env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
    }

    /// Why a newer peer's unknown enum must validate cleanly: #1769, #1611.
    #[serial_test::serial]
    #[test]
    fn a_newer_peers_record_with_an_unknown_enum_validates_cleanly() {
        let tmp = TempDir::new().unwrap();
        let prev_audit = env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe { env::set_var("DARKMUX_AUDIT_DIR", tmp.path()); }

        let sink = AuditFileSink::new();
        for i in 0..3u32 {
            let rec = FlowRecord {
                ts: format!("2026-08-03T00:00:0{i}Z"),
                level: Level::Info,
                category: Category::Work,
                tier: Tier::Operator,
                stage: Stage::Scope,
                action: crate::FlowAction::OperatorNote,
                handle: format!("rec-{i}"),
                phase_id: None,
                session_id: None,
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
            };
            sink.write(&rec).unwrap();
        }

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));
        let contents = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<String> = contents.lines().map(String::from).collect();

        // An unknown spelling hashed over its own bytes, as a newer writer would: #1769.
        let (_old_hash, record_json) = lines[2].split_once(' ').expect(
            "a byte-hash-format record line must have a `<hash> <json>` prefix",
        );
        let newer_json = record_json.replace("\"level\":\"info\"", "\"level\":\"catastrophe\"");
        assert_ne!(newer_json, record_json, "the newer spelling must actually land");
        let newer_hash = crate::integrity::audit_hash_of_bytes(newer_json.as_bytes());
        lines[2] = format!("{newer_hash} {newer_json}");

        // The tail is re-linked as a real newer writer would, or the test sees a chain break: #1769.
        let mut prev = newer_hash.clone();
        for line in lines.iter_mut().skip(3) {
            let (_, json) = line.split_once(' ').expect("record line must have a hash prefix");
            let mut rec: FlowRecord = serde_json::from_str(json).unwrap();
            rec.prev_hash = Some(prev.clone());
            rec.hash = None;
            let rebuilt = serde_json::to_string(&rec).unwrap();
            let h = crate::integrity::audit_hash_of_bytes(rebuilt.as_bytes());
            *line = format!("{h} {rebuilt}");
            prev = h;
        }
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

        let report = integrity_check_file(&path).unwrap();

        assert!(
            report.chain_valid,
            "an untouched newer-peer record — unrecognized enum spelling and all — must \
             validate cleanly under byte-hashing; got {report:?}"
        );
        assert!(
            report.break_reason.is_none(),
            "nothing was tampered with — reporting a reason at all trains the operator to \
             dismiss the real thing; got {:?}",
            report.break_reason
        );
        assert_eq!(report.records_checked, 3);

        unsafe {
            match prev_audit {
                Some(v) => env::set_var("DARKMUX_AUDIT_DIR", v),
                None => env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn audit_file_sink_recovers_from_header_only_file() {
        let tmp = TempDir::new().unwrap();
        let prev_audit = env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe { env::set_var("DARKMUX_AUDIT_DIR", tmp.path()); }

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));
        // The audit header, not the plain one, or it reads as a legacy audit file: #1769.
        let header = crate::integrity::audit_schema_header_line().unwrap();
        std::fs::write(&path, format!("{header}\n")).unwrap();

        let sink = AuditFileSink::new();
        let rec = FlowRecord {
            ts: "2026-05-17T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: "h".to_string(),
            phase_id: None,
            session_id: None,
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
        };
        sink.write(&rec).expect("recovery should not bail");

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "post-recovery chain should validate: {report:?}");
        assert_eq!(report.records_checked, 1);

        let contents = std::fs::read_to_string(&path).unwrap();
        let line_count = contents.lines().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(line_count, 2, "should have exactly header + one record");

        unsafe {
            match prev_audit {
                Some(v) => env::set_var("DARKMUX_AUDIT_DIR", v),
                None => env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn integrity_check_empty_file_passes() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("empty.jsonl");
        std::fs::write(&path, "").unwrap();
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid);
        assert_eq!(report.records_checked, 0);
    }

    #[serial_test::serial]
    #[test]
    fn audit_file_sink_recovers_chain_across_process_boundaries() {
        let tmp = TempDir::new().unwrap();
        let prev_audit = env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe { env::set_var("DARKMUX_AUDIT_DIR", tmp.path()); }

        let sink_a = AuditFileSink::new();
        let sink_b = AuditFileSink::new();

        let mk = |handle: &str| FlowRecord {
            ts: "2026-05-17T00:00:00Z".to_string(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Operator,
            stage: Stage::Scope,
            action: crate::FlowAction::OperatorNote,
            handle: handle.to_string(),
            phase_id: None,
            session_id: None,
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
        };

        sink_a.write(&mk("a1")).unwrap();
        sink_b.write(&mk("b1")).unwrap();
        sink_a.write(&mk("a2")).unwrap();

        let day = day_utc_now();
        let path = tmp.path().join(format!("{day}.jsonl"));
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "alternating sinks should still form a valid chain: {report:?}");
        assert_eq!(report.records_checked, 3);

        unsafe {
            match prev_audit {
                Some(v) => env::set_var("DARKMUX_AUDIT_DIR", v),
                None => env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn audit_dir_respects_env_override() {
        let prev = std::env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_AUDIT_DIR", "/tmp/dm-audit-test"); }
        assert_eq!(audit_dir(), std::path::PathBuf::from("/tmp/dm-audit-test"));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_AUDIT_DIR", v),
                None => std::env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
    }

    /// Why: #2359.
    #[test]
    #[serial_test::serial]
    fn audit_dir_honors_darkmux_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_audit = std::env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_AUDIT_DIR");
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let dir = audit_dir();
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_audit {
                Some(v) => std::env::set_var("DARKMUX_AUDIT_DIR", v),
                None => std::env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
        assert_eq!(
            dir,
            tmp.path().join("audit"),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    #[test]
    fn assemble_redis_url_places_password_and_db() {
        assert_eq!(assemble_redis_url("h", 6379, None, None), "redis://h:6379");
        let pw = assemble_redis_url("h", 6379, None, Some("secret"));
        assert_eq!(pw, "redis://:secret@h:6379");
        assert_eq!(redact_url_creds(&pw), "redis://:***@h:6379");
        assert_eq!(assemble_redis_url("h", 6380, Some(2), None), "redis://h:6380/2");
        assert_eq!(assemble_redis_url("h", 6380, Some(2), Some("p")), "redis://:p@h:6380/2");
        let at = assemble_redis_url("h", 6379, None, Some("p@ss/w&rd"));
        assert_eq!(at, "redis://:p%40ss%2Fw%26rd@h:6379");
        assert!(!at.contains("p@ss"), "raw `@` must not appear in the assembled URL");
        assert_eq!(redact_url_creds(&at), "redis://:***@h:6379", "no tail leaks past redaction");
        let accent = redis::Client::open(assemble_redis_url("h", 6379, None, Some("caf\u{e9}"))).unwrap();
        assert_eq!(accent.get_connection_info().redis.password.as_deref(), Some("caf\u{e9}"), "#4026");
    }

    #[test]
    fn raw_redis_url_debug_is_redacted() {
        let u = RawRedisUrl::new("redis://:supersecret@h:6379".to_string());
        let dbg = format!("{u:?}");
        assert!(!dbg.contains("supersecret"), "Debug leaked the password: {dbg}");
        assert!(dbg.contains("***"), "Debug should show the redacted form: {dbg}");
    }

    #[serial_test::serial]
    #[test]
    fn redis_url_env_tier_verbatim_then_off() {
        // Why: #811.
        isolate_test_env_once();
        let prev = std::env::var("DARKMUX_REDIS_URL").ok();
        unsafe { std::env::set_var("DARKMUX_REDIS_URL", "redis://:hunter2@h:6379/0"); }
        let u = redis_url().expect("env tier → Some");
        assert_eq!(u.expose_for_probe(), "redis://:hunter2@h:6379/0");
        assert_eq!(u.to_string(), "redis://:***@h:6379/0", "Display redacts");
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
        assert!(redis_url().is_none(), "no env + no config → Redis off");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
    }

    #[test]
    fn raw_serve_token_redacts() {
        let t = RawServeToken::new("sk-super-secret".to_string());
        assert!(!format!("{t:?}").contains("sk-super-secret"), "Debug leaked the token");
        assert!(format!("{t:?}").contains("***"), "Debug should redact");
        assert!(!format!("{t}").contains("sk-super-secret"), "Display leaked the token");
        assert_eq!(t.expose_for_compare(), "sk-super-secret");
    }

    #[serial_test::serial]
    #[test]
    fn serve_token_env_tier_then_off() {
        // Why: #811.
        isolate_test_env_once();
        let prev = std::env::var("DARKMUX_SERVE_TOKEN").ok();
        unsafe { std::env::set_var("DARKMUX_SERVE_TOKEN", "  tok-xyz  "); }
        let t = serve_token().expect("env tier → Some");
        assert_eq!(t.expose_for_compare(), "tok-xyz", "surrounding whitespace trimmed");
        assert!(serve_token_present());
        unsafe { std::env::remove_var("DARKMUX_SERVE_TOKEN"); }
        assert!(serve_token().is_none(), "no env + gate off → token absent");
        assert!(!serve_token_present());
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SERVE_TOKEN", v),
                None => std::env::remove_var("DARKMUX_SERVE_TOKEN"),
            }
        }
    }

    #[test]
    fn redact_url_creds_masks_password() {
        assert_eq!(
            redact_url_creds("redis://kain:hunter2@redis.example.com:6379/0"),
            "redis://kain:***@redis.example.com:6379/0"
        );
        assert_eq!(
            redact_url_creds("redis://:onlypass@host:6379"),
            "redis://:***@host:6379"
        );
        assert_eq!(
            redact_url_creds("redis://user@host:6379"),
            "redis://user@host:6379"
        );
        assert_eq!(
            redact_url_creds("redis://127.0.0.1:6379"),
            "redis://127.0.0.1:6379"
        );
        assert_eq!(redact_url_creds("garbage"), "garbage");
    }

    /// The last `@` is the boundary, so the redactor agrees with the connection parser: #1595.
    #[test]
    fn redact_url_creds_masks_a_password_containing_at() {
        assert_eq!(
            redact_url_creds("redis://:my@secretpw@real.host:6379/0"),
            "redis://:***@real.host:6379/0",
            "everything left of the LAST authority `@` is password"
        );
        assert_eq!(
            redact_url_creds("redis://user:p@ss@w@rd@h:6379"),
            "redis://user:***@h:6379",
            "multiple `@`s — only the final one is the boundary"
        );
        // Fails closed: everything left of the last `@` is userinfo: #3074.
        assert_eq!(redact_url_creds("redis://user:pw@h:6379/queue@2"), "redis://user:***@2");
        assert_eq!(redact_url_creds("redis://h:6379/queue@2"), "redis://h:***@2");
    }

    /// Why: #3074.
    #[test]
    fn redact_url_creds_masks_a_password_containing_url_delimiters() {
        for pw in ["p#ssw0rd", "pa/ss", "pa?ss", "a#b/c?d"] {
            let url = format!("redis://:{pw}@127.0.0.1:6379");
            assert_eq!(redact_url_creds(&url), "redis://:***@127.0.0.1:6379", "{pw}");
            let url = format!("redis://kain:{pw}@127.0.0.1:6379/0");
            assert_eq!(redact_url_creds(&url), "redis://kain:***@127.0.0.1:6379/0", "{pw}");
        }
    }

    /// Why: #3074.
    #[test]
    fn redact_url_creds_masks_a_unix_socket_query_password() {
        assert_eq!(
            redact_url_creds("redis+unix:///tmp/x.sock?password=s3cret&db=1"),
            "redis+unix:///tmp/x.sock?password=***&db=1"
        );
        assert_eq!(
            redact_url_creds("redis+unix:///tmp/x.sock?db=1&pass=s3cret#frag"),
            "redis+unix:///tmp/x.sock?db=1&pass=***#frag"
        );
        assert_eq!(
            redact_url_creds("redis+unix://:s3cret@/tmp/x.sock"),
            "redis+unix://:***@/tmp/x.sock"
        );
        assert_eq!(
            redact_url_creds("redis+unix:///tmp/x.sock?password=p@ss"),
            "redis+unix:///tmp/x.sock?password=***"
        );
        assert_eq!(
            redact_url_creds("redis+unix:///tmp/x.sock?pass=a:b@c&db=1"),
            "redis+unix:///tmp/x.sock?pass=***&db=1"
        );
    }

    /// Why: #3074.
    #[test]
    fn sink_info_debug_never_prints_the_raw_url() {
        let info = SinkInfo {
            kind: "redis".to_string(),
            config: Default::default(),
            children: vec![],
            raw_url: Some("redis://:hunter2@127.0.0.1:6379".to_string()),
        };
        let shown = format!("{info:?} {info:#?}");
        assert!(!shown.contains("hunter2") && !shown.contains("127.0.0.1"), "{shown}");
        assert!(shown.contains("raw_url"), "the field is still reported as present: {shown}");
    }

    #[test]
    fn sink_init_banner_carries_no_url_at_all() {
        // Pinned as an absence: the banner carries no URL at all: #213, #1955.
        let banner = format!(
            "flow: Redis sink enabled: stream={} max_len={:?} (composed via TeeSink)",
            "darkmux:flow",
            Some(10000_usize),
        );
        assert!(
            !banner.contains("redis://") && !banner.contains('@'),
            "banner must carry no URL: {banner}",
        );
        assert!(
            !banner.contains("url="),
            "banner must not reintroduce a url field, redacted or otherwise: {banner}",
        );
        assert!(
            banner.contains("stream=darkmux:flow"),
            "banner must still say which stream came up: {banner}",
        );
    }

    #[test]
    fn redis_sink_error_context_redacts_password() {
        // Why: #213.
        let url = "redis://:supersecret@127.0.0.1:1/0";
        let open_ctx = format!("opening Redis connection to {}", redact_url_creds(url));
        let connect_ctx = format!("connecting to Redis at {}", redact_url_creds(url));
        for ctx in [&open_ctx, &connect_ctx] {
            assert!(
                !ctx.contains("supersecret"),
                "error context leaked password: {ctx}",
            );
            assert!(
                ctx.contains(":***@"),
                "error context missed redaction marker: {ctx}",
            );
        }
    }

    #[test]
    fn redis_sink_info_redacts_url_in_serialized_json() {
        // Why: #216.
        let sink = RedisSink::new(
            "redis://:supersecret@100.64.0.2:6379",
            "darkmux:flow",
            Some(10000),
        )
        .expect("RedisSink::new on a syntactically valid URL");
        let info = sink.info();

        assert_eq!(
            info.raw_url.as_deref(),
            Some("redis://:supersecret@100.64.0.2:6379"),
            "raw_url must round-trip the unredacted URL for the probe path",
        );

        assert_eq!(
            info.config.get("url").map(String::as_str),
            Some("redis://:***@100.64.0.2:6379"),
            "config[\"url\"] must be redacted",
        );

        let json = serde_json::to_string(&info).expect("serialize SinkInfo");
        assert!(
            !json.contains("supersecret"),
            "serialized SinkInfo leaked password: {json}",
        );
        assert!(
            json.contains(":***@"),
            "serialized SinkInfo missed redaction marker: {json}",
        );
        assert!(
            !json.contains("raw_url"),
            "raw_url field must be skip-serialized (no key in JSON): {json}",
        );
    }

    #[test]
    fn find_redis_cfg_recovers_raw_url_from_redis_sink_info() {
        // Why: #216.
        let raw = "redis://:hunter2@127.0.0.1:6379/0";
        let sink = RedisSink::new(raw, "darkmux:flow", Some(10000))
            .expect("RedisSink::new on a syntactically valid URL");
        let info = sink.info();
        let cfg = find_redis_cfg(&info).expect("Redis sink should resolve to a cfg");
        assert_eq!(cfg.url.expose_for_probe(), raw, "probe path must receive the raw URL");
        assert_eq!(cfg.stream, "darkmux:flow");
        assert_eq!(cfg.max_len, Some(10000));
    }

    /// Why a 3s bound: #278.
    #[test]
    fn redis_sink_write_against_unresponsive_listener_completes_within_bounded_time() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(std::time::Duration::from_secs(60));
                drop(stream);
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(50));

        let url = format!("redis://127.0.0.1:{port}");
        let sink = RedisSink::new(&url, "darkmux:flow", Some(10000))
            .expect("RedisSink::new on a syntactically valid URL");

        let rec = FlowRecord {
            ts: ts_utc_now(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Darkmux,
            stage: Stage::Dispatch,
            action: crate::FlowAction::OperatorNote,
            handle: "test".to_string(),
            phase_id: None,
            session_id: None,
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
        };

        let start = std::time::Instant::now();
        let result = sink.write(&rec);
        let elapsed = start.elapsed();

        // The write is best-effort, so its wall-clock bound is what this guards: #388.
        assert!(
            result.is_ok(),
            "write is best-effort and swallows the failure (#388); got {result:?}"
        );
        assert!(
            !sink.is_disabled(),
            "one failure must not yet disable the sink (threshold is 3)"
        );
        // `REDIS_CONNECT_TIMEOUT * 2` plus slack; a budget past ~700ms fails here: #278.
        assert!(
            elapsed < std::time::Duration::from_millis(1500),
            "RedisSink::write against unresponsive listener took {elapsed:?}; \
             expected < 1500ms (REDIS_CONNECT_TIMEOUT * 2 + slack). \
             Was effectively unbounded before #278's connect-timeout fix. \
             This is the substrate test for the Studio-offline scenario."
        );
    }

    /// The error must name the `XADD`, or a changed handshake makes this a vacuous connect test: #2227.
    #[test]
    fn redis_sink_xadd_against_silent_peer_errs_and_trips_the_disable_threshold() {
        // A failed write drops the cached connection, so each write needs its own socket: #3073.
        let port = spawn_silent_redis_peer(6);

        let url = format!("redis://127.0.0.1:{port}");
        let sink = RedisSink::new(&url, "darkmux:flow", Some(10000))
            .expect("RedisSink::new on a syntactically valid URL");
        let rec = silent_peer_test_record();

        let start = std::time::Instant::now();
        let inner = sink.deliver(&rec, HubStream::Work);
        let inner_elapsed = start.elapsed();
        let inner_err = inner.expect_err(
            "try_write against a handshake-completing, command-silent peer must \
             return Err (that is what feeds REDIS_DISABLE_THRESHOLD); got Ok",
        );
        // The anti-vacuity check: only the `XADD` context means the command timed out: #2227.
        let inner_msg = format!("{inner_err:#}");
        assert!(
            inner_msg.contains("XADD"),
            "expected the COMMAND phase to fail (an `XADD ...` context), which \
             is the only thing that exercises #2227's socket deadline. Got \
             {inner_msg} — a connect-phase failure here means the fake peer no \
             longer completes redis-rs's setup pipeline and this test is \
             passing vacuously."
        );
        assert!(
            inner_elapsed < std::time::Duration::from_secs(3),
            "try_write took {inner_elapsed:?}; expected bounded by \
             REDIS_RESPONSE_TIMEOUT (1s) + slack. Unbounded before #2227."
        );

        let start = std::time::Instant::now();
        for i in 0..REDIS_DISABLE_THRESHOLD {
            assert!(
                sink.write(&rec).is_ok(),
                "write #{i} must stay best-effort (Ok) — a flow-record write \
                 must never fail a dispatch"
            );
        }
        let elapsed = start.elapsed();
        assert!(
            sink.is_disabled(),
            "after {REDIS_DISABLE_THRESHOLD} consecutive command-timeout writes \
             the sink must self-disable; before #2227 the hang was not an Err so \
             the counter never advanced"
        );
        // Why the disabled state must be visible: #2227.
        assert_eq!(
            sink.info().config.get("disabled").map(String::as_str),
            Some("true"),
            "a self-disabled sink must say so in `sink_info` — the operator \
             never has to wonder where a decision came from (#44)"
        );
        let healthy = RedisSink::new("redis://127.0.0.1:1", "darkmux:flow", None).unwrap();
        assert_eq!(
            healthy.info().config.get("disabled").map(String::as_str),
            Some("false"),
            "the field must be present-and-false on a healthy sink, not merely \
             absent — an absent key reads as 'this build predates the field'"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "{REDIS_DISABLE_THRESHOLD} bounded writes took {elapsed:?}; expected \
             well under 10s. An unbounded command socket hangs here forever."
        );
    }

    /// Why: #2227.
    #[test]
    fn redis_sink_connect_hands_out_a_command_bounded_connection() {
        let port = spawn_silent_redis_peer(2);
        let sink = RedisSink::new(&format!("redis://127.0.0.1:{port}"), "darkmux:flow", None)
            .expect("RedisSink::new on a syntactically valid URL");

        // The connect must succeed, or the rest is a vacuous connect-phase test: #2227.
        let mut conn = sink.connect().expect(
            "the fake peer completes redis-rs's setup pipeline, so connect must \
             succeed; a failure here means this test degenerated into a \
             connect-phase (#278) duplicate",
        );

        let start = std::time::Instant::now();
        let res: redis::RedisResult<String> = redis::cmd("PING").query(&mut conn);
        let elapsed = start.elapsed();

        assert!(res.is_err(), "a command-silent peer must surface as Err, not block");
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "a command on a connection from `connect()` took {elapsed:?}; \
             expected bounded by REDIS_RESPONSE_TIMEOUT (1s). Unbounded before \
             #2227."
        );
    }

    #[derive(Default)]
    struct PeerLog {
        commands: std::sync::Mutex<Vec<Vec<String>>>,
        connections: std::sync::atomic::AtomicUsize,
    }

    impl PeerLog {
        fn xadds(&self) -> Vec<Vec<String>> {
            self.commands.lock().unwrap().iter().filter(|c| c[0].eq_ignore_ascii_case("XADD")).cloned().collect()
        }
        fn connections(&self) -> usize {
            self.connections.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn spawn_recording_redis_peer(log: std::sync::Arc<PeerLog>, close_after_xadds: Option<usize>) -> u16 {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                log.connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut out = stream.try_clone().unwrap();
                    let mut input = std::io::BufReader::new(stream);
                    let mut xadds = 0usize;
                    loop {
                        let mut head = String::new();
                        if input.read_line(&mut head).unwrap_or(0) == 0 {
                            return;
                        }
                        let n: usize = head.trim().trim_start_matches('*').parse().unwrap_or(0);
                        let mut words = Vec::new();
                        for _ in 0..n {
                            let mut len = String::new();
                            input.read_line(&mut len).unwrap();
                            let len: usize = len.trim().trim_start_matches('$').parse().unwrap();
                            let mut buf = vec![0u8; len + 2];
                            input.read_exact(&mut buf).unwrap();
                            words.push(String::from_utf8_lossy(&buf[..len]).to_string());
                        }
                        let is_xadd = words[0].eq_ignore_ascii_case("XADD");
                        log.commands.lock().unwrap().push(words);
                        let _ = out.write_all(if is_xadd { b"+1-0\r\n" } else { b"+OK\r\n" });
                        if is_xadd {
                            xadds += 1;
                            if close_after_xadds == Some(xadds) {
                                return;
                            }
                        }
                    }
                });
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        port
    }

    fn persist_record(sink: &RedisSink, rec: &FlowRecord) {
        sink.persist(CheckedRecord::check(rec).expect("a valid record")).unwrap();
    }

    fn work_record(handle: &str, session: Option<String>) -> FlowRecord {
        let mut r = silent_peer_test_record();
        r.handle = handle.to_string();
        r.action = crate::FlowAction::OperatorNote;
        r.session_id = session;
        r
    }

    /// Why: #3074, contract 3.
    #[test]
    fn redis_sink_never_publishes_a_lab_session_record() {
        use darkmux_types::session_id::{RunId, SessionId};
        let log = std::sync::Arc::new(PeerLog::default());
        let port = spawn_recording_redis_peer(log.clone(), None);
        let sink = RedisSink::new(&format!("redis://127.0.0.1:{port}"), "darkmux:flow", None).unwrap();

        let lab = SessionId::adhoc(RunId::lab("l-1").unwrap(), "coder", "n").wire();
        let solo = SessionId::adhoc(RunId::standalone("s-1").unwrap(), "coder", "n").wire();
        persist_record(&sink, &work_record("lab-one", Some(lab)));
        persist_record(&sink, &work_record("solo-one", Some(solo)));

        let xadds = log.xadds();
        assert_eq!(xadds.len(), 1, "only the non-lab record is published: {xadds:?}");
        assert!(xadds[0].iter().any(|w| w.contains("solo-one")));
        assert!(!xadds.iter().flatten().any(|w| w.contains("lab-one")));
    }

    /// Why: #3210.
    #[test]
    fn redis_sink_publishes_prompt_phase_and_relayed_heartbeats_only() {
        use darkmux_types::session_id::{RunId, SessionId};
        let log = std::sync::Arc::new(PeerLog::default());
        let port = spawn_recording_redis_peer(log.clone(), None);
        let sink = RedisSink::new(&format!("redis://127.0.0.1:{port}"), "darkmux:flow", None).unwrap();
        let solo = SessionId::adhoc(RunId::standalone("s-3210").unwrap(), "coder", "n").wire();
        let lab = SessionId::adhoc(RunId::lab("l-3210").unwrap(), "coder", "n").wire();
        let beat = |handle: &str, session: &str, payload: serde_json::Value| {
            let mut r = silent_peer_test_record();
            r.handle = handle.to_string();
            r.action = crate::FlowAction::DispatchTurnHeartbeat;
            r.session_id = Some(session.to_string());
            r.execution_id = Some(darkmux_types::execution_id::ExecutionId::mint());
            r.payload = Some(Payload::DispatchTurnHeartbeat(serde_json::from_value(payload).unwrap()));
            r
        };
        let opener = serde_json::json!({"turn_seq": 1, "cumulative_chars": 0, "generated_chars": 0, "prompt_chars": 9000});
        let early = serde_json::json!({"turn_seq": 1, "cumulative_chars": 0, "generated_chars": 0, "prompt_processed": 512, "prompt_total": 2048});
        let late = serde_json::json!({"turn_seq": 1, "partial_index": 3, "cumulative_chars": 9, "generated_chars": 12, "prompt_processed": 2048, "prompt_total": 2048});
        let plain = serde_json::json!({"turn_seq": 1, "partial_index": 8, "cumulative_chars": 40, "generated_chars": 60});
        persist_record(&sink, &beat("opener-solo", &solo, opener.clone()));
        persist_record(&sink, &beat("early-solo", &solo, early));
        persist_record(&sink, &beat("late-solo", &solo, late));
        persist_record(&sink, &beat("plain-solo", &solo, plain));
        persist_record(&sink, &beat("opener-lab", &lab, opener));
        let relayed = serde_json::json!({"turn_seq": 1, "partial_index": 9, "cumulative_chars": 50, "generated_chars": 80, "hub_relay": true});
        persist_record(&sink, &beat("relay-solo", &solo, relayed.clone()));
        persist_record(&sink, &beat("relay-lab", &lab, relayed));

        let xadds = log.xadds();
        let sent: Vec<&str> = ["opener-solo", "early-solo", "late-solo", "plain-solo", "opener-lab", "relay-solo", "relay-lab"]
            .into_iter()
            .filter(|h| xadds.iter().flatten().any(|w| w.contains(&format!("\"handle\":\"{h}\""))))
            .collect();
        assert_eq!(sent, ["opener-solo", "early-solo", "relay-solo"], "{xadds:?}");
        assert!(xadds.iter().all(|x| x[1] == "darkmux:flow"), "prompt-phase and relayed beats ride the work stream: {xadds:?}");
    }

    /// Why: #3073.
    #[test]
    fn redis_sink_reuses_one_connection_across_records() {
        let log = std::sync::Arc::new(PeerLog::default());
        let port = spawn_recording_redis_peer(log.clone(), None);
        let sink = RedisSink::new(&format!("redis://127.0.0.1:{port}"), "darkmux:flow", None).unwrap();
        let start = std::time::Instant::now();
        for i in 0..300 {
            persist_record(&sink, &work_record(&format!("r{i}"), None));
        }
        eprintln!("300 records through the sink: {:?}", start.elapsed());
        assert_eq!(log.xadds().len(), 300);
        assert_eq!(log.connections(), 1, "one connection for all records");
    }

    /// Why: #3073, #3075.
    #[test]
    fn redis_sink_retries_once_on_a_fresh_connection_when_the_cached_one_is_dead() {
        let log = std::sync::Arc::new(PeerLog::default());
        let port = spawn_recording_redis_peer(log.clone(), Some(1));
        let sink = RedisSink::new(&format!("redis://127.0.0.1:{port}"), "darkmux:flow", None).unwrap();
        persist_record(&sink, &work_record("a", None));
        persist_record(&sink, &work_record("b", None)); // rides the dead connection
        persist_record(&sink, &work_record("c", None));
        let delivered: Vec<bool> =
            ["a", "b", "c"].iter().map(|h| log.xadds().iter().any(|x| x.iter().any(|w| w.contains(h)))).collect();
        assert_eq!(delivered, [true, true, true], "the record that met the dead connection is delivered too");
        assert_eq!(sink.consecutive_failures.load(Ordering::Acquire), 0, "a retried write is not a failure");
    }

    /// Why: #3075.
    #[test]
    fn eight_writers_against_a_silent_hub_do_not_queue_behind_one_timeout() {
        let port = spawn_silent_redis_peer(40);
        let dir = tempfile::TempDir::new().unwrap();
        let sink = std::sync::Arc::new(
            RedisSink::new(&format!("redis://127.0.0.1:{port}"), "darkmux:flow", None)
                .unwrap()
                .with_test_recovery(dir.path().to_path_buf(), std::time::Duration::ZERO, std::time::Duration::ZERO),
        );
        let start = std::sync::Arc::new(std::sync::Barrier::new(8));
        let waits: Vec<std::time::Duration> = (0..8)
            .map(|i| {
                let (sink, start) = (sink.clone(), start.clone());
                std::thread::spawn(move || {
                    let rec = work_record(&format!("w{i}"), None);
                    start.wait();
                    let t = std::time::Instant::now();
                    persist_record(&sink, &rec);
                    t.elapsed()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        let worst = waits.iter().max().unwrap();
        assert!(
            *worst < REDIS_RESPONSE_TIMEOUT * 2,
            "no writer may wait out more than about one bound; waits: {waits:?}"
        );
        assert!(
            hub_link::OutageWatermark::new(dir.path().join("hub-outage.json")).load().is_some(),
            "a failed hub write leaves the watermark for the backfill"
        );
    }

    fn silent_peer_test_record() -> FlowRecord {
        FlowRecord {
            ts: ts_utc_now(),
            level: Level::Info,
            category: Category::Work,
            tier: Tier::Darkmux,
            stage: Stage::Dispatch,
            action: crate::FlowAction::OperatorNote,
            handle: "test".to_string(),
            phase_id: None,
            session_id: None,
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
        }
    }

    #[test]
    fn flow_status_serializes_without_leaking_redis_password() {
        let redis_sink = RedisSink::new(
            "redis://:supersecret@127.0.0.1:6379",
            "darkmux:flow",
            Some(10000),
        )
        .expect("RedisSink::new on a syntactically valid URL");
        let info = redis_sink.info();
        let (kinds, composition) = summarize_sink(&info);
        let summary = SinkSummary {
            info,
            active_kinds: kinds,
            composition,
        };
        let json = serde_json::to_string(&summary).expect("serialize SinkSummary");
        assert!(
            !json.contains("supersecret"),
            "SinkSummary JSON leaked password: {json}",
        );
    }

    #[test]
    fn human_format_includes_all_sections() {
        let status = collect_status();
        let text = format_status_human(&status);
        assert!(text.contains("darkmux flow status"));
        assert!(text.contains("schema:"));
        assert!(text.contains("composition:"));
        assert!(text.contains("Disk"));
        assert!(text.contains("Schema"));
    }

    #[test]
    fn audit_reseed_refuses_non_schema_single_line() {
        // Why a single fabricated line must not re-seed a clean chain: #899, #1769.
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("audit.jsonl");
        audit_record_at(&minimal_record(), &path).unwrap();
        std::fs::write(&path, "{\"ts\":\"2026-01-01T00:00:00Z\",\"action\":\"forged\"}\n").unwrap();
        let err = audit_record_at(&minimal_record(), &path).unwrap_err();
        assert!(
            err.to_string().contains("refusing to re-seed"),
            "expected re-seed refusal, got: {err}"
        );
    }

    #[test]
    fn audit_reseed_recovers_from_header_only_file() {
        // Why: #899.
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("audit.jsonl");
        let header = crate::integrity::audit_schema_header_line().unwrap();
        std::fs::write(&path, format!("{header}\n")).unwrap();
        audit_record_at(&minimal_record(), &path).unwrap();
        let report = crate::integrity::integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "header-only recovery must produce a valid chain");
    }

    /// Why: #899, #1769.
    #[test]
    fn audit_reseed_needs_a_schema_header_in_the_byte_hash_format() {
        let marker_without_schema =
            serde_json::json!({"_type": "record", "hash_format": crate::integrity::AUDIT_HASH_FORMAT}).to_string();
        for (label, line) in [
            ("a header without the hash_format marker", crate::integrity::schema_header_line().unwrap()),
            ("the marker on a line that is not a schema header", marker_without_schema),
        ] {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join("audit.jsonl");
            let before = format!("{line}\n");
            std::fs::write(&path, &before).unwrap();
            let err = audit_record_at(&minimal_record(), &path)
                .expect_err(&format!("{label}: must not re-seed a chain"))
                .to_string();
            assert!(err.contains("refusing to re-seed"), "{label}: {err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "{label}: file untouched");
        }
    }

    /// The FN-1 exploit, executed: if this fails, the chain does not detect content edits: #1768, #1769.
    #[test]
    #[serial_test::serial]
    fn fn1_an_unknown_enum_must_not_buy_a_free_content_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");

        for i in 0..2 {
            let mut rec = minimal_record();
            rec.reasoning = Some(format!("original reasoning {i}"));
            crate::integrity::audit_record_at(&rec, &path).unwrap();
        }
        let clean = integrity_check_file(&path).unwrap();
        assert!(clean.chain_valid, "the untampered chain must validate first, else this test proves nothing: {clean:?}");

        // The second record's content is rewritten in place, its stored hash untouched: #1769.
        let raw = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
        let last = lines.len() - 1;
        let (stored_hash, record_json) = lines[last]
            .split_once(' ')
            .expect("a byte-hash-format record line must have a `<hash> <json>` prefix");
        let mut v: serde_json::Value = serde_json::from_str(record_json).unwrap();
        v["reasoning"] = serde_json::json!("TAMPERED — this is not what the operator was told");
        v["tier"] = serde_json::json!("x");
        let tampered_json = serde_json::to_string(&v).unwrap();
        lines[last] = format!("{stored_hash} {tampered_json}");
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

        let after = integrity_check_file(&path).unwrap();
        assert!(
            !after.chain_valid,
            "FN-1 CONFIRMED: a record's content was rewritten and the chain still reports VALID. \
             One unknown enum value bought a free edit of every other field. Report: {after:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn byte_hash_round_trip_is_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");

        for i in 0..5 {
            let mut rec = minimal_record();
            rec.handle = format!("action-{i}");
            rec.reasoning = Some(format!("reasoning {i}"));
            crate::integrity::audit_record_at(&rec, &path).unwrap();
        }

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "an untouched chain must validate cleanly: {report:?}");
        assert_eq!(report.records_checked, 5);
        assert!(report.break_reason.is_none());
    }

    /// Why: #1769.
    #[test]
    #[serial_test::serial]
    fn byte_hash_catches_tampering_at_every_position() {
        fn fresh_chain(path: &std::path::Path, n: usize) {
            for i in 0..n {
                let mut rec = minimal_record();
                rec.handle = format!("rec-{i}");
                crate::integrity::audit_record_at(&rec, path).unwrap();
            }
        }

        for target_idx in [0usize, 1, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("chain.jsonl");
            fresh_chain(&path, 3);

            let raw = std::fs::read_to_string(&path).unwrap();
            let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
            let line_idx = target_idx + 1; // skip the header
            let (stored_hash, record_json) = lines[line_idx].split_once(' ').unwrap();
            let mut v: serde_json::Value = serde_json::from_str(record_json).unwrap();
            v["handle"] = serde_json::json!("EDITED");
            let edited_json = serde_json::to_string(&v).unwrap();
            lines[line_idx] = format!("{stored_hash} {edited_json}");
            std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let report = integrity_check_file(&path).unwrap();
            assert!(
                !report.chain_valid,
                "an edit at position {target_idx} must break the chain; got {report:?}"
            );
        }

        // The forged record is self-consistently hashed, so only the linkage can catch it: #1769.
        {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("chain.jsonl");
            fresh_chain(&path, 3);

            let raw = std::fs::read_to_string(&path).unwrap();
            let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
            let (rec0_hash, _) = lines[1].split_once(' ').unwrap();
            let mut forged = minimal_record();
            forged.handle = "forged".to_string();
            forged.prev_hash = Some(rec0_hash.to_string());
            forged.hash = None;
            let forged_json = serde_json::to_string(&forged).unwrap();
            let forged_hash = crate::integrity::audit_hash_of_bytes(forged_json.as_bytes());
            lines.insert(2, format!("{forged_hash} {forged_json}"));
            std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let report = integrity_check_file(&path).unwrap();
            assert!(!report.chain_valid, "an inserted record must break the chain: {report:?}");
        }

        {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("chain.jsonl");
            fresh_chain(&path, 3);

            let raw = std::fs::read_to_string(&path).unwrap();
            let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
            lines.remove(2); // the middle record (index 0 = header, 1/2/3 = records)
            std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let report = integrity_check_file(&path).unwrap();
            assert!(!report.chain_valid, "a deleted record must break the chain: {report:?}");
        }

        {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("chain.jsonl");
            fresh_chain(&path, 3);

            let raw = std::fs::read_to_string(&path).unwrap();
            let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
            lines.swap(2, 3);
            std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let report = integrity_check_file(&path).unwrap();
            assert!(!report.chain_valid, "reordered records must break the chain: {report:?}");
        }
    }

    // Torn-tail recovery: a crash mid-append must not poison later writes: #3062.

    fn torn_chain(n: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        for i in 0..n {
            let mut rec = minimal_record();
            rec.handle = format!("rec-{i}");
            crate::integrity::audit_record_at(&rec, &path).unwrap();
        }
        (tmp, path)
    }

    fn torn_sidecars(path: &std::path::Path) -> Vec<std::path::PathBuf> {
        let prefix = format!("{}.torn-", path.file_name().unwrap().to_string_lossy());
        let mut v: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(&prefix))
            .collect();
        v.sort();
        v
    }

    fn append_one(path: &std::path::Path, handle: &str) {
        let mut rec = minimal_record();
        rec.handle = handle.to_string();
        crate::integrity::audit_record_at(&rec, path).unwrap();
    }

    #[test]
    fn torn_tail_half_record_is_set_aside_and_chain_continues() {
        let (_t, path) = torn_chain(3);
        let before = std::fs::read(&path).unwrap();
        let mut torn = before.clone();
        let half = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef {\"ts\":\"2025";
        torn.extend_from_slice(half);
        std::fs::write(&path, &torn).unwrap();

        append_one(&path, "after");

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "chain must verify after recovery: {report:?}");
        assert_eq!(report.records_checked, 4);
        let sidecars = torn_sidecars(&path);
        assert_eq!(sidecars.len(), 1);
        assert_eq!(std::fs::read(&sidecars[0]).unwrap(), half);
        assert_eq!(report.torn_tails, vec![sidecars[0].display().to_string()]);
        let after = std::fs::read(&path).unwrap();
        assert!(after.starts_with(&before), "valid lines must be untouched");
    }

    #[test]
    fn torn_tail_cut_inside_hash_prefix_is_set_aside() {
        let (_t, path) = torn_chain(2);
        let mut torn = std::fs::read(&path).unwrap();
        torn.extend_from_slice(b"0123456789abcdef0123");
        std::fs::write(&path, &torn).unwrap();

        append_one(&path, "after-1");
        append_one(&path, "after-2");

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "{report:?}");
        assert_eq!(report.records_checked, 4);
        assert_eq!(torn_sidecars(&path).len(), 1);
    }

    #[test]
    fn torn_tail_full_record_missing_newline_is_kept_not_glued() {
        let (_t, path) = torn_chain(3);
        let mut bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        std::fs::write(&path, &bytes).unwrap();

        append_one(&path, "after");

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "a glued tail would break here: {report:?}");
        assert_eq!(report.records_checked, 4, "the complete record must survive");
        assert!(torn_sidecars(&path).is_empty(), "nothing was torn, nothing set aside");
        assert!(report.torn_tails.is_empty());
    }

    #[test]
    fn torn_tail_half_header_is_set_aside_and_file_reseeds() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        std::fs::write(&path, b"{\"_type\":\"schema\",\"vers").unwrap();

        append_one(&path, "first");

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "{report:?}");
        assert_eq!(report.records_checked, 1);
        assert_eq!(torn_sidecars(&path).len(), 1);
        assert!(report.chain_restarted, "a chain reseeded over set-aside bytes says so (#3074): {report:?}");
    }

    /// Why: #3074.
    #[test]
    fn torn_tail_after_records_is_not_a_chain_restart() {
        let (_t, path) = torn_chain(2);
        let mut torn = std::fs::read(&path).unwrap();
        torn.extend_from_slice(b"0123456789abcdef0123");
        std::fs::write(&path, &torn).unwrap();
        append_one(&path, "after");
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid && !report.chain_restarted, "{report:?}");
    }

    /// Every cut of a real record, a multibyte character's middle included, with nothing appended since. Why: #3737.
    #[test]
    fn a_last_line_cut_anywhere_is_torn_not_a_break() {
        let (_t, path) = torn_chain(2);
        let before = std::fs::read(&path).unwrap();
        let mut rec = minimal_record();
        rec.handle = "caf\u{e9} \u{1f980} \"q\" \\ \u{1} ".to_string();
        rec.payload = Some(serde_json::from_value(serde_json::json!({"n": [-1.5e-70, 0, true, null, {}], "prev_hash": "x"})).unwrap());
        crate::integrity::audit_record_at(&rec, &path).unwrap();
        let whole = std::fs::read(&path).unwrap();
        for end in before.len() + 1..whole.len() - 1 {
            std::fs::write(&path, &whole[..end]).unwrap();
            let report = integrity_check_file(&path).unwrap();
            assert!(report.chain_valid && !report.chain_restarted, "cut at {end}: {report:?}");
            assert_eq!((report.records_checked, report.torn_last_line), (2, Some(4)), "cut at {end}");
        }
        std::fs::write(&path, &whole[..whole.len() - 1]).unwrap();
        let report = integrity_check_file(&path).unwrap();
        assert_eq!((report.chain_valid, report.records_checked, report.torn_last_line), (true, 3, None), "only its newline is missing");
    }

    /// Why: #3737.
    #[test]
    fn a_real_break_is_still_a_break_when_the_file_has_no_last_newline() {
        let (_t, path) = torn_chain(3);
        let whole = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = whole.lines().collect();
        let edited = lines[3].replace("rec-2", "rec-X");
        let half = &lines[3][..lines[3].len() / 2];
        let broken_at = |text: String| {
            std::fs::write(&path, text).unwrap();
            let report = integrity_check_file(&path).unwrap();
            assert!(!report.chain_valid && report.torn_last_line.is_none(), "{report:?}");
            report.break_at_line
        };
        let head = lines[..3].join("\n");
        assert_eq!(broken_at(format!("{head}\n{edited}")), Some(4), "an edited last record, its newline taken off");
        assert_eq!(broken_at(format!("{head}\n{half}\n")), Some(4), "a half line something wrote past");
        assert_eq!(broken_at(format!("{head}\n{half}\n  ")), Some(4), "blank text after it is no tear of it");
        assert_eq!(broken_at(format!("{}\n{half}\n{}\n", lines[..2].join("\n"), lines[3])), Some(3), "a half line in the middle");
        assert_eq!(broken_at(format!("{}\n{half}\n{}", lines[..2].join("\n"), lines[3])), Some(3), "the same with no last newline");
        assert_eq!(broken_at(format!("{head}\nnot a record")), Some(4), "text darkmux never writes");
        assert_eq!(broken_at(format!("{head}\n{} [1,", &lines[3][..64])), Some(4), "no record starts so");
        assert_eq!(broken_at(format!("{head}\n{} {{}} x", &lines[3][..64])), Some(4));
        assert_eq!(broken_at(format!("{}\n{}\n{half}", lines[0], lines[2])), Some(2), "a removed record before a tear");
        let mut bytes = format!("{head}\n{half}").into_bytes();
        *bytes.last_mut().unwrap() = 0xff;
        bytes.extend_from_slice(b"x");
        std::fs::write(&path, bytes).unwrap();
        assert!(!integrity_check_file(&path).unwrap().chain_valid, "a byte no cut leaves behind");
    }

    /// Its link is still readable, so it is checked. Why: #3737.
    #[test]
    fn a_cut_last_line_that_links_to_another_record_is_a_break() {
        let (_t, path) = torn_chain(4);
        let whole = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = whole.lines().collect();
        let report_of = |text: String| {
            std::fs::write(&path, text).unwrap();
            integrity_check_file(&path).unwrap()
        };
        let edited = lines[4].replace("rec-3", "rec-X");
        let two_gone = report_of(format!("{}\n{}\n{}", lines[0], lines[1], &edited[..edited.len() - 1]));
        assert_eq!((two_gone.chain_valid, two_gone.break_at_line, two_gone.torn_last_line), (false, Some(3), None), "{two_gone:?}");
        let reason = two_gone.break_reason.unwrap();
        assert!(reason.contains("prev_hash mismatch") && !reason.contains("unparseable"), "{reason}");

        let real = &lines[4][..lines[4].len() - 1];
        let ours = lines[4].split("\"prev_hash\":\"").nth(1).unwrap()[..64].to_string();
        let other = "0".repeat(64);
        let twice = format!("{real},\"prev_hash\":\"{other}\"");
        assert!(!report_of(format!("{}\n{twice}", lines[..4].join("\n"))).chain_valid, "a second link that is wrong");
        let inside = |link: &str, nested: &str| {
            let line = lines[4].replace(&ours, link);
            format!("{}\n{},\"payload\":{{\"prev_hash\":\"{nested}\"}}", lines[..4].join("\n"), &line[..line.len() - 1])
        };
        assert_eq!(report_of(inside(&ours, &other)).torn_last_line, Some(5), "only its own link counts");
        assert!(!report_of(inside(&other, &ours)).chain_valid, "nor does a right one inside it");
    }

    /// Two records gone before a payload-bearing last one, its own link hidden. Why: #3737.
    #[test]
    fn a_cut_last_line_that_hides_its_link_is_a_break() {
        let (_t, path) = torn_chain(3);
        let mut rec = minimal_record();
        rec.payload = Some(serde_json::from_value(serde_json::json!({"note": "x"})).unwrap());
        crate::integrity::audit_record_at(&rec, &path).unwrap();
        let whole = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = whole.lines().collect();
        let last = lines[4];
        let link = &last[last.find("\"prev_hash\"").unwrap()..last.find("\"payload\"").unwrap()];
        let with = |to: &str| last.replace(link, to);
        let report_of = |last: &str| {
            std::fs::write(&path, format!("{}\n{}\n{last}", lines[0], lines[1])).unwrap();
            integrity_check_file(&path).unwrap()
        };
        let named = link.replace("prev_hash", "prev_hsh");
        for (what, line) in [("dropped", with("")), ("renamed", with(&named)), ("after the payload", with("").replace("}}", &format!("}},{}}}", link.trim_end_matches(','))))] {
            let report = report_of(&line[..line.len() - 1]);
            assert_eq!((report.chain_valid, report.break_at_line, report.torn_last_line), (false, Some(3), None), "{what}: {report:?}");
            assert!(report.break_reason.unwrap().contains("no prev_hash before its payload"), "{what}");
        }
        let at = last.find(link).unwrap() + "\"prev_hash\":\"".len();
        for digits in [8, 63, 64] {
            let report = report_of(&last[..at + digits]);
            assert!(!report.chain_valid && report.break_reason.unwrap().contains("prev_hash mismatch"), "{digits} digits of another record's hash");
        }
        for short in [at, at - 1, at - 3] {
            assert_eq!(report_of(&last[..short]).torn_last_line, Some(3), "no digit is left to read");
        }
    }

    /// Why: #3737.
    #[test]
    fn a_last_line_no_write_begins_with_is_a_break() {
        let (_t, path) = torn_chain(2);
        let before = std::fs::read_to_string(&path).unwrap();
        let hash = "0".repeat(64);
        for tail in ["{\"note\":\"x", "{\"t\"", "{ \"ts\":\"2026", "{\"ts\":1", "[", "{\"ts\":\"2026\"]"] {
            std::fs::write(&path, format!("{before}{hash} {tail}")).unwrap();
            let report = integrity_check_file(&path).unwrap();
            assert_eq!((report.chain_valid, report.break_at_line, report.torn_last_line), (false, Some(4), None), "{tail}");
        }
    }

    /// A first write cut in its header reads as the restart the next write makes of it. Why: #3737.
    #[test]
    fn a_header_cut_at_rest_is_a_restart_with_nothing_verified() {
        let (_t, path) = torn_chain(1);
        let header = std::fs::read_to_string(&path).unwrap().lines().next().unwrap().to_string();
        std::fs::write(&path, &header[..header.len() / 2]).unwrap();
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid && report.chain_restarted, "{report:?}");
        assert_eq!((report.records_checked, report.torn_last_line), (0, Some(1)));

        std::fs::write(&path, &header).unwrap();
        let report = integrity_check_file(&path).unwrap();
        assert_eq!((report.chain_valid, report.chain_restarted, report.torn_last_line), (true, false, None), "only its newline is missing");
        for foreign in ["not a header", "{\"_type\":\"other\"", "{\"_type\":\"schema\"}"] {
            std::fs::write(&path, foreign).unwrap();
            let report = integrity_check_file(&path).unwrap();
            assert_eq!((report.chain_valid, report.break_at_line, report.torn_last_line), (false, Some(1), None), "{foreign}");
        }
    }

    /// A folder where a day file should be, so the case holds for root too. Why: #3737.
    #[test]
    #[serial_test::serial]
    fn a_day_file_that_cannot_be_read_fails_by_itself_and_hides_no_other() {
        let (dir, path) = torn_chain(2);
        std::fs::rename(&path, dir.path().join("2026-08-11.jsonl")).unwrap();
        std::fs::create_dir(dir.path().join("2026-08-10.jsonl")).unwrap();
        let prev = env::var("DARKMUX_AUDIT_DIR").ok();
        unsafe { env::set_var("DARKMUX_AUDIT_DIR", dir.path()) };
        let reports = integrity_check_all();
        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_AUDIT_DIR", v),
                None => env::remove_var("DARKMUX_AUDIT_DIR"),
            }
        }
        let reports = reports.unwrap();
        assert_eq!(reports.iter().map(|r| r.chain_valid).collect::<Vec<_>>(), [false, true]);
        assert!(reports[0].break_reason.as_deref().unwrap().contains("could not be read"), "{reports:?}");
        assert_eq!(crate::integrity::integrity_exit_code(&reports, &[]), 2);
    }

    /// Why: #899.
    #[test]
    fn headerless_record_without_newline_is_refused_not_set_aside() {
        let (_t, path) = torn_chain(1);
        let raw = std::fs::read_to_string(&path).unwrap();
        let record_line = raw.lines().nth(1).unwrap().to_string();
        std::fs::write(&path, record_line.as_bytes()).unwrap();
        let mut rec = minimal_record();
        rec.handle = "after".to_string();
        assert!(crate::integrity::audit_record_at(&rec, &path).is_err(), "must refuse to re-seed a chain");
        assert_eq!(std::fs::read(&path).unwrap(), record_line.as_bytes(), "file untouched");
        assert!(torn_sidecars(&path).is_empty(), "nothing set aside");
    }

    #[test]
    fn clean_tail_is_untouched_by_an_append() {
        let (_t, path) = torn_chain(3);
        let before = std::fs::read(&path).unwrap();
        append_one(&path, "after");
        let after = std::fs::read(&path).unwrap();
        assert!(after.starts_with(&before));
        assert!(torn_sidecars(&path).is_empty());
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid && report.torn_tails.is_empty());
    }

    /// Why: #3073.
    #[test]
    fn audit_append_windowed_read_on_large_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        for i in 0..6 {
            let mut rec = minimal_record();
            rec.handle = format!("rec-{i}-{}", "a".repeat(12_000));
            crate::integrity::audit_record_at(&rec, &path).unwrap();
        }
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size > 64 * 1024, "file must exceed 64 KiB: {size} bytes");

        append_one(&path, "tail-record");

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "{report:?}");
        assert_eq!(report.records_checked, 7);
        assert!(report.torn_tails.is_empty());
    }

    /// Why: #3073.
    #[test]
    fn torn_tail_on_large_file_is_recovered_and_chain_continues() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        for i in 0..6 {
            let mut rec = minimal_record();
            rec.handle = format!("rec-{i}-{}", "a".repeat(12_000));
            crate::integrity::audit_record_at(&rec, &path).unwrap();
        }
        let before_size = std::fs::metadata(&path).unwrap().len();
        assert!(before_size > 64 * 1024);

        let mut torn = std::fs::read(&path).unwrap();
        let half = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef {\"ts\":\"2025";
        torn.extend_from_slice(half);
        std::fs::write(&path, &torn).unwrap();

        append_one(&path, "after");

        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "chain must verify: {report:?}");
        assert_eq!(report.records_checked, 7);
        assert_eq!(torn_sidecars(&path).len(), 1);
        assert_eq!(report.torn_tails.len(), 1);
    }

    /// Why: #3088.
    #[test]
    fn audit_append_survives_window_starting_mid_character() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        for i in 0..12 {
            let mut rec = minimal_record();
            rec.handle = format!("rec-{i}-{}", "\u{e9}".repeat(12_000 + i));
            crate::integrity::audit_record_at(&rec, &path)
                .unwrap_or_else(|e| panic!("append {i} failed: {e:#}"));
        }
        assert!(std::fs::metadata(&path).unwrap().len() > 64 * 1024);
        append_one(&path, "ascii-retry");
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "{report:?}");
        assert_eq!(report.records_checked, 13);
    }

    /// Why: #3088.
    #[test]
    fn audit_append_ignores_invalid_bytes_before_the_window() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        for i in 0..8 {
            let mut rec = minimal_record();
            rec.handle = format!("rec-{i}-{}", "a".repeat(12_000));
            crate::integrity::audit_record_at(&rec, &path).unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() > 90 * 1024);
        bytes[5_000] = 0xFF;
        std::fs::write(&path, &bytes).unwrap();

        crate::integrity::audit_record_at(&minimal_record(), &path)
            .expect("append must read only the tail window");
    }

    const TAIL_WINDOW: usize = 64 * 1024;

    fn newlines_in_tail_window(path: &std::path::Path) -> usize {
        let bytes = std::fs::read(path).unwrap();
        bytes[bytes.len() - TAIL_WINDOW..].iter().filter(|&&b| b == b'\n').count()
    }

    fn append_handle_of_len(path: &std::path::Path, len: usize) {
        let mut rec = minimal_record();
        rec.handle = "a".repeat(len);
        crate::integrity::audit_record_at(&rec, path).unwrap();
    }

    fn last_line_hash_and_prev(path: &std::path::Path) -> (String, Option<String>) {
        let text = String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        let last = text.lines().last().unwrap();
        let (hash, json) = last.split_once(' ').unwrap();
        let rec: FlowRecord = serde_json::from_str(json).unwrap();
        (hash.to_string(), rec.prev_hash)
    }

    /// Why: #3088.
    #[test]
    fn audit_append_reads_the_whole_file_when_the_window_holds_one_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        append_handle_of_len(&path, 70_000);
        assert_eq!(newlines_in_tail_window(&path), 1, "premise: only the last record's newline is in the window");
        let (tail_hash, _) = last_line_hash_and_prev(&path);

        crate::integrity::audit_record_at(&minimal_record(), &path)
            .expect("a window with no complete line must fall back to the whole file");

        assert_eq!(last_line_hash_and_prev(&path).1, Some(tail_hash), "the new record chains onto the long one");
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid && report.records_checked == 2, "{report:?}");
    }

    /// Why: #3088.
    #[test]
    fn audit_append_stays_in_the_window_when_it_holds_exactly_two_newlines() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        for _ in 0..3 {
            append_handle_of_len(&path, 40_000);
        }
        assert_eq!(newlines_in_tail_window(&path), 2, "premise: exactly two newlines in the window");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[5_000] = 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let (tail_hash, _) = last_line_hash_and_prev(&path);

        crate::integrity::audit_record_at(&minimal_record(), &path)
            .expect("two newlines in the window must not send the append to the whole file");

        assert_eq!(last_line_hash_and_prev(&path).1, Some(tail_hash), "the new record chains onto the last one");
    }

    /// Why: #3088.
    #[test]
    fn audit_append_survives_a_window_that_starts_on_a_newline() {
        // A last line of 65,535 bytes puts the newline before it at exactly `file_len - 64 KiB`.
        let probe_dir = tempfile::tempdir().unwrap();
        let probe = probe_dir.path().join("probe.jsonl");
        append_one(&probe, "first");
        append_handle_of_len(&probe, 1_000);
        let probe_text = std::fs::read_to_string(&probe).unwrap();
        let probe_line_len = probe_text.lines().last().unwrap().len() + 1;
        let handle_len = 1_000 + (TAIL_WINDOW - 1) - probe_line_len;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        append_one(&path, "first");
        append_handle_of_len(&path, handle_len);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes[bytes.len() - TAIL_WINDOW], b'\n', "premise: the window starts on a newline");
        let (tail_hash, _) = last_line_hash_and_prev(&path);

        crate::integrity::audit_record_at(&minimal_record(), &path)
            .expect("a window starting on a newline must still yield the tail hash");

        assert_eq!(last_line_hash_and_prev(&path).1, Some(tail_hash));
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid && report.records_checked == 3, "{report:?}");
    }

    #[test]
    fn audit_append_refuses_a_last_line_without_a_hash_prefix() {
        for (label, handle_len, records) in [("small file", 10, 2), ("large file", 12_000, 6)] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("chain.jsonl");
            for _ in 0..records {
                append_handle_of_len(&path, handle_len);
            }
            let mut bytes = std::fs::read(&path).unwrap();
            bytes.extend_from_slice(b"not-a-hash {\"action\":\"forged\"}\n");
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(bytes.len() > TAIL_WINDOW, label == "large file", "premise: {label} takes its own read path");

            let err = crate::integrity::audit_record_at(&minimal_record(), &path)
                .expect_err(&format!("{label}: must not chain onto a line with no hash prefix"))
                .to_string();
            assert!(err.contains("lacks a valid `<hash> <json>` prefix"), "{label}: {err}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{label}: a refused append leaves the file alone");
        }
    }

    // Why: #1775.

    fn report(valid: bool) -> crate::integrity::IntegrityReport {
        crate::integrity::IntegrityReport {
            path: "x.jsonl".into(),
            records_checked: 1,
            chain_valid: valid,
            break_at_line: None,
            break_reason: None,
            writer_schema_version: None,
            torn_tails: Vec::new(),
            chain_restarted: false,
            torn_last_line: None,
        }
    }

    #[test]
    fn integrity_exit_code_is_zero_when_every_chain_verified() {
        let r = vec![report(true), report(true)];
        assert_eq!(crate::integrity::integrity_exit_code(&r, &[]), 0);
    }

    #[test]
    fn integrity_exit_code_is_two_for_a_genuine_break() {
        let r = vec![report(true), report(false)];
        assert_eq!(crate::integrity::integrity_exit_code(&r, &[]), 2);
    }

    #[test]
    fn integrity_exit_code_is_zero_for_no_files() {
        assert_eq!(crate::integrity::integrity_exit_code(&[], &[]), 0);
    }

    /// Why: #3987.
    #[test]
    fn a_missing_trail_is_one_auditing_should_have_written() {
        let dropped = [crate::integrity::DroppedAuditWrites { day: "d".into(), path: "x".into(), count: 1 }];
        assert!(crate::integrity::audit_trail_missing(&[], &[], true));
        assert!(!crate::integrity::audit_trail_missing(&[], &[], false), "auditing is off");
        assert!(!crate::integrity::audit_trail_missing(&[report(true)], &[], true), "there is a trail");
        assert!(!crate::integrity::audit_trail_missing(&[], &dropped, true), "a dropped write exits 3 instead");
    }

    #[test]
    fn integrity_exit_code_is_three_for_a_restart_or_a_dropped_write() {
        let restarted = crate::integrity::IntegrityReport { chain_restarted: true, ..report(true) };
        let dropped = [crate::integrity::DroppedAuditWrites { day: "2026-11-17".into(), path: "x".into(), count: 1 }];
        assert_eq!(crate::integrity::integrity_exit_code(&[report(true), restarted.clone()], &[]), 3);
        assert_eq!(crate::integrity::integrity_exit_code(&[report(true)], &dropped), 3);
        assert_eq!(crate::integrity::integrity_exit_code(&[], &dropped), 3, "a day with no audit file at all");
        assert_eq!(crate::integrity::integrity_exit_code(&[restarted, report(false)], &dropped), 2);
    }

    #[test]
    fn a_day_file_cut_to_zero_bytes_is_a_chain_restart() {
        let (_t, path) = torn_chain(3);
        after_a_timestamp_tick();
        std::fs::File::create(&path).unwrap();
        let before = integrity_check_file(&path).unwrap();
        assert!(before.chain_valid && before.chain_restarted, "an emptied file says so before any write: {before:?}");

        append_one(&path, "after");
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid, "{report:?}");
        assert_eq!(report.records_checked, 1);
        assert!(report.chain_restarted, "the reseed over an emptied file says so: {report:?}");
        assert_eq!(crate::integrity::integrity_exit_code(&[report], &[]), 3);

        after_a_timestamp_tick();
        std::fs::File::create(&path).unwrap();
        assert!(integrity_check_file(&path).unwrap().chain_restarted, "emptied again, beside the first restart's sidecar");
    }

    /// Linux stamps files from a coarse clock, so the fixture waits one tick.
    fn after_a_timestamp_tick() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    #[test]
    fn a_day_file_cut_to_whitespace_is_a_chain_restart() {
        let (_t, path) = torn_chain(2);
        std::fs::write(&path, b"\n\n").unwrap();
        assert!(integrity_check_file(&path).unwrap().chain_restarted);
        append_one(&path, "after");
        let report = integrity_check_file(&path).unwrap();
        assert!(report.chain_valid && report.chain_restarted, "{report:?}");
    }

    #[test]
    fn a_just_created_day_file_is_not_a_chain_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let created = tmp.path().join("created.jsonl");
        std::fs::File::create(&created).unwrap();
        let md = std::fs::metadata(&created).unwrap();
        assert!(md.created().is_ok(), "this filesystem records creation times, which the check relies on");
        assert!(!integrity_check_file(&created).unwrap().chain_restarted);
        append_one(&created, "first");
        let fresh = tmp.path().join("fresh.jsonl");
        append_one(&fresh, "first");
        for path in [&created, &fresh] {
            let report = integrity_check_file(path).unwrap();
            assert!(report.chain_valid && !report.chain_restarted, "{report:?}");
            assert!(torn_sidecars(path).is_empty(), "{report:?}");
        }
    }

    #[test]
    fn a_first_write_landing_during_a_check_is_not_a_chain_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fresh.jsonl");
        std::fs::File::create(&path).unwrap();
        let before_read = std::fs::metadata(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        append_one(&path, "first");
        assert!(!crate::integrity::lineless_file_was_cut(Some(&before_read), b""), "judged by the stat before the read");
        let after = std::fs::metadata(&path).unwrap();
        assert!(!crate::integrity::lineless_file_was_cut(Some(&after), b""), "a size that disagrees with the bytes read is not a cut file");
    }

    #[test]
    fn a_checker_racing_first_writes_never_reads_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..200 {
            let path = tmp.path().join(format!("race-{i}.jsonl"));
            std::fs::File::create(&path).unwrap();
            let writer = {
                let path = path.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_micros(50 * (i % 7) as u64));
                    append_one(&path, "first");
                })
            };
            let mut restarted = None;
            while restarted.is_none() {
                let report = integrity_check_file(&path).unwrap();
                if report.chain_restarted {
                    restarted = Some(report);
                } else if report.records_checked >= 1 {
                    break;
                }
            }
            writer.join().unwrap();
            assert!(restarted.is_none(), "file {i}: {restarted:?}");
        }
    }

    #[test]
    fn dropped_audit_writes_are_read_over_the_days_the_audit_trail_covers() {
        let flows = tempfile::tempdir().unwrap();
        let audit = tempfile::tempdir().unwrap();
        let crumb = r#"{"ts":"t","action":"audit.write_failed","category":"audit","level":"error"}"#;
        let mention = r#"{"ts":"t","action":"operator.note","handle":"audit.write_failed","payload":{"action":"audit.write_failed"}}"#;
        let write = |day: &str, lines: &[&str]| std::fs::write(flows.path().join(format!("{day}.jsonl")), lines.join("\n")).unwrap();
        write("2026-11-09", &[crumb]);
        // An undecodable line hides only itself. Why: #3988.
        let torn = [format!("{crumb}\n{mention}\nnot json\n").as_bytes(), b"\xff\xfe\n", crumb.as_bytes()].concat();
        std::fs::write(flows.path().join("2026-11-12.jsonl"), torn).unwrap();
        write("2026-11-14", &[mention]);
        write("2026-11-17", &[crumb]);
        std::fs::write(flows.path().join("notes.jsonl"), crumb).unwrap();

        let today_only = crate::integrity::dropped_audit_writes_in(flows.path(), audit.path(), "2026-11-17");
        assert_eq!(today_only.iter().map(|d| (d.day.as_str(), d.count)).collect::<Vec<_>>(), vec![("2026-11-17", 1)], "no audit files: today");

        std::fs::write(audit.path().join("2026-11-10.jsonl"), "").unwrap();
        let spanned = crate::integrity::dropped_audit_writes_in(flows.path(), audit.path(), "2026-11-17");
        assert_eq!(
            spanned.iter().map(|d| (d.day.as_str(), d.count)).collect::<Vec<_>>(),
            vec![("2026-11-12", 2), ("2026-11-17", 1)],
            "from the oldest audit day on, a day with no audit file of its own included, a day with none left out"
        );
        assert_eq!(spanned[0].path, flows.path().join("2026-11-12.jsonl").display().to_string());

        std::fs::write(audit.path().join("2026-11-30.jsonl"), "").unwrap();
        std::fs::remove_file(audit.path().join("2026-11-10.jsonl")).unwrap();
        let future = crate::integrity::dropped_audit_writes_in(flows.path(), audit.path(), "2026-11-17");
        assert_eq!(future.iter().map(|d| d.day.as_str()).collect::<Vec<_>>(), vec!["2026-11-17"], "an audit file dated later still covers today");
    }

    #[serial_test::serial]
    #[test]
    fn dropped_audit_writes_reads_this_processs_dirs() {
        let flows = tempfile::tempdir().unwrap();
        let audit = tempfile::tempdir().unwrap();
        let crumb = r#"{"ts":"t","action":"audit.write_failed","category":"audit","level":"error"}"#;
        std::fs::write(flows.path().join(format!("{}.jsonl", day_utc_now())), crumb).unwrap();
        let prev: Vec<(&str, Option<String>)> = ["DARKMUX_FLOWS_DIR", "DARKMUX_AUDIT_DIR"].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_FLOWS_DIR", flows.path());
            std::env::set_var("DARKMUX_AUDIT_DIR", audit.path());
        }
        let dropped = crate::integrity::dropped_audit_writes();
        unsafe {
            for (k, v) in prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(dropped.iter().map(|d| (d.day.clone(), d.count)).collect::<Vec<_>>(), vec![(day_utc_now(), 1)]);
    }

    /// Why: #1769.
    #[test]
    #[serial_test::serial]
    fn the_sink_refuses_to_extend_a_file_without_the_hash_format_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        let old_header = crate::integrity::schema_header_line().unwrap();
        let mut rec = minimal_record();
        rec.hash = Some("deadbeef".repeat(8));
        let old_line = serde_json::to_string(&rec).unwrap();
        let before = format!("{old_header}\n{old_line}\n{old_line}\n");
        std::fs::write(&path, &before).unwrap();

        let err = crate::integrity::audit_record_at(&minimal_record(), &path).unwrap_err().to_string();
        assert!(err.contains("not in the byte-hash format") && err.contains("archive"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "a refused write leaves the file alone");
    }

    #[test]
    #[serial_test::serial]
    fn a_header_naming_another_hash_format_is_reported_with_that_name() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        let header = serde_json::json!({"_type": "schema", "version": "2.0.0", "hash_format": "future-v9"});
        std::fs::write(&path, format!("{header}\nanything\n")).unwrap();
        let report = integrity_check_file(&path).unwrap();
        assert!(!report.chain_valid);
        assert_eq!((report.break_at_line, report.records_checked), (Some(1), 0));
        let reason = report.break_reason.unwrap();
        assert!(reason.contains("future-v9") && reason.contains("prefix-blake3-v1"), "{reason}");
    }

    /// Why: #1769.
    #[test]
    #[serial_test::serial]
    fn a_header_without_the_hash_format_marker_is_not_verified() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("chain.jsonl");
        let old_header = crate::integrity::schema_header_line().unwrap();
        let mut rec = minimal_record();
        rec.hash = Some("deadbeef".repeat(8));
        let old_line = serde_json::to_string(&rec).unwrap();
        std::fs::write(&path, format!("{old_header}\n{old_line}\n")).unwrap();

        let report = integrity_check_file(&path).unwrap();
        assert!(!report.chain_valid, "an unrecognized format must not read as verified: {report:?}");
        assert_eq!(report.break_at_line, Some(1));
        assert_eq!(report.records_checked, 0);
        let reason = report.break_reason.expect("the break names why");
        assert!(reason.contains("hash_format") && reason.contains("Archive"), "{reason}");
    }


    /// Why: #2310, contract 5.
    #[test]
    fn a_mission_grow_record_from_a_newer_writer_still_parses() {
        let raw = serde_json::json!({
            "ts": "2026-09-05T00:00:00Z",
            "level": "info",
            "category": "mission",
            "tier": "local",
            "stage": "dispatch",
            "action": "mission.grow",
            "handle": "review",
            "schema_version": "1.41.0",
            "an_unknown_top_level_key": 7,
            "payload": {
                "phase": "m-review",
                "task_template": "unit-swallowed-error",
                "from": "plan-swallowed-error",
                "source": "m-plan-swallowed-error-step",
                "items": 0,
                "minted": [],
                "reason": "producer_errored",
                "producer_step": "m-plan-swallowed-error-step",
                "producer_status": "error",
                "a_key_no_reader_knows": true
            }
        });
        let rec: FlowRecord = serde_json::from_value(raw).expect(
            "an older/newer reader must still parse a mission.grow record — the payload is \
             free-form and every added field is optional",
        );
        assert_eq!(rec.action, crate::FlowAction::MissionGrow);
        let payload = serde_json::to_value(rec.payload.expect("the record carries its payload")).unwrap();
        assert_eq!(payload["producer_status"], serde_json::json!("error"));
        assert_eq!(payload["reason"], serde_json::json!("producer_errored"));
    }

}
