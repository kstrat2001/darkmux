//! The one owner of what a caller that is neither this machine nor a token holder may not read.
//! Why: #3072 (every read route), #3073 (streamed), #3157 (panels).

use axum::extract::{ConnectInfo, Request};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use darkmux_types::url_authority::UrlAuthority;
use crate::redaction_stream::StreamRedactor;
use darkmux_types::panel_audience::{Withheld, WITHHELD};
use std::net::SocketAddr;

pub(crate) const ADDRESS_HIDDEN: &str = "(address hidden)";
/// Bounds staleness for what the cache key misses: the hub, the machine id, a repointed symlink. Why: #3073.
const REDACTION_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Machine ids and names are public (a 400 for a bad opt lists them); only the address behind one is private.
/// Why: #3072.
pub(crate) struct Redaction {
    /// Longest first within each kind.
    needles: Vec<Needle>,
}

/// Why: #3073.
#[derive(Clone, PartialEq, Eq)]
struct CacheKey {
    roster: Option<(std::time::SystemTime, u64)>,
    home: Option<String>,
    darkmux_home: Option<String>,
}

impl CacheKey {
    fn current() -> Self {
        let roster = std::fs::metadata(darkmux_fleet::roster_path()).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        Self { roster, home: std::env::var("HOME").ok(), darkmux_home: std::env::var("DARKMUX_HOME").ok() }
    }
}

/// Why: #3073.
#[derive(Default)]
struct RedactionCache {
    entry: Option<(CacheKey, std::time::Instant, std::sync::Arc<Redaction>)>,
}

impl RedactionCache {
    fn get(&mut self, key: CacheKey, now: std::time::Instant, derive: impl FnOnce() -> Redaction) -> std::sync::Arc<Redaction> {
        if let Some((k, at, r)) = &self.entry {
            if *k == key && now.saturating_duration_since(*at) < REDACTION_CACHE_TTL {
                return r.clone();
            }
        }
        let r = std::sync::Arc::new(derive());
        self.entry = Some((key, now, r.clone()));
        r
    }
}

static REDACTION_CACHE: std::sync::Mutex<Option<RedactionCache>> = std::sync::Mutex::new(None);

impl Redaction {
    pub(crate) fn derive_cached() -> std::sync::Arc<Self> {
        let key = CacheKey::current();
        let mut guard = REDACTION_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        guard.get_or_insert_with(RedactionCache::default).get(key, std::time::Instant::now(), Self::derive)
    }
}

struct Needle {
    #[cfg(test)]
    text: String,
    lower: String,
    with: &'static str,
    /// A bare label is a host fact only where it addresses (`://studio`, `studio:8765`), so "LM Studio" survives.
    /// Why: #3072.
    bare: bool,
}

impl Needle {
    fn address(a: &str) -> Self {
        let bare = !a.contains(['.', ':']);
        Self { #[cfg(test)] text: a.to_string(), lower: a.to_ascii_lowercase(), with: ADDRESS_HIDDEN, bare }
    }

    fn path(d: &str, with: &'static str) -> Self {
        Self { #[cfg(test)] text: d.to_string(), lower: d.to_ascii_lowercase(), with, bare: false }
    }
}

impl Redaction {
    /// An unreadable roster hides nothing it cannot name, and the caller still gets no `stderr_tail`. Why: #3072.
    pub(crate) fn derive() -> Self {
        let roster = darkmux_fleet::load_roster().ok();
        let machines: Vec<(&str, &str)> =
            roster.iter().flat_map(|r| r.machines.values().map(|m| (m.id.as_str(), m.address.as_str()))).collect();
        let mut public: Vec<String> = Vec::new();
        for m in roster.iter().flat_map(|r| r.machines.values()) {
            public.extend(m.current_name.clone());
        }
        public.extend(darkmux_flow::resolve_machine_id());
        let hub = darkmux_flow::redis_url().and_then(|u| url_host(u.expose_for_probe()));
        let home = std::env::var("HOME").ok();
        let darkmux_home = std::env::var("DARKMUX_HOME").ok();
        let hub = hub.filter(|h| !public.iter().any(|p| p.eq_ignore_ascii_case(h)));
        let configured = outside_the_homes([config_values(), given_locations()].concat()).into_iter().filter(|l| l.starts_with('/')).collect();
        Self::build(&machines, &public, hub, home, darkmux_home).withholding(configured)
    }

    /// Read as the panels read them, as given and resolved. Why: #3752.
    fn withholding(mut self, dirs: Vec<String>) -> Self {
        let dirs = dirs.into_iter().flat_map(|d| path_forms(Some(d)));
        self.needles.extend(dirs.map(|d| Needle::path(&d, WITHHELD)));
        self
    }

    /// `machines` is `(id, address)`; `public` are further machine names.
    #[cfg(test)]
    pub(crate) fn from_parts(
        machines: &[(&str, &str)],
        public: &[String],
        home: Option<String>,
        darkmux_home: Option<String>,
    ) -> Self {
        Self::build(machines, public, None, home, darkmux_home)
    }

    fn build(
        machines: &[(&str, &str)],
        public: &[String],
        hub: Option<String>,
        home: Option<String>,
        darkmux_home: Option<String>,
    ) -> Self {
        let is_public = |s: &str| {
            machines.iter().any(|(id, _)| id.eq_ignore_ascii_case(s)) || public.iter().any(|p| p.eq_ignore_ascii_case(s))
        };
        let mut all: Vec<String> = Vec::new();
        for addr in machines.iter().map(|(_, a)| a.trim()).filter(|a| !a.is_empty()) {
            if !is_public(addr) {
                all.push(addr.to_string());
            }
            if let Some(host) = darkmux_types::panel_audience::address_host(addr).filter(|h| !is_public(h)) {
                all.push(host.to_string());
            }
        }
        all.extend(hub);
        all.sort_by_key(|a| std::cmp::Reverse(a.len()));
        all.dedup();
        let homes = path_forms(home);
        let mut dirs: Vec<(String, &'static str)> = homes.iter().cloned().map(|h| (h, "~")).collect();
        // At a path boundary: `/Users/kainx/dm` is not inside `/Users/kain`.
        for dh in path_forms(darkmux_home) {
            let inside = homes.iter().any(|h| dh == *h || dh.starts_with(&format!("{h}/")));
            if !inside {
                dirs.push((dh, "$DARKMUX_HOME"));
            }
        }
        dirs.sort_by_key(|(d, _)| std::cmp::Reverse(d.len()));
        let mut seen = std::collections::HashSet::new();
        dirs.retain(|(d, _)| seen.insert(d.clone()));
        let needles = all
            .iter()
            .map(|a| Needle::address(a))
            .chain(dirs.into_iter().map(|(d, with)| Needle::path(&d, with)))
            .collect();
        Self { needles }
    }
}

/// `/tmp` is `/private/tmp` on macOS, and a verb may print either.
fn path_forms(dir: Option<String>) -> Vec<String> {
    let given = dir.map(|d| d.trim_end_matches('/').to_string()).filter(|d| d.len() > 1);
    let canon = given
        .as_deref()
        .and_then(|g| std::fs::canonicalize(g).ok())
        .map(|c| c.to_string_lossy().trim_end_matches('/').to_string())
        .filter(|c| c.len() > 1);
    let mut all: Vec<String> = given.into_iter().chain(canon).collect();
    all.dedup();
    all
}

/// The directories this process's routers were given, which `--lab-dir` names and no config does. Why: #3752.
static SERVED_DIRS: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

pub(crate) fn withhold_served_dir(dir: &std::path::Path) {
    SERVED_DIRS.lock().unwrap_or_else(|p| p.into_inner()).insert(dir.to_string_lossy().into_owned());
}

/// What `config.json` holds that no viewer but this machine reads.
fn config_values() -> Vec<String> {
    let path = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config;
    let config: Option<serde_json::Value> = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok());
    config.map(|c| darkmux_types::panel_audience::config_scrub_values(&c)).unwrap_or_default()
}

fn given_locations() -> Vec<String> {
    let mut all = darkmux_types::config_access::resolved_locations();
    all.extend(darkmux_lab::lab::registry::fixture_locations());
    all.extend(SERVED_DIRS.lock().unwrap_or_else(|p| p.into_inner()).iter().cloned());
    all
}

/// A match touching one is part of a longer word (`mac` in `macos`, `/Users/kain` in `/Users/kainx`).
fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// A `.` continues a word only when a word character follows it (`.net` in `host.net`).
fn continues_forward(rest: &str) -> bool {
    let mut it = rest.chars();
    match it.next() {
        Some('.') => it.next().is_some_and(word_char),
        Some(c) => word_char(c),
        None => false,
    }
}

fn continues_backward(before: &str) -> bool {
    let mut it = before.chars().rev();
    match it.next() {
        Some('.') => it.next().is_some_and(word_char),
        Some(c) => word_char(c),
        None => false,
    }
}

/// The same authority parser the flow redactor uses, so a password holding `#`, `/` or `?` cannot hide the host. Why: #3074.
fn url_host(url: &str) -> Option<String> {
    let hostport = UrlAuthority::parse(url)?.hostport();
    let host = darkmux_types::panel_audience::address_host(hostport).unwrap_or(hostport);
    (!host.is_empty()).then(|| host.to_string())
}

fn find_ci(text: &str, needle: &str) -> Vec<usize> {
    let (t, n) = (text.as_bytes(), needle.as_bytes());
    let mut out = Vec::new();
    let Some(&first) = n.first() else { return out };
    let mut i = 0;
    while i + n.len() <= t.len() {
        if t[i].to_ascii_lowercase() == first && t[i..i + n.len()].eq_ignore_ascii_case(n) {
            out.push(i);
            i += n.len();
        } else {
            i += 1;
        }
    }
    out
}

struct Span {
    start: usize,
    end: usize,
    with: &'static str,
}

/// Unlike [`word_char`], `-` is a boundary (`ip-100.64.7.8`). Why: #3072.
fn word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn word_continues_at(b: &[u8], at: usize) -> bool {
    match b.get(at) {
        Some(b'.') => b.get(at + 1).is_some_and(|c| word_byte(*c)),
        Some(c) => word_byte(*c),
        None => false,
    }
}

fn parse_v4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for slot in &mut out {
        let p = parts.next().filter(|p| !p.is_empty() && p.len() <= 3)?;
        *slot = p.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Private or tailnet ranges, or a URL authority or `host:port` position; never loopback or `0.x`.
/// Why: #3072.
fn v4_is_host_fact(o: [u8; 4], text: &str, start: usize, end: usize) -> bool {
    if o[0] == 127 || o[0] == 0 {
        return false;
    }
    let private = o[0] == 10
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 169 && o[1] == 254);
    private || text[..start].ends_with("://") || text[..start].ends_with('@') || followed_by_port(&text[end..])
}

fn followed_by_port(rest: &str) -> bool {
    rest.strip_prefix(':').is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
}

fn ipv4_spans(text: &str, out: &mut Vec<Span>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
            i += 1;
        }
        let mut end = i;
        while end > start && b[end - 1] == b'.' {
            end -= 1;
        }
        if (start > 0 && word_byte(b[start - 1])) || word_continues_at(b, end) {
            continue;
        }
        if parse_v4(&text[start..end]).is_some_and(|o| v4_is_host_fact(o, text, start, end)) {
            out.push(Span { start, end, with: ADDRESS_HIDDEN });
        }
    }
}

/// Unique-local (tailnet), global unicast and link-local; loopback and unspecified stay visible. Why: #3072.
fn v6_is_host_fact(a: std::net::Ipv6Addr) -> bool {
    let first = a.segments()[0];
    (0xfc00..=0xfdff).contains(&first) || (0x2000..=0x3fff).contains(&first) || (0xfe80..=0xfebf).contains(&first)
}

fn ipv6_spans(text: &str, out: &mut Vec<Span>) {
    if !text.contains("::") && text.matches(':').count() < 7 {
        return;
    }
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !(b[i].is_ascii_hexdigit() || b[i] == b':') {
            i += 1;
            continue;
        }
        let start = i;
        i += b[i..].iter().take_while(|c| c.is_ascii_hexdigit() || **c == b':').count();
        if b.get(i).is_some_and(|c| word_byte(*c)) {
            continue;
        }
        let glued = start > 0 && word_byte(b[start - 1]);
        if let Some(mut span) = v6_in_run(text, start, i, glued) {
            if span.end == i {
                span.end += zone_len(&b[i..]);
                i = span.end;
            }
            out.push(span);
        }
    }
}

/// A zone names this machine's interface, so it goes with the address. Why: #2925.
fn zone_len(rest: &[u8]) -> usize {
    if rest.first() != Some(&b'%') {
        return 0;
    }
    let zone = rest[1..].iter().take_while(|c| c.is_ascii_alphanumeric() || matches!(**c, b'_' | b'-')).count();
    if zone > 0 { 1 + zone } else { 0 }
}

/// The whole run, then each suffix after a `:`, because a label's own letters can be hex digits (`bad:fd7a::1`).
/// Why: #3072.
fn v6_in_run(text: &str, start: usize, end: usize, glued: bool) -> Option<Span> {
    let run = &text[start..end];
    let from_colons = run.match_indices(':').map(|(i, _)| i + 1);
    let offsets = (!glued).then_some(0).into_iter().chain(from_colons);
    for off in offsets {
        let cand = &run[off..];
        for t in [cand, cand.strip_suffix(':').unwrap_or(cand)] {
            if t.parse::<std::net::Ipv6Addr>().is_ok_and(v6_is_host_fact) {
                return Some(Span { start: start + off, end: start + off + t.len(), with: ADDRESS_HIDDEN });
            }
        }
    }
    None
}

/// Bounds how far a tailnet name's labels are read back, so each match is linear. Why: #3756.
const MAX_DNS_NAME: usize = 253;

fn tailnet_name_spans(text: &str, out: &mut Vec<Span>) {
    // Read back no further than the previous name and at most a DNS name's length, so each byte is read once.
    // Why: #3756.
    let mut covered = 0;
    for dot in find_ci(text, ".ts.net") {
        let end = dot + ".ts.net".len();
        if continues_forward(&text[end..]) {
            continue;
        }
        let floor = covered.max(dot.saturating_sub(MAX_DNS_NAME));
        let label = text.as_bytes()[floor..dot].iter().rev().take_while(|c| c.is_ascii_alphanumeric() || **c == b'.' || **c == b'-').count();
        let start = after_escape(text.as_bytes(), dot - label).min(dot);
        if start < dot {
            out.push(Span { start, end, with: ADDRESS_HIDDEN });
            covered = end;
        }
    }
}

/// So an escape is never split (a name right after `\n` starts after the `n`). Why: #3756.
fn after_escape(b: &[u8], at: usize) -> usize {
    match at.checked_sub(1).filter(|&i| b[i] == b'\\').and_then(|i| decode_escape(&b[i..], true)) {
        Some((_, len)) => at - 1 + len,
        None => at,
    }
}

/// Another account's home reads `~` too, so a path written on another machine hides its account name. Why: #3072.
fn home_spans(text: &str, out: &mut Vec<Span>) {
    if !text.contains('/') {
        return;
    }
    for prefix in ["/users/", "/var/home/", "/home/"] {
        for i in find_ci(text, prefix) {
            if continues_backward(&text[..i]) {
                continue;
            }
            let from = i + prefix.len();
            let name = text[from..].bytes().take_while(|c| c.is_ascii_alphanumeric() || matches!(*c, b'.' | b'_' | b'-')).count();
            let name = text[from..from + name].trim_end_matches('.').len();
            if name > 0 {
                out.push(Span { start: i, end: from + name, with: "~" });
            }
        }
    }
    for i in find_ci(text, "/root") {
        if !continues_backward(&text[..i]) && !continues_forward(&text[i + 5..]) {
            out.push(Span { start: i, end: i + 5, with: "~" });
        }
    }
}

fn needle_spans(text: &str, n: &Needle, out: &mut Vec<Span>) {
    for start in find_ci(text, &n.lower) {
        let end = start + n.lower.len();
        if continues_backward(&text[..start]) || continues_forward(&text[end..]) {
            continue;
        }
        // Why: #3072.
        if n.bare && !(text[..start].ends_with("://") || text[..start].ends_with('@') || followed_by_port(&text[end..])) {
            continue;
        }
        out.push(Span { start, end, with: n.with });
    }
}

/// Earliest first, the longer of two starting together; a span inside an earlier one is dropped, one running past it extends it.
fn apply_spans<'a>(text: &'a str, mut spans: Vec<Span>) -> std::borrow::Cow<'a, str> {
    if spans.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    spans.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for s in spans.iter() {
        // Why: #3756.
        if s.start < at {
            at = at.max(s.end);
            continue;
        }
        out.push_str(&text[at..s.start]);
        out.push_str(s.with);
        at = s.end;
    }
    out.push_str(&text[at..]);
    std::borrow::Cow::Owned(out)
}

/// Matches the text as written and every decoded layer, mapping spans back, so escaping can only add to what is hidden.
/// Why: #3748, #3750, #3756.
pub(crate) fn redact_text<'a>(text: &'a str, r: &Redaction) -> std::borrow::Cow<'a, str> {
    let mut spans = fact_spans(text, r);
    let octal = unescape_layers(text, true);
    layer_spans(&octal, r, &mut spans);
    // `\0` then digits is octal in C and NUL then digits in Rust Debug: both readings are matched. Why: #3756.
    if std::iter::once(text).chain(octal.iter().map(|l| l.text.as_str())).any(has_octal_escape) {
        layer_spans(&unescape_layers(text, false), r, &mut spans);
    }
    apply_spans(text, spans)
}

fn layer_spans(layers: &[Unescaped], r: &Redaction, out: &mut Vec<Span>) {
    for k in 0..layers.len() {
        let found = fact_spans(&layers[k].text, r);
        out.extend(found.into_iter().map(|s| to_original(&layers[..=k], s)));
    }
}

fn has_octal_escape(text: &str) -> bool {
    text.as_bytes().windows(2).any(|w| w[0] == b'\\' && (b'0'..=b'7').contains(&w[1]))
}

/// Decoding stops at a fixpoint; this bounds the cost at this many linear passes. Why: #3756.
const MAX_UNESCAPE_PASSES: usize = 16;

/// The byte budget bounds the work by size, so a text crafted to keep every layer long gets few layers.
/// Why: #3756.
fn unescape_layers(text: &str, octal: bool) -> Vec<Unescaped> {
    let budget = UNESCAPE_BUDGET_FACTOR * text.len() + UNESCAPE_BUDGET_FLOOR;
    let (mut layers, mut spent): (Vec<Unescaped>, usize) = (Vec::new(), 0);
    while layers.len() < MAX_UNESCAPE_PASSES {
        let Some(next) = Unescaped::pass(layers.last().map_or(text, |l| l.text.as_str()), octal) else { break };
        spent += next.text.len();
        if spent > budget {
            break;
        }
        layers.push(next);
    }
    layers
}

/// Keeps redaction linear in the text's length. Why: #3756.
const UNESCAPE_BUDGET_FACTOR: usize = 4;
const UNESCAPE_BUDGET_FLOOR: usize = 64 * 1024;

fn to_original(layers: &[Unescaped], mut s: Span) -> Span {
    for layer in layers.iter().rev() {
        s.start = layer.to_source(s.start);
        s.end = layer.to_source(s.end);
    }
    s
}

/// A terminal escape sequence is a boundary, so the `m` ending a color code is not part of the next word.
/// Why: #3756.
fn fact_spans(text: &str, r: &Redaction) -> Vec<Span> {
    let mut spans = Vec::new();
    let (mut run, mut i) = (0, 0);
    while let Some(off) = text[i..].find(['\x1b', '\u{9b}']) {
        let at = i + off;
        run_spans(&text[run..at], run, r, &mut spans);
        i = at + terminal_escape_len(&text[at..]);
        run = i;
    }
    run_spans(&text[run..], run, r, &mut spans);
    spans
}

fn terminal_escape_len(rest: &str) -> usize {
    let b = rest.as_bytes();
    if rest.starts_with('\u{9b}') || b.get(1) == Some(&b'[') {
        return csi_len(&b[2..]) + 2;
    }
    match b.get(1) {
        Some(b'(' | b')' | b'*' | b'+') if b.get(2).is_some_and(u8::is_ascii_alphanumeric) => 3,
        Some(c) if (0x40..=0x5f).contains(c) => 2,
        _ => 1,
    }
}

/// 0 when the CSI does not end in a final byte, so only the introducer is a boundary.
fn csi_len(body: &[u8]) -> usize {
    let params = body.iter().take_while(|c| (0x30..=0x3f).contains(*c)).count();
    match body.get(params) {
        Some(c) if (0x40..=0x7e).contains(c) => params + 1,
        _ => 0,
    }
}

fn run_spans(text: &str, at: usize, r: &Redaction, out: &mut Vec<Span>) {
    // Every host fact has a `.`, `:`, `/` or `@` in or beside it, unless a renderer cut it short with `…`.
    // Why: #3157.
    if text.len() < 4 || !(text.bytes().any(|b| matches!(b, b'.' | b':' | b'/' | b'@')) || text.contains(CUT)) {
        return;
    }
    let mut spans = Vec::new();
    if text.contains('.') {
        ipv4_spans(text, &mut spans);
        tailnet_name_spans(text, &mut spans);
    }
    if text.contains(':') {
        ipv6_spans(text, &mut spans);
    }
    home_spans(text, &mut spans);
    for n in &r.needles {
        needle_spans(text, n, &mut spans);
    }
    if text.contains(CUT) {
        cut_needle_spans(text, r, &mut spans);
        cut_tailnet_spans(text, &mut spans);
    }
    out.extend(spans.into_iter().map(|s| Span { start: s.start + at, end: s.end + at, with: s.with }));
}

/// For matching only; a non-ASCII character decodes to [`NON_ASCII`], so the text stays UTF-8. Why: #3756.
struct Unescaped {
    text: String,
    shifts: Vec<(usize, usize)>,
}

impl Unescaped {
    fn pass(source: &str, octal: bool) -> Option<Self> {
        let b = source.as_bytes();
        if !b.iter().any(|c| matches!(c, b'\\' | b'%' | b'^')) {
            return None;
        }
        let (mut out, mut shifts, mut i, mut extra) = (Vec::with_capacity(b.len()), Vec::new(), 0, 0);
        while i < b.len() {
            match decode_escape(&b[i..], octal) {
                Some((byte, len)) => {
                    extra += len - 1;
                    shifts.push((out.len(), extra));
                    out.push(byte);
                    i += len;
                }
                None => {
                    out.push(b[i]);
                    i += 1;
                }
            }
        }
        let text = String::from_utf8(out).ok()?;
        (!shifts.is_empty()).then_some(Self { text, shifts })
    }

    fn to_source(&self, i: usize) -> usize {
        let k = self.shifts.partition_point(|&(d, _)| d < i);
        i + k.checked_sub(1).map_or(0, |k| self.shifts[k].1)
    }
}

fn decode_escape(rest: &[u8], octal: bool) -> Option<(u8, usize)> {
    match rest {
        [b'\\', after @ ..] => backslash_escape(after, octal).map(|(c, n)| (c, n + 1)),
        [b'%', hex @ ..] => ascii_from_hex(hex.get(..2)?).map(|c| (c, 3)),
        [b'^', c @ (b'@'..=b'_' | b'?'), ..] => Some((if *c == b'?' { 0x7f } else { c - b'@' }, 2)),
        _ => None,
    }
}

fn backslash_escape(after: &[u8], octal: bool) -> Option<(u8, usize)> {
    if octal {
        if let Some(c) = octal_escape(after) {
            return Some((c, 3));
        }
    }
    match after {
        [b'u', b'{', rest @ ..] => braced_hex(rest).map(|(c, n)| (c, n + 2)),
        [b'u', hex @ ..] => ascii_from_hex(hex.get(..4)?).map(|c| (c, 5)),
        [b'x', hex @ ..] => ascii_from_hex(hex.get(..2)?).map(|c| (c, 3)),
        [c, ..] => short_escape(*c).map(|byte| (byte, 1)),
        [] => None,
    }
}

fn braced_hex(rest: &[u8]) -> Option<(u8, usize)> {
    let close = rest.iter().take(7).position(|c| *c == b'}').filter(|n| *n > 0)?;
    ascii_from_hex(&rest[..close]).map(|c| (c, close + 1))
}

fn octal_escape(after: &[u8]) -> Option<u8> {
    let digits = after.get(..3).filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)))?;
    let v = digits.iter().fold(0u32, |v, c| v * 8 + u32::from(c - b'0'));
    Some(ascii_or_boundary(v))
}

fn short_escape(c: u8) -> Option<u8> {
    const ESCAPES: [(u8, u8); 12] = [
        (b'n', b'\n'), (b't', b'\t'), (b'r', b'\r'), (b'b', 0x08), (b'f', 0x0c), (b'v', 0x0b),
        (b'a', 0x07), (b'0', 0x00), (b'e', 0x1b), (b'"', b'"'), (b'\\', b'\\'), (b'/', b'/'),
    ];
    ESCAPES.iter().find(|(letter, _)| *letter == c).map(|(_, byte)| *byte)
}

fn ascii_from_hex(digits: &[u8]) -> Option<u8> {
    let s = std::str::from_utf8(digits).ok()?;
    let v = u32::from_str_radix(s, 16).ok().filter(|_| s.bytes().all(|c| c.is_ascii_hexdigit()))?;
    Some(ascii_or_boundary(v))
}

/// A separator, so an escaped non-ASCII character never reads as the letters of its escape. Why: #3756.
const NON_ASCII: u8 = 0x1f;

fn ascii_or_boundary(v: u32) -> u8 {
    u8::try_from(v).ok().filter(u8::is_ascii).unwrap_or(NON_ASCII)
}

const CUT: char = '…';

/// What a truncating renderer leaves still names it; a bare host is a fact only where it addresses. Why: #3157.
fn cut_needle_spans(text: &str, r: &Redaction, out: &mut Vec<Span>) {
    for n in r.needles.iter().filter(|n| !n.bare) {
        for (start, end) in darkmux_types::panel_audience::cut_spans(text, &n.lower) {
            out.push(Span { start, end, with: n.with });
        }
    }
}

/// The span covers the name's letters on both sides of the `…`, never a `:port` after it. Why: #3157.
fn cut_tailnet_spans(text: &str, out: &mut Vec<Span>) {
    let name_byte = |c: &u8| c.is_ascii_alphanumeric() || matches!(*c, b'.' | b'-');
    let b = text.as_bytes();
    for (e, _) in text.match_indices(CUT) {
        let head = b[..e].iter().rev().take_while(|c| name_byte(c)).count();
        let after = e + CUT.len_utf8();
        let tail = b[after..].iter().take_while(|c| name_byte(c)).count();
        let (h, t) = (text[e - head..e].to_ascii_lowercase(), text[after..after + tail].to_ascii_lowercase());
        let middle = t.ends_with("s.net") && (head > 0 || t.contains(".ts.net"));
        let end_cut = tail == 0 && h.contains('.') && [".t", ".ts", ".ts.", ".ts.n", ".ts.ne"].iter().any(|s| h.ends_with(s));
        if middle || end_cut {
            out.push(Span { start: e - head, end: after + tail, with: ADDRESS_HIDDEN });
        }
    }
}

/// Only SGR and OSC 8 survive; a malformed escape loses only its introducer, so what follows is redacted
/// as text (`\x1b[/Users/kain` must not be eaten as `\x1b[/U`). Why: #3072.
fn classify_escape(rest: &str, r: &Redaction, w: &Withheld) -> (usize, String) {
    let bytes = rest.as_bytes();
    if rest.starts_with('\u{9b}') {
        return csi(rest, 2);
    }
    match bytes.get(1) {
        Some(b'[') => csi(rest, 2),
        Some(b']') => osc(rest, r, w),
        Some(b'(' | b')' | b'*' | b'+') if bytes.get(2).is_some_and(u8::is_ascii_alphanumeric) => (3, String::new()),
        _ => (1, String::new()),
    }
}

fn csi(rest: &str, intro: usize) -> (usize, String) {
    let body = &rest.as_bytes()[intro..];
    let params = body.iter().take_while(|b| b.is_ascii_digit() || **b == b';' || **b == b':').count();
    match body.get(params) {
        Some(b'm') => (intro + params + 1, format!("\x1b[{}m", &rest[intro..intro + params])),
        Some(b) if (0x40..=0x7e).contains(b) => (intro + params + 1, String::new()),
        _ => (intro, String::new()),
    }
}

/// Its target is dropped when it names a host fact or a withheld value. Why: #2925.
fn osc(rest: &str, r: &Redaction, w: &Withheld) -> (usize, String) {
    let body = &rest[2..];
    let bel = body.find('\x07').map(|p| (p, 1));
    let st = body.find("\x1b\\").map(|p| (p, 2));
    let Some((end, term_len)) = [bel, st].into_iter().flatten().min_by_key(|(p, _)| *p) else {
        return (2, String::new());
    };
    let consumed = 2 + end + term_len;
    let Some((_params, target)) = body[..end].strip_prefix("8;").and_then(|l| l.split_once(';')) else {
        return (consumed, String::new());
    };
    let hidden = target.chars().any(char::is_control) || redact_text(target, r) != target || w.hits(target);
    (consumed, format!("\x1b]8;;{}\x1b\\", if hidden { "" } else { target }))
}

/// Split into escapes and plain runs first, so an escape boundary is a token boundary (panel children are forced
/// to color). Why: #3072.
pub(crate) fn redact_panel_stdout(text: &str, r: &Redaction, w: &Withheld) -> String {
    let redact_run = |run: &str| w.scrub(&redact_text(run, r));
    let mut out = String::with_capacity(text.len());
    let mut run_start = 0;
    let mut i = 0;
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap_or(' ');
        if ch != '\x1b' && ch != '\u{9b}' {
            i += ch.len_utf8();
            continue;
        }
        out.push_str(&redact_run(&text[run_start..i]));
        let (consumed, kept) = classify_escape(&text[i..], r, w);
        out.push_str(&kept);
        i += consumed;
        run_start = i;
    }
    out.push_str(&redact_run(&text[run_start..]));
    out
}

/// Every location, endpoint and credential pointer this machine is configured with, read as the verbs read it.
/// A value spelled like a public name is never withheld. Why: #3157, #2925.
pub fn panel_withheld() -> Withheld {
    let path_str = |p: std::path::PathBuf| p.to_string_lossy().to_string();
    let mut locations = given_locations();
    locations.extend(darkmux_flow::redis_url().map(|u| u.expose_for_probe().to_string()));
    for d in [std::env::temp_dir(), std::env::temp_dir().canonicalize().unwrap_or_default()] {
        locations.push(path_str(d));
    }

    let mut public: Vec<String> = Vec::new();
    if let Ok(roster) = darkmux_fleet::load_roster() {
        for m in roster.machines.values() {
            public.push(m.id.clone());
            public.extend(m.current_name.clone());
        }
    }
    public.extend(darkmux_flow::resolve_machine_id());

    let credentials = registry_sets(&mut locations, &mut public);
    let outside = outside_the_homes;
    // Why: #2925.
    let bad_enum = darkmux_types::config_enum::bad_values().into_iter().map(|b| b.raw);
    Withheld::from_values(outside(config_values()))
        .merged(Withheld::from_locations(outside(locations)))
        .merged(Withheld::from_values(credentials))
        .merged(Withheld::from_values(outside(bad_enum.collect())))
        .sparing(&public)
}

fn registry_sets(locations: &mut Vec<String>, public: &mut Vec<String>) -> Vec<String> {
    let mut credentials: Vec<String> = Vec::new();
    let Some(reg_path) = darkmux_profiles::profiles::registry_path(None) else { return credentials };
    locations.push(reg_path.to_string_lossy().to_string());
    let registry: Option<serde_json::Value> =
        std::fs::read_to_string(&reg_path).ok().and_then(|t| serde_json::from_str(&t).ok());
    let Some(registry) = registry else { return credentials };
    for section in ["profiles", "endpoints"] {
        public.extend(registry.get(section).and_then(|m| m.as_object()).into_iter().flat_map(|m| m.keys().cloned()));
    }
    for ep in registry.get("endpoints").and_then(|e| e.as_object()).into_iter().flat_map(|m| m.values()) {
        locations.extend(ep.get("url").and_then(|u| u.as_str()).map(str::to_string));
        for key in ["keychain", "key_env"] {
            credentials.extend(ep.pointer(&format!("/auth/{key}")).and_then(|v| v.as_str()).map(str::to_string));
        }
    }
    credentials
}

fn outside_the_homes(values: Vec<String>) -> Vec<String> {
    let homes: Vec<String> = ["HOME", "DARKMUX_HOME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|h| h.trim_end_matches('/').to_string())
        .filter(|h| h.len() > 1)
        .collect();
    let under_a_home = |v: &String| v.starts_with('~') || homes.iter().any(|h| v == h || v.starts_with(&format!("{h}/")));
    values.into_iter().filter(|v| !under_a_home(v)).collect()
}

#[derive(Clone, PartialEq, Eq)]
struct WithheldKey {
    files: Vec<Option<(std::time::SystemTime, u64)>>,
    env: Vec<(String, String)>,
}

impl WithheldKey {
    fn current() -> Self {
        let meta = |p: Option<std::path::PathBuf>| {
            p.and_then(|p| std::fs::metadata(p).ok()).and_then(|m| Some((m.modified().ok()?, m.len())))
        };
        let root = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser);
        let files = vec![
            meta(Some(root.config.clone())),
            meta(darkmux_profiles::profiles::registry_path(None)),
            meta(Some(root.root.join("lab-registry.json"))),
            meta(Some(darkmux_fleet::roster_path())),
        ];
        let mut env: Vec<(String, String)> =
            std::env::vars().filter(|(k, _)| k.starts_with("DARKMUX_") || k == "HOME" || k == "TMPDIR").collect();
        env.sort();
        Self { files, env }
    }
}

static PANEL_WITHHELD_CACHE: std::sync::Mutex<Option<(WithheldKey, std::time::Instant, std::sync::Arc<Withheld>)>> =
    std::sync::Mutex::new(None);

/// A console on a 3s auto-refresh would otherwise re-read four files per remote request. Why: #3157.
pub(crate) fn panel_withheld_cached() -> std::sync::Arc<Withheld> {
    let key = WithheldKey::current();
    let now = std::time::Instant::now();
    let mut guard = PANEL_WITHHELD_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((k, at, w)) = guard.as_ref() {
        if *k == key && now.saturating_duration_since(*at) < REDACTION_CACHE_TTL {
            return w.clone();
        }
    }
    let w = std::sync::Arc::new(panel_withheld());
    *guard = Some((key, now, w.clone()));
    w
}

#[cfg(test)]
impl Redaction {
    pub(crate) fn addresses(&self) -> Vec<&str> {
        self.needles.iter().filter(|n| n.with == ADDRESS_HIDDEN).map(|n| n.text.as_str()).collect()
    }

    pub(crate) fn dirs(&self) -> Vec<(&str, &str)> {
        self.needles.iter().filter(|n| n.with != ADDRESS_HIDDEN).map(|n| (n.text.as_str(), n.with)).collect()
    }

    pub(crate) fn line(&self, line: &str) -> String {
        redact_text(line, self).into_owned()
    }
}

impl Redaction {
    /// Redacted as JSON, never as text over the raw line; a line that is not JSON is withheld (fail closed).
    /// Why: #3748, #3749, #3073.
    pub(crate) fn for_reader(r: Option<&std::sync::Arc<Redaction>>, line: String) -> Option<String> {
        match r {
            Some(r) => crate::redaction_stream::redact_json_text(&line, r),
            None => Some(line),
        }
    }
}

/// Why: #3756.
pub(crate) async fn off_worker<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

impl Redaction {
    pub(crate) async fn for_reader_off_worker(r: Option<std::sync::Arc<Redaction>>, line: String) -> Option<String> {
        match r {
            Some(r) => off_worker(move || Redaction::for_reader(Some(&r), line)).await.flatten(),
            None => Some(line),
        }
    }
}

/// Streamed, so memory is bounded by the largest value or line and no response is too big to serve.
/// Why: #3073.
pub(crate) async fn redact_reads(req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let full_view = crate::caller_is_local_or_holds_token(peer, req.headers());
    let resp = next.run(req).await;
    if full_view {
        return resp;
    }
    let is_json = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|t| t.starts_with("application/json"));
    let (mut parts, body) = resp.into_parts();
    let Ok(r) = tokio::task::spawn_blocking(Redaction::derive_cached).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "response withheld: it could not be redacted for a remote reader\n").into_response();
    };
    let redactor = if is_json { StreamRedactor::json(r) } else { StreamRedactor::text(r) };
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, axum::body::Body::from_stream(redacted_chunks(body, redactor)))
}

/// So a handler that builds its body in one piece leaves the layer in pieces, not as a second copy. Why: #3073.
const REDACT_SLICE_BYTES: usize = 64 * 1024;

struct RedactState {
    chunks: std::pin::Pin<Box<dyn futures::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>>,
    redactor: Option<StreamRedactor>,
    held: axum::body::Bytes,
    done: bool,
}

async fn redact_off_worker(
    st: &mut RedactState,
    step: impl FnOnce(&mut StreamRedactor, &mut Vec<u8>) -> Result<(), crate::redaction_stream::Malformed> + Send + 'static,
    out: &mut Vec<u8>,
) -> Result<(), axum::Error> {
    let lost = || axum::Error::new(std::io::Error::other("the redaction task did not finish"));
    let mut redactor = st.redactor.take().ok_or_else(lost)?;
    let (redactor, produced, result) = off_worker(move || {
        let mut produced = Vec::new();
        let result = step(&mut redactor, &mut produced);
        (redactor, produced, result)
    })
    .await
    .ok_or_else(lost)?;
    st.redactor = Some(redactor);
    *out = produced;
    result.map_err(axum::Error::new)
}

/// A JSON body that is not JSON ends the stream with that error (fail closed). Why: #3073.
fn redacted_chunks(body: axum::body::Body, redactor: StreamRedactor) -> impl futures::Stream<Item = Result<Vec<u8>, axum::Error>> {
    use futures::StreamExt;
    let state = RedactState { chunks: Box::pin(body.into_data_stream()), redactor: Some(redactor), held: Default::default(), done: false };
    futures::stream::unfold(state, |mut st| async move {
        loop {
            if st.done {
                return None;
            }
            let mut out = Vec::new();
            if !st.held.is_empty() {
                let slice = st.held.split_to(st.held.len().min(REDACT_SLICE_BYTES));
                if let Err(e) = redact_off_worker(&mut st, move |r, out| r.feed(&slice, out), &mut out).await {
                    st.done = true;
                    return Some((Err(e), st));
                }
            } else {
                match st.chunks.next().await {
                    Some(Ok(bytes)) => st.held = bytes,
                    Some(Err(e)) => {
                        st.done = true;
                        return Some((Err(e), st));
                    }
                    None => {
                        st.done = true;
                        if let Err(e) = redact_off_worker(&mut st, |r, out| r.finish(out), &mut out).await {
                            return Some((Err(e), st));
                        }
                    }
                }
            }
            if !out.is_empty() {
                return Some((Ok(out), st));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_view::tests::{peer_says, scripted, entry, identity};
    use crate::fleet_view::{AcceptsState, CardOutcome, CardSource, FleetContext};
    use crate::machine_card::tests::sample_card;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tower::ServiceExt;

    const HUB_IP: &str = "100.64.9.9";
    const PEER_IP: &str = "100.64.7.7";
    const TAILNET_NAME: &str = concat!("example-hub.example", ".ts", ".net");
    const HOME: &str = "/Users/fixture-home";

    const SECRETS: [&str; 5] = [HUB_IP, PEER_IP, "example-hub", "fixture-home", "redis://"];

    struct HostFacts {
        _dir: tempfile::TempDir,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl HostFacts {
        fn set() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let fleet = dir.path().join("fleet.json");
            std::fs::write(
                &fleet,
                format!(
                    r#"{{"version":"2","machines":{{"peerone":{{"id":"peerone","address":"{PEER_IP}:8765","description":"studio at {PEER_IP}","added_unix_ms":1}},"hubbox":{{"id":"hubbox","address":"{TAILNET_NAME}","added_unix_ms":2}}}}}}"#
                ),
            )
            .unwrap();
            let vars: [(&'static str, String); 3] = [
                ("DARKMUX_FLEET_FILE", fleet.display().to_string()),
                ("DARKMUX_REDIS_URL", format!("redis://user:pw@{HUB_IP}:6379")),
                ("HOME", HOME.to_string()),
            ];
            let saved = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
            for (k, v) in &vars {
                unsafe { std::env::set_var(k, v) };
            }
            Self { _dir: dir, saved }
        }
    }

    impl Drop for HostFacts {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => unsafe { std::env::set_var(k, v) },
                    None => unsafe { std::env::remove_var(k) },
                }
            }
        }
    }

    fn peer(addr: &str) -> axum::extract::ConnectInfo<std::net::SocketAddr> {
        axum::extract::ConnectInfo(crate::local_peer::operator(addr.parse().unwrap()))
    }

    async fn get(app: axum::Router, path: &str, from: &str) -> (u16, String) {
        let mut req = Request::builder().uri(path).header("host", "localhost").body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer(from));
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    const REMOTE: &str = "10.0.0.9:5555";
    const LOCAL: &str = "127.0.0.1:5555";

    fn leaky_view_router() -> axum::Router {
        let mut roster_entry = entry("peerone");
        roster_entry.address = format!("{PEER_IP}:8765");
        roster_entry.description = Some(format!("studio at {PEER_IP}"));
        let s = scripted(identity("laptop", Some("LAPTOP-UID"), Some("n-laptop")), vec![roster_entry]);
        let mut card = sample_card();
        card.profiles[0].description = Some(format!("the server at {HUB_IP}, notes in {HOME}/notes"));
        card.specs.hub_configured = true;
        peer_says(&s, "peerone", 0, CardOutcome::Available { card: Box::new(card), source: CardSource::Listener }, AcceptsState::Unknown);
        crate::build_router_full(PathBuf::new(), None, None, FleetContext::with_sources(Arc::new(s)))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn fleet_view_shows_a_remote_reader_no_address_or_home_path() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        let (status, body) = get(leaky_view_router(), "/fleet/view", REMOTE).await;
        assert_eq!(status, 200, "{body}");
        for secret in SECRETS {
            assert!(!body.contains(secret), "a remote reader of /fleet/view found `{secret}`");
        }
        assert!(body.contains(ADDRESS_HIDDEN), "the hidden addresses read as a placeholder: {body}");
        assert!(body.contains("peerone"), "machine ids stay public");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn fleet_view_shows_a_local_reader_the_full_values() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        let (_, body) = get(leaky_view_router(), "/fleet/view", LOCAL).await;
        for shown in [PEER_IP, HUB_IP, HOME] {
            assert!(body.contains(shown), "this machine reads `{shown}` unchanged");
        }
    }

    /// Why: #3752.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_remote_reader_sees_no_configured_directory_outside_the_homes() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::set_var("DARKMUX_FINDINGS_DIR", "/Volumes/FakeWork/findings") };
        let (flows, lab) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let today = darkmux_flow::day_utc_now();
        let record = serde_json::json!({
            "ts": format!("{today}T10:00:00Z"), "action": "dispatch.start", "session_id": "s-1",
            "payload": {"wrote": "/Volumes/FakeWork/findings/f1.json", "kept": "/Volumes/FakeWorkshop/x"},
        });
        std::fs::write(flows.path().join(format!("{today}.jsonl")), format!("{record}\n")).unwrap();
        let app = || crate::build_router_full(flows.path().into(), Some(lab.path().into()), None, FleetContext::hermetic());
        let lab_dir = lab.path().display().to_string();
        let day = format!("/flow/{today}");

        let (_, remote) = get(app(), "/lab/runs", REMOTE).await;
        let shown: serde_json::Value = serde_json::from_str(&remote).unwrap();
        assert_eq!((&shown["dir"], &shown["exists"]), (&WITHHELD.into(), &true.into()), "{remote}");
        let (_, remote) = get(app(), &day, REMOTE).await;
        assert!(remote.contains(&format!("{WITHHELD}/f1.json")) && !remote.contains("FakeWork/"), "{remote}");
        assert!(remote.contains("/Volumes/FakeWorkshop/x"), "a longer name is another directory: {remote}");

        assert!(get(app(), "/lab/runs", LOCAL).await.1.contains(&lab_dir), "this machine reads it unchanged");
        assert!(get(app(), &day, LOCAL).await.1.contains("/Volumes/FakeWork/findings/f1.json"));
    }

    /// Only paths, as given and resolved, and only outside a home, which has its own name. Why: #3752.
    #[tokio::test]
    #[serial_test::serial]
    async fn what_a_remote_reader_sees_of_the_configured_paths() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        let [home, real, links] = std::array::from_fn(|_| tempfile::tempdir().unwrap());
        let config = serde_json::json!({"old_root": "/Volumes/FakeOld/runs", "a_word": "bundle"});
        std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let link = links.path().join("audit");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        for (k, v) in [
            ("DARKMUX_HOME", home.path().display().to_string()),
            ("DARKMUX_AUDIT_DIR", link.display().to_string()),
            ("DARKMUX_MODS_DIR", format!("{HOME}/my-mods")),
        ] {
            unsafe { std::env::set_var(k, v) };
        }
        let resolved = real.path().canonicalize().unwrap();
        let r = Redaction::derive();
        for (given, shown) in [
            (format!("read {}/day.jsonl", resolved.display()), format!("read {WITHHELD}/day.jsonl")),
            ("in /Volumes/FakeOld/runs/r1".to_string(), format!("in {WITHHELD}/r1")),
            (format!("at {HOME}/my-mods/m.json"), "at ~/my-mods/m.json".to_string()),
            ("ran the bundle step.".to_string(), "ran the bundle step.".to_string()),
        ] {
            assert_eq!(r.line(&given), shown);
        }
    }

    fn seed_flows() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let today = darkmux_flow::day_utc_now();
        let rec = |action: &str, extra: serde_json::Value| {
            let mut r = serde_json::json!({
                "ts": format!("{today}T10:00:00Z"), "schema_version": "2.0.0", "action": action,
                "machine_id": "laptop", "session_id": "s-1", "mission_id": "m-1", "source": "darkmux",
                "cwd": format!("{HOME}/work"), "endpoint": format!("http://{HUB_IP}:1234/v1"),
                "alt_endpoint": "http://[fd7a:115c:a1e0::53]:1234/v1", "peer": format!("{PEER_IP}:8765"),
            });
            r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            r.to_string()
        };
        let lines = [rec("dispatch.start", serde_json::json!({})), rec("dispatch.complete", serde_json::json!({"result": "stop"}))];
        std::fs::write(dir.path().join(format!("{today}.jsonl")), lines.join("\n") + "\n").unwrap();
        dir
    }

    const SECRETS_V6: &str = "fd7a";

    /// The table is the list, so a route added later is covered by being added.
    #[tokio::test]
    #[serial_test::serial]
    async fn no_json_route_shows_a_remote_reader_a_host_fact() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let flows = seed_flows();
        let today = darkmux_flow::day_utc_now();
        let mut covered = 0;
        let mut flow_rows_seen = 0;
        for route in crate::routes::table() {
            let crate::routes::Reply::Json(_) = route.reply else { continue };
            if route.path.starts_with("/panel/") {
                continue;
            }
            let id = if route.path.starts_with("/flow-dispatch/") { "s-1" } else { "m-1" };
            let path = route.path.replace(":date", &today).replace(":id", id);
            let (_, body) = get(crate::build_router(flows.path().to_path_buf()), &path, REMOTE).await;
            for secret in SECRETS.iter().chain([&SECRETS_V6]) {
                assert!(!body.contains(secret), "{} showed a remote reader `{secret}`", route.path);
            }
            if body.contains("dispatch.complete") {
                flow_rows_seen += 1;
                assert!(body.contains(ADDRESS_HIDDEN), "{path}: the seeded rows read as hidden, not absent");
            }
            covered += 1;
        }
        assert!(covered >= 12, "the sweep must reach the daemon's JSON reads, reached {covered}");
        assert_eq!(flow_rows_seen, 3, "/flow/:date, /flow-mission/:id and /flow-dispatch/:id must each have read the seeded records");
    }

    /// Proof the sweep above is looking at data that carries the facts.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_seeded_flow_day_carries_the_facts_for_this_machine() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let flows = seed_flows();
        let (_, body) = get(crate::build_router(flows.path().to_path_buf()), &format!("/flow/{}", darkmux_flow::day_utc_now()), LOCAL).await;
        for shown in [HUB_IP, "fd7a:115c:a1e0::53", HOME] {
            assert!(body.contains(shown), "this machine reads `{shown}`: {body}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn roster_addresses_read_in_full_on_this_machine_and_hidden_remotely() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        let (_, local) = get(crate::build_router(PathBuf::new()), "/fleet/roster", LOCAL).await;
        assert!(local.contains(PEER_IP) && local.contains(TAILNET_NAME), "{local}");
        let (_, remote) = get(crate::build_router(PathBuf::new()), "/fleet/roster", REMOTE).await;
        assert!(!remote.contains(PEER_IP) && !remote.contains("example-hub"), "{remote}");
        assert!(remote.contains("peerone"), "the machine id is public: {remote}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn machine_specs_states_a_hub_is_configured_and_never_where() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        for from in [LOCAL, REMOTE] {
            let (_, body) = get(crate::build_router(PathBuf::new()), "/machine/specs", from).await;
            let json: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(json["hub_configured"], true, "{from}: {body}");
            assert!(json.get("redis_url_redacted").is_none(), "the URL is not on the wire: {body}");
            assert!(!body.contains(HUB_IP) && !body.contains("redis://"), "{from}: {body}");
        }
    }

    /// Cards are fetched by peers, so the card itself (not the route's layer) must hold no host.
    #[test]
    #[serial_test::serial]
    fn a_machine_card_carries_no_redis_url_or_address() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        let mut card = serde_json::to_value(sample_card()).unwrap();
        card["specs"] = serde_json::to_value(crate::gather_specs()).unwrap();
        let text = serde_json::to_string(&card).unwrap();
        assert!(!text.contains("redis://"), "a card must not carry a redis URL: {text}");
        assert!(!text.contains(HUB_IP), "a card must not carry the hub's address: {text}");
        assert_eq!(card["specs"]["hub_configured"], true);
    }

    #[test]
    #[serial_test::serial]
    fn literal_addresses_the_roster_does_not_list_are_hidden() {
        let r = Redaction::from_parts(&[], &[], None, None);
        assert_eq!(r.line("hub 100.64.9.9:6379 and 127.0.0.1 and v4.0.0.1x"), format!("hub {ADDRESS_HIDDEN}:6379 and 127.0.0.1 and v4.0.0.1x"));
        assert_eq!(r.line("box.example.ts.net."), format!("{ADDRESS_HIDDEN}."));
    }

    #[test]
    fn another_accounts_home_prefix_reads_as_a_tilde() {
        let r = Redaction::from_parts(&[], &[], None, None);
        assert_eq!(r.line("see /Users/someone/notes and /home/ci-user/x"), "see ~/notes and ~/x");
        assert_eq!(r.line("/Users/ and /usr/Users/x and /home/"), "/Users/ and /usr/Users/x and /home/");
    }

    #[test]
    #[serial_test::serial]
    fn a_plain_name_hub_host_is_hidden_where_it_addresses() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::set_var("DARKMUX_REDIS_URL", "redis://u:p@hubname:6379") };
        let r = Redaction::derive();
        assert_eq!(r.line("redis://hubname:6379 and hubname:7000"), format!("redis://{ADDRESS_HIDDEN}:6379 and {ADDRESS_HIDDEN}:7000"));
        assert_eq!(r.line("the hubname word"), "the hubname word", "a bare name is not a host fact as a free word");
    }

    /// Why: #3074.
    #[test]
    fn url_host_is_the_real_host_whatever_the_password_holds() {
        for pw in ["p#ssw0rd", "pa/ss", "pa?ss", "a#b/c?d", "p@ss"] {
            let url = format!("redis://kain:{pw}@hubhost.example:6379/0");
            assert_eq!(url_host(&url).as_deref(), Some("hubhost.example"), "{pw}");
            let url = format!("redis://:{pw}@hubhost.example:6379");
            assert_eq!(url_host(&url).as_deref(), Some("hubhost.example"), "{pw}");
        }
        assert_eq!(url_host("redis+unix:///tmp/x.sock?pass=s3"), None, "a socket has no host");
    }

    // ── the rules, unit by unit ────────────────────────────────────────

    fn rules() -> Redaction {
        Redaction::from_parts(&[], &[], None, None)
    }

    fn middle_cut(s: &str, max: usize) -> String {
        let chars: Vec<char> = s.chars().collect();
        let keep = max - 1;
        let (head, tail) = (keep.div_ceil(2), keep - keep.div_ceil(2));
        format!("{}…{}", chars[..head].iter().collect::<String>(), chars[chars.len() - tail..].iter().collect::<String>())
    }

    /// Why: #2925.
    #[test]
    fn a_cut_roster_address_or_tailnet_name_is_still_hidden() {
        let r = Redaction::from_parts(&[("peerone", "peerone.lan-fake.example:8765")], &[], None, None);
        for addr in ["peerone.lan-fake.example:8765", "peerone.lan-fake.example"] {
            for max in 6..addr.chars().count() {
                let cut = middle_cut(addr, max);
                assert_eq!(r.line(&format!("at {cut}  x")), format!("at {ADDRESS_HIDDEN}  x"), "{cut}");
            }
            let head: String = addr.chars().take(10).collect();
            assert_eq!(r.line(&format!("at {head}…")), format!("at {ADDRESS_HIDDEN}"), "{head}…");
        }
        let name = "box.tailnet-example.ts.net";
        for max in 11..name.chars().count() {
            let cut = middle_cut(name, max);
            assert_eq!(r.line(&format!("peer {cut}:8765")), format!("peer {ADDRESS_HIDDEN}:8765"), "{cut}");
        }
        for head in ["box.tailnet-example.ts…", "box.tailnet-example.ts.n…"] {
            assert_eq!(r.line(&format!("peer {head} up")), format!("peer {ADDRESS_HIDDEN} up"), "{head}");
        }
        assert_eq!(r.line("loading… done; v1.2…3.4"), "loading… done; v1.2…3.4");
    }

    #[test]
    fn ipv4_is_hidden_when_private_or_addressing_and_prose_versions_survive() {
        let r = rules();
        for hidden in ["100.64.7.7", "10.0.0.1", "172.16.0.1", "172.31.9.9", "192.168.1.5", "169.254.1.1"] {
            assert_eq!(r.line(&format!("at {hidden} now")), format!("at {ADDRESS_HIDDEN} now"), "{hidden}");
        }
        assert_eq!(r.line("http://8.8.8.8/x and 8.8.8.8:53 and me@8.8.8.8"), format!("http://{ADDRESS_HIDDEN}/x and {ADDRESS_HIDDEN}:53 and me@{ADDRESS_HIDDEN}"));
        assert_eq!(r.line("100.64.7.7-tail and ip-100.64.7.8"), format!("{ADDRESS_HIDDEN}-tail and ip-{ADDRESS_HIDDEN}"));
        for kept in ["LM Studio 0.3.30.1", "1.2.3.4 in prose", "172.32.0.1", "127.0.0.1", "v4.0.0.1x", "100.64.7.7.example", "1.2.3.4.5"] {
            assert_eq!(r.line(kept), kept, "{kept}");
        }
    }

    #[test]
    fn ipv6_literals_are_hidden_except_loopback() {
        let r = rules();
        assert_eq!(r.line("http://[fd7a:115c:a1e0::53]:1234/v1"), format!("http://[{ADDRESS_HIDDEN}]:1234/v1"));
        assert_eq!(r.line("at fd7a:115c:a1e0:ab12:4843:cd96:625b:1 now"), format!("at {ADDRESS_HIDDEN} now"));
        assert_eq!(r.line("fd7a:115c:a1e0::53: refused"), format!("{ADDRESS_HIDDEN}: refused"));
        assert_eq!(r.line("ip:fd7a::1"), format!("ip:{ADDRESS_HIDDEN}"));
        assert_eq!(r.line("peer:fd7a:115c::53"), format!("peer:{ADDRESS_HIDDEN}"));
        assert_eq!(r.line("bad:fd7a:115c:a1e0::53"), format!("bad:{ADDRESS_HIDDEN}"));
        for hidden in ["2001:db8::1", "fe80::1", "fc00::5"] {
            assert_eq!(r.line(hidden), ADDRESS_HIDDEN, "{hidden}");
        }
        for kept in ["::1", "[::1]:8765", "at 12:34:56 today", "darkmux::fleet", "a::b", "::"] {
            assert_eq!(r.line(kept), kept, "{kept}");
        }
    }

    /// Why: #2925.
    #[test]
    fn an_ipv6_zone_goes_with_its_address() {
        let r = rules();
        assert_eq!(r.line("peer fe80::1%en0 up"), format!("peer {ADDRESS_HIDDEN} up"));
        assert_eq!(r.line("http://[fe80::1%25en0]:8765/x"), format!("http://[{ADDRESS_HIDDEN}]:8765/x"));
        assert_eq!(r.line("::1%lo0 stays"), "::1%lo0 stays", "loopback stays, zone and all");
    }

    /// Why: #2925.
    #[test]
    fn a_link_to_a_withheld_location_loses_its_target() {
        let w = Withheld::from_values(["/opt/fake-fixtures/alpha".to_string()]);
        let text = "\x1b]8;;file:///opt/fake-fixtures/alpha\x1b\\alpha\x1b]8;;\x1b\\\n";
        assert_eq!(redact_panel_stdout(text, &rules(), &w), "\x1b]8;;\x1b\\alpha\x1b]8;;\x1b\\\n");
    }

    /// Why: #2925.
    #[test]
    #[serial_test::serial]
    fn panel_withheld_reads_every_location_and_spares_public_names() {
        darkmux_types::run_in_own_process!();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dm");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("lab-registry.json"),
            r#"{"fixtures":{"alpha":{"path":"/opt/fake-fixtures/alpha","content_hash":"h","hashed_at":"t","manifest_version":"1"},"beta":{"path":"/Volumes/FakeWork/beta","content_hash":"h","hashed_at":"t","manifest_version":"1"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("profiles.json"),
            r#"{"profiles":{},"endpoints":{"hosted":{"url":"https://hosted-secret.example.com/v1","auth":{"type":"bearer","keychain":"hosted"}},"relay":{"url":"https://relay-secret.example.com/v1","auth":{"type":"bearer","key_env":"LAPTOP"}},"other":{"url":"https://other-secret.example.com/v1","auth":{"type":"bearer","keychain":"other-key-item"}}}}"#,
        )
        .unwrap();
        std::fs::write(root.join("fleet.json"), r#"{"version":"2","machines":{"laptop":{"id":"laptop","address":"100.64.9.1","added_unix_ms":1}}}"#).unwrap();
        let vars = [
            ("DARKMUX_HOME", root.display().to_string()),
            ("HOME", dir.path().join("home").display().to_string()),
            ("DARKMUX_HOST_SOURCE_SCRIPT", "/opt/fake-hostsrc/scenario.json".to_string()),
            ("DARKMUX_MODS_DIR", "/opt/fake-mods".to_string()),
            // Why: #2925.
            ("DARKMUX_FLEET_MODE", "/opt/fake-env-enum-garbage".to_string()),
        ];
        let saved: Vec<_> = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).chain([("DARKMUX_FLEET_FILE", std::env::var_os("DARKMUX_FLEET_FILE")), ("DARKMUX_PROFILES", std::env::var_os("DARKMUX_PROFILES"))]).collect();
        for (k, v) in &vars {
            unsafe { std::env::set_var(k, v) };
        }
        unsafe { std::env::remove_var("DARKMUX_FLEET_FILE") };
        unsafe { std::env::remove_var("DARKMUX_PROFILES") };
        let w = panel_withheld();
        for (k, v) in saved {
            match v {
                Some(v) => unsafe { std::env::set_var(k, v) },
                None => unsafe { std::env::remove_var(k) },
            }
        }
        let vals = w.values();
        for want in ["/opt/fake-env-enum-garbage", "/opt/fake-hostsrc/scenario.json", "/opt/fake-mods", "/opt/fake-fixtures/alpha", "/Volumes/FakeWork/beta", "https://hosted-secret.example.com/v1", "other-key-item"] {
            assert!(vals.iter().any(|v| v == want), "{want} in {vals:?}");
        }
        for public in ["hosted", "LAPTOP", "laptop", "relay"] {
            assert!(!vals.iter().any(|v| v.eq_ignore_ascii_case(public)), "the public name {public} is not withheld: {vals:?}");
        }
    }

    #[test]
    fn linux_and_other_homes_read_as_a_tilde() {
        let r = rules();
        assert_eq!(
            r.line("/Users/someone/a /home/ci-user/b /var/home/core/c /root/d /root"),
            "~/a ~/b ~/c ~/d ~"
        );
        for kept in ["/rootfs/x", "/usr/home/x", "/Users/", "src/Users/x", "/home/"] {
            assert_eq!(r.line(kept), kept, "{kept}");
        }
    }

    #[test]
    fn a_bare_host_is_a_whole_word_and_an_at_sign_is_a_position() {
        let r = Redaction::from_parts(&[("peerone", "studio"), ("peertwo", "kain-studio")], &[], None, None);
        assert_eq!(r.line("lmstudio:1234 and lmstudio-community/x"), "lmstudio:1234 and lmstudio-community/x");
        assert_eq!(r.line("studio:1234"), format!("{ADDRESS_HIDDEN}:1234"));
        assert_eq!(r.line("me@kain-studio"), format!("me@{ADDRESS_HIDDEN}"));
    }

    /// The self-redacting set is closed: adding to it is a deliberate edit here.
    #[tokio::test]
    #[serial_test::serial]
    async fn every_table_route_is_layered_or_declared() {
        darkmux_types::run_in_own_process!();
        use crate::routes::RouteRedaction::*;
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let mut handler: Vec<&str> = Vec::new();
        let flows = seed_flows();
        for route in crate::routes::table() {
            match route.redaction() {
                Layer => {}
                Handler => handler.push(route.path),
                Static => {
                    let path = route.path.replace(":date", &darkmux_flow::day_utc_now());
                    let (_, body) = get(crate::build_router(flows.path().to_path_buf()), &path, REMOTE).await;
                    for secret in SECRETS {
                        assert!(!body.contains(secret), "static route {} shows `{secret}`", route.path);
                    }
                }
            }
        }
        assert_eq!(handler, ["/flow/:date/stream", "/panel/:id"], "a route that redacts for itself must be declared here on purpose");
    }

    /// Why: #3073.
    #[test]
    #[serial_test::serial]
    fn derive_cached_follows_an_edit_to_the_real_fleet_json() {
        let dir = tempfile::tempdir().unwrap();
        let fleet = dir.path().join("fleet.json");
        let roster = |address: &str| {
            format!(r#"{{"version":"2","machines":{{"peerone":{{"id":"peerone","address":"{address}","added_unix_ms":1}}}}}}"#)
        };
        let saved = std::env::var_os("DARKMUX_FLEET_FILE");
        unsafe { std::env::set_var("DARKMUX_FLEET_FILE", &fleet) };
        *REDACTION_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = None;

        std::fs::write(&fleet, roster("alpha.example:8765")).unwrap();
        let first = Redaction::derive_cached();
        assert!(!first.line("see alpha.example").contains("alpha.example"), "the first roster's address is hidden");
        assert!(first.line("see beta.example").contains("beta.example"), "an address not in the roster is not");

        // A longer address, so the length half of the key differs even on a coarse mtime.
        std::fs::write(&fleet, roster("beta.example.longer:8765")).unwrap();
        let second = Redaction::derive_cached();
        assert!(!second.line("see beta.example.longer").contains("beta.example.longer"), "the edit is picked up inside the TTL");

        match saved {
            Some(v) => unsafe { std::env::set_var("DARKMUX_FLEET_FILE", v) },
            None => unsafe { std::env::remove_var("DARKMUX_FLEET_FILE") },
        }
        *REDACTION_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    #[test]
    fn the_cache_derives_once_per_key_and_again_when_the_key_changes() {
        let derives = std::cell::Cell::new(0);
        let mut cache = RedactionCache::default();
        let key = |m: u64| CacheKey { roster: Some((std::time::UNIX_EPOCH, m)), home: Some("/h".into()), darkmux_home: None };
        let now = std::time::Instant::now();
        let derive = || { derives.set(derives.get() + 1); Redaction::from_parts(&[], &[], None, None) };
        cache.get(key(1), now, derive);
        cache.get(key(1), now, derive);
        assert_eq!(derives.get(), 1, "an unchanged roster, HOME and DARKMUX_HOME reuse the derivation");
        cache.get(key(2), now, derive);
        assert_eq!(derives.get(), 2, "a changed fleet.json derives again");
        let mut other_home = key(2);
        other_home.home = Some("/other".into());
        cache.get(other_home.clone(), now, derive);
        assert_eq!(derives.get(), 3, "a changed HOME derives again");
        cache.get(other_home, now + REDACTION_CACHE_TTL, derive);
        assert_eq!(derives.get(), 4, "an aged entry derives again, so a hub or machine-id change still lands");
    }

    #[tokio::test]
    async fn a_non_json_reply_on_a_json_route_is_redacted_as_text_for_a_remote_reader() {
        let app = axum::Router::new()
            .route("/t", axum::routing::get(|| async { ([("content-type", "text/plain")], "failed at 100.64.7.7 in /Users/someone/x") }))
            .layer(axum::middleware::from_fn(redact_reads));
        let (_, remote) = get(app.clone(), "/t", REMOTE).await;
        assert_eq!(remote, format!("failed at {ADDRESS_HIDDEN} in ~/x"));
        let (_, local) = get(app, "/t", LOCAL).await;
        assert_eq!(local, "failed at 100.64.7.7 in /Users/someone/x");
    }

    /// Why: #3073.
    #[tokio::test]
    async fn a_remote_body_of_a_hundred_megabytes_is_served_redacted() {
        let record = format!(r#"{{"peer":"{PEER_IP}","note":"{}"}}"#, "x".repeat(1400));
        let n = 100_000_000 / record.len() + 1;
        let body = format!("[{}]", vec![record.as_str(); n].join(","));
        let app = axum::Router::new()
            .route("/t", axum::routing::get(move || { let b = body.clone(); async move { ([("content-type", "application/json")], b) } }))
            .layer(axum::middleware::from_fn(redact_reads));
        let (status, remote) = get(app.clone(), "/t", REMOTE).await;
        assert_eq!(status, 200);
        assert!(remote.len() > 100_000_000 && !remote.contains(PEER_IP), "served in full, redacted");
        let (_, local) = get(app, "/t", LOCAL).await;
        assert!(local.contains(PEER_IP), "a local reader sees it as built");
    }

    /// Why: #3073.
    #[tokio::test]
    async fn a_remote_body_leaves_the_layer_in_slices() {
        use futures::StreamExt;
        let record = format!(r#"{{"peer":"{PEER_IP}","note":"{}"}}"#, "x".repeat(1400));
        let body = format!("[{}]", vec![record.as_str(); 2000].join(","));
        let slices = body.len().div_ceil(64 * 1024);
        let app = axum::Router::new()
            .route("/t", axum::routing::get(move || { let b = body.clone(); async move { ([("content-type", "application/json")], b) } }))
            .layer(axum::middleware::from_fn(redact_reads));
        let mut req = Request::builder().uri("/t").header("host", "localhost").body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer(REMOTE));
        let mut chunks = app.oneshot(req).await.unwrap().into_body().into_data_stream();
        let (mut largest, mut total, mut count) = (0, 0, 0);
        while let Some(c) = chunks.next().await {
            let c = c.unwrap();
            largest = largest.max(c.len());
            total += c.len();
            count += 1;
        }
        assert!(total > 2_000_000);
        assert!(largest <= REDACT_SLICE_BYTES + record.len(), "a {largest} byte chunk");
        assert!(count <= slices + 1, "{count} chunks for {slices} slices");
    }

    async fn get_streamed(app: axum::Router, path: &str) -> (u16, String, bool) {
        use futures::StreamExt;
        let mut req = Request::builder().uri(path).header("host", "localhost").body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer(REMOTE));
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let mut chunks = resp.into_body().into_data_stream();
        let (mut got, mut errored) = (Vec::new(), false);
        while let Some(c) = chunks.next().await {
            match c {
                Ok(b) => got.extend_from_slice(&b),
                Err(_) => errored = true,
            }
        }
        (status, String::from_utf8_lossy(&got).into_owned(), errored)
    }

    fn json_route(body: String) -> axum::Router {
        axum::Router::new()
            .route("/t", axum::routing::get(move || { let b = body.clone(); async move { ([("content-type", "application/json")], b) } }))
            .layer(axum::middleware::from_fn(redact_reads))
    }

    /// Why: #3073.
    #[tokio::test]
    async fn a_malformed_json_reply_ends_the_stream_for_a_remote_reader() {
        let (status, remote, errored) = get_streamed(json_route("{\"a\": 100.64.7.7 /Users/someone/x".into()), "/t").await;
        assert_eq!(status, 200);
        assert!(errored, "the stream ends in an error: {remote}");
        assert!(!remote.contains(PEER_IP) && !remote.contains("/Users/someone"), "{remote}");
    }

    /// Why: #3073.
    #[tokio::test]
    async fn a_malformed_json_reply_ends_in_an_error_that_names_why() {
        use futures::StreamExt;
        let mut req = Request::builder().uri("/t").header("host", "localhost").body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer(REMOTE));
        let resp = json_route("{\"a\": 100.64.7.7".into()).oneshot(req).await.unwrap();
        let mut chunks = resp.into_body().into_data_stream();
        let mut error = None;
        while let Some(c) = chunks.next().await {
            if let Err(e) = c {
                error = Some(e.to_string());
            }
        }
        let error = error.expect("the stream ends in an error");
        assert!(error.contains("not valid JSON") && error.contains("withheld"), "{error:?}");
    }

    /// Why: #3073.
    #[tokio::test]
    async fn a_body_nested_past_128_with_escaped_facts_is_redacted_as_json() {
        let mut v = serde_json::json!({"line": "err\n/Users/someone/x\tat\t100.64.7.7"});
        for _ in 0..130 {
            v = serde_json::json!([v]);
        }
        let app = axum::Router::new()
            .route("/t", axum::routing::get(move || { let v = v.clone(); async move { axum::Json(v) } }))
            .layer(axum::middleware::from_fn(redact_reads));
        let (status, remote, errored) = get_streamed(app, "/t").await;
        assert_eq!(status, 200);
        assert!(!errored, "valid JSON of any depth is served");
        assert!(!remote.contains(PEER_IP) && !remote.contains("/Users/someone"), "{remote}");
        let inner = remote.strip_prefix(&"[".repeat(130)).and_then(|r| r.strip_suffix(&"]".repeat(130))).expect("130 levels kept");
        let line = serde_json::from_str::<serde_json::Value>(inner).expect("valid JSON")["line"].as_str().unwrap().to_string();
        assert!(line.starts_with("err\n") && line.contains(ADDRESS_HIDDEN), "{line}");
    }

    /// Why: #3073.
    #[tokio::test]
    async fn a_body_serde_rejects_but_a_browser_reads_leaks_no_fact() {
        let body = r#"["\ud800","\/Users\/kfake\/x","\n100.64.7.7"]"#.to_string();
        let (_, remote, errored) = get_streamed(json_route(body), "/t").await;
        assert!(errored, "fails closed: {remote}");
        assert!(!remote.contains("kfake") && !remote.contains(PEER_IP) && !remote.contains("Users"), "{remote}");
    }

    /// The fleet listener's own router is the token-gated execution surface, and the client router comes from
    /// `routes::client_table()`, so no other file may register a route. Why: #3072.
    #[test]
    fn every_route_is_registered_through_the_route_table() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") || ["routes.rs", "fleet_listener.rs", "redaction.rs"].contains(&name.as_str()) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // A file's test module comes last; only the code above it counts.
            let code = text.split("\n#[cfg(test)]\nmod tests").next().unwrap_or("");
            let registers = [".route(", ".nest(", ".route_service(", ".nest_service(", ".fallback("].iter().any(|p| code.contains(p));
            if registers || (code.contains(".merge(") && code.contains("Router")) {
                offenders.push(name);
            }
        }
        assert!(offenders.is_empty(), "routes must be declared in routes.rs's table so they carry the redaction layer: {offenders:?}");
    }

    // ── the streams, at the handler ────────────────────────────────────

    const LEAKY_LINE: &str = r#"{"cwd":"/Users/fixture-home/w","endpoint":"http://[fd7a:115c:a1e0::53]:1234/v1","peer":"100.64.7.7","marker":"end-of-line"}"#;

    async fn open_stream(from: &str, flows: &std::path::Path) -> axum::body::BodyDataStream {
        let date = darkmux_flow::day_utc_now();
        std::fs::write(flows.join(format!("{date}.jsonl")), "").unwrap();
        let app = crate::build_router(flows.to_path_buf());
        let mut req = Request::builder().uri(format!("/flow/{date}/stream")).header("host", "localhost").body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer(from));
        app.oneshot(req).await.unwrap().into_body().into_data_stream()
    }

    async fn read_until(mut body: axum::body::BodyDataStream, marker: &str) -> String {
        use futures::StreamExt;
        let mut seen = String::new();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(Ok(chunk)) = body.next().await {
                seen.push_str(&String::from_utf8_lossy(&chunk));
                if seen.contains(marker) {
                    break;
                }
            }
        })
        .await;
        seen
    }

    fn append_flow_line(flows: &std::path::Path, line: &str) {
        use std::io::Write;
        let date = darkmux_flow::day_utc_now();
        let mut f = std::fs::OpenOptions::new().append(true).open(flows.join(format!("{date}.jsonl"))).unwrap();
        writeln!(f, "{line}").unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_flow_stream_redacts_each_line_for_a_remote_reader_and_not_for_this_machine() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        for (from, hidden) in [(REMOTE, true), (LOCAL, false)] {
            let flows = tempfile::tempdir().unwrap();
            let body = open_stream(from, flows.path()).await;
            append_flow_line(flows.path(), LEAKY_LINE);
            let seen = read_until(body, "end-of-line").await;
            assert!(seen.contains("end-of-line"), "{from}: the line arrived: {seen}");
            for secret in ["fixture-home", "fd7a", PEER_IP] {
                assert_eq!(!seen.contains(secret), hidden, "{from}: `{secret}` in {seen}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_live_channel_redacts_each_sample_for_a_remote_reader() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        for (from, hidden) in [(REMOTE, true), (LOCAL, false)] {
            let flows = tempfile::tempdir().unwrap();
            let body = open_stream(from, flows.path()).await;
            crate::live_hub::hub().send(std::sync::Arc::from(LEAKY_LINE.replace("end-of-line", "live-marker").as_str())).ok();
            let seen = read_until(body, "live-marker").await;
            assert!(seen.contains("live-marker"), "{from}: the sample arrived: {seen}");
            for secret in ["fixture-home", "fd7a", PEER_IP] {
                assert_eq!(!seen.contains(secret), hidden, "{from}: `{secret}` in {seen}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn lines_from_any_source_are_redacted_at_the_one_join_point() {
        darkmux_types::run_in_own_process!();
        use futures::StreamExt;
        let _facts = HostFacts::set();
        let lines = futures::stream::iter(vec![LEAKY_LINE.to_string()]).boxed();
        let events = crate::redacted_events(lines, Some(Arc::new(Redaction::derive())));
        let body = axum::response::sse::Sse::new(events);
        let resp = axum::response::IntoResponse::into_response(body);
        let seen = read_until(resp.into_body().into_data_stream(), "end-of-line").await;
        assert!(seen.contains("end-of-line") && !seen.contains("fixture-home") && !seen.contains("fd7a") && !seen.contains(PEER_IP), "{seen}");
    }

    // Why: #3748, #3749, #3750.

    fn multiline_record(marker: &str) -> String {
        serde_json::json!({
            "action": "dispatch.tool",
            "payload": {"result": format!("total 2\n{HOME}/client/keys.txt\n{PEER_IP}   peerone\tfd7a:115c:a1e0::53\n{TAILNET_NAME}")},
            "marker": marker,
        })
        .to_string()
    }

    const AFTER_ESCAPE_SECRETS: [&str; 4] = ["fixture-home", PEER_IP, "fd7a", "example-hub"];

    fn sse_payloads<'a>(seen: &'a str, marker: &str) -> Vec<&'a str> {
        seen.lines().filter_map(|l| l.strip_prefix("data: ")).filter(|d| d.contains(marker)).collect()
    }

    fn assert_events(seen: &str, marker: &str, from: &str, hidden: bool) {
        let payloads = sse_payloads(seen, marker);
        assert!(!payloads.is_empty(), "{from}: the event arrived: {seen}");
        for data in payloads {
            assert!(serde_json::from_str::<serde_json::Value>(data).is_ok(), "{from}: the event is JSON: {data}");
            for secret in AFTER_ESCAPE_SECRETS {
                assert_eq!(!data.contains(secret), hidden, "{from}: `{secret}` in {data}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_flow_stream_hides_a_fact_that_follows_an_escape_and_stays_json() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        for (from, hidden) in [(REMOTE, true), (LOCAL, false)] {
            let flows = tempfile::tempdir().unwrap();
            let body = open_stream(from, flows.path()).await;
            append_flow_line(flows.path(), &multiline_record("escape-marker"));
            let seen = read_until(body, "escape-marker").await;
            assert_events(&seen, "escape-marker", from, hidden);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_live_channel_hides_a_fact_that_follows_an_escape_and_stays_json() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        for (from, hidden) in [(REMOTE, true), (LOCAL, false)] {
            let flows = tempfile::tempdir().unwrap();
            let body = open_stream(from, flows.path()).await;
            crate::live_hub::hub().send(std::sync::Arc::from(multiline_record("live-escape-marker").as_str())).ok();
            let seen = read_until(body, "live-escape-marker").await;
            assert_events(&seen, "live-escape-marker", from, hidden);
        }
    }

    /// Why: #3750.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_json_route_hides_a_fact_inside_a_string_that_holds_json() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let flows = tempfile::tempdir().unwrap();
        let today = darkmux_flow::day_utc_now();
        let content = format!("x\n{HOME}/client/b.txt\n{PEER_IP}\tfd7a:115c:a1e0::53\n{TAILNET_NAME}");
        let args = serde_json::json!({"path": "b.txt", "content": content}).to_string();
        let rec = serde_json::json!({
            "ts": format!("{today}T10:00:00Z"), "schema_version": "2.0.0", "action": "dispatch.tool",
            "machine_id": "laptop", "session_id": "s-1", "mission_id": "m-1", "source": "darkmux",
            "payload": {"tool": "write_file", "args": args},
        });
        std::fs::write(flows.path().join(format!("{today}.jsonl")), format!("{rec}\n")).unwrap();
        for (from, hidden) in [(REMOTE, true), (LOCAL, false)] {
            let (status, body) = get(crate::build_router(flows.path().to_path_buf()), &format!("/flow/{today}"), from).await;
            assert_eq!(status, 200, "{body}");
            for secret in AFTER_ESCAPE_SECRETS {
                assert_eq!(!body.contains(secret), hidden, "{from}: `{secret}` in {body}");
            }
            let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| panic!("{from}: {e}: {body}"));
            let args = v["records"][0]["payload"]["args"].as_str().unwrap_or_else(|| panic!("{from}: args is a string: {body}"));
            let inner: serde_json::Value = serde_json::from_str(args).unwrap_or_else(|e| panic!("{from}: args still JSON: {e}: {args}"));
            assert_eq!(inner["path"], "b.txt", "{from}: {inner}");
            assert_eq!(inner["content"].as_str().unwrap().contains(ADDRESS_HIDDEN), hidden, "{from}: hidden, not dropped: {inner}");
        }
    }

    /// Why: #3756.
    #[test]
    fn an_event_line_that_is_not_json_is_withheld_from_a_remote_reader() {
        let r = Arc::new(rules());
        for line in [format!("not json at {PEER_IP}"), format!(r#"{{"a":"{PEER_IP}""#), format!(r#"{{"a":1}} {PEER_IP}"#)] {
            assert_eq!(Redaction::for_reader(Some(&r), line.clone()), None, "{line}");
            assert_eq!(Redaction::for_reader(None, line.clone()), Some(line));
        }
        let ok = format!(r#"{{"a":"x\n{PEER_IP}"}}"#);
        assert_eq!(Redaction::for_reader(Some(&r), ok), Some(format!(r#"{{"a":"x\n{ADDRESS_HIDDEN}"}}"#)));
    }

    // Why: #3748, #3750.

    fn multiline_text() -> String {
        format!("x\n{HOME}/client/b.txt\n{PEER_IP}\tfd7a:115c:a1e0::53\n{TAILNET_NAME}\nmore text after the facts")
    }

    fn escaped_not_json() -> Vec<(&'static str, String)> {
        let json = serde_json::json!({"path": "b.txt", "content": multiline_text()}).to_string();
        let cut = &json[..json.find("more text").unwrap() + 4];
        vec![
            ("cut", cut.to_string()),
            ("prefixed", format!("tool 'edit' returned error: parsing edit arguments: {json}")),
            ("debug", format!("Some({:?})", multiline_text())),
            ("escaped twice", format!("args: {cut:?}")),
        ]
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_json_route_hides_a_fact_after_an_escape_in_a_string_that_is_not_json() {
        darkmux_types::run_in_own_process!();
        let _facts = HostFacts::set();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let today = darkmux_flow::day_utc_now();
        for (shape, args) in escaped_not_json() {
            let flows = tempfile::tempdir().unwrap();
            let rec = serde_json::json!({
                "ts": format!("{today}T10:00:00Z"), "schema_version": "2.0.0", "action": "dispatch.tool",
                "machine_id": "laptop", "session_id": "s-1", "mission_id": "m-1", "source": "darkmux",
                "payload": {"tool": "edit", "args": args},
            });
            std::fs::write(flows.path().join(format!("{today}.jsonl")), format!("{rec}\n")).unwrap();
            for (from, hidden) in [(REMOTE, true), (LOCAL, false)] {
                let (status, body) = get(crate::build_router(flows.path().to_path_buf()), &format!("/flow/{today}"), from).await;
                assert_eq!(status, 200, "{shape}: {body}");
                for secret in AFTER_ESCAPE_SECRETS {
                    assert_eq!(!body.contains(secret), hidden, "{shape} {from}: `{secret}` in {body}");
                }
                assert!(serde_json::from_str::<serde_json::Value>(&body).is_ok(), "{shape} {from}: JSON: {body}");
            }
        }
    }

    #[test]
    fn an_event_hides_a_fact_after_an_escape_in_a_string_that_is_not_json() {
        let r = Arc::new(rules());
        for (shape, args) in escaped_not_json() {
            let line = serde_json::json!({"action": "dispatch.tool", "payload": {"args": args}}).to_string();
            let out = Redaction::for_reader(Some(&r), line).unwrap_or_else(|| panic!("{shape}: withheld"));
            for secret in AFTER_ESCAPE_SECRETS {
                assert!(!out.contains(secret), "{shape}: `{secret}` in {out}");
            }
            let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{shape}: {e}: {out}"));
            assert!(v["payload"]["args"].as_str().unwrap().contains(ADDRESS_HIDDEN), "{shape}: hidden, not dropped: {out}");
        }
    }

    #[test]
    fn a_panel_line_hides_a_fact_after_an_escape() {
        let w = Withheld::from_values(Vec::<String>::new());
        let text = format!("error: Some({:?})\n", multiline_text());
        let out = redact_panel_stdout(&text, &rules(), &w);
        for secret in AFTER_ESCAPE_SECRETS {
            assert!(!out.contains(secret), "`{secret}` in {out}");
        }
        assert_eq!(out, format!("error: Some(\"x\\n~/client/b.txt\\n{ADDRESS_HIDDEN}\\t{ADDRESS_HIDDEN}\\n{ADDRESS_HIDDEN}\\nmore text after the facts\")\n"));
    }

    #[test]
    fn a_percent_encoded_fact_is_hidden() {
        let r = rules();
        assert_eq!(redact_text("open file:///Users%2Fsomeone%2Fnotes.txt", &r), "open file://~%2Fnotes.txt");
        assert_eq!(redact_text(&format!("peer%20{PEER_IP}%3A8765"), &r), format!("peer%20{ADDRESS_HIDDEN}%3A8765"));
        assert_eq!(redact_text("100%25 done, 50%20off", &r), "100%25 done, 50%20off");
    }

    // Why: #3756.

    fn assert_no_fact(out: &str, what: &str) {
        for frag in ["someone", "100.64", "64.7.7", "fd7a", "box.example", "10.0.0.1", "192.168.1.5"] {
            assert!(!out.contains(frag), "{what}: `{frag}` in {out}");
        }
    }

    fn assert_hidden_everywhere(text: &str, what: &str) {
        let r = Arc::new(rules());
        assert_no_fact(&redact_text(text, &r), &format!("{what} (text)"));
        let line = serde_json::json!({"payload": {"result": text}}).to_string();
        let out = Redaction::for_reader(Some(&r), line).unwrap_or_else(|| panic!("{what}: withheld"));
        assert!(serde_json::from_str::<serde_json::Value>(&out).is_ok(), "{what}: JSON: {out}");
        assert_no_fact(&out, &format!("{what} (event)"));
    }

    #[test]
    fn a_fact_after_a_color_code_is_hidden() {
        let color = "\x1b[35m\x1b[K/Users/someone/x.rs\x1b[m\x1b[K:12: at \x1b[1m100.64.7.7\x1b[0m and \x1b[?25lfd7a:115c:a1e0::53";
        assert_hidden_everywhere(color, "raw ESC");
        assert_hidden_everywhere(&format!("Some({color:?})"), "Rust Debug");
        assert_hidden_everywhere("'\\x1b[0m/Users/someone/x \\x1b[1m100.64.7.7'", "Python repr");
        assert_hidden_everywhere("\\033[0m/Users/someone/x \\e[1m100.64.7.7", "octal and \\e");
        assert_hidden_everywhere("\x1b(B/Users/someone/x", "charset designation");
    }

    #[test]
    fn a_fact_after_any_escape_spelling_is_hidden() {
        for text in [
            "\\0/Users/someone/x",
            "\\u{2f}Users\\u{2f}someone\\u{2f}x",
            "\\x2fUsers\\x2fsomeone",
            "\\057Users\\057someone",
            "\\u002fUsers\\u002fsomeone",
            "a\\0100.64.7.7",
        ] {
            assert_hidden_everywhere(text, text);
        }
    }

    fn debug_times(depth: usize) -> String {
        let mut t = multiline_text().replace(HOME, "/Users/someone").replace(TAILNET_NAME, concat!("box.example", ".ts", ".net"));
        for _ in 0..depth {
            t = format!("{t:?}");
        }
        format!("arg: {t}")
    }

    #[test]
    fn a_fact_under_many_levels_of_escaping_is_hidden() {
        for depth in [1, 4, 5, 6, 8] {
            assert_hidden_everywhere(&debug_times(depth), &format!("Debug x{depth}"));
        }
        let mut pct = "x /Users/someone/y at 100.64.7.7:22".to_string();
        for level in 1..=6 {
            pct = pct.replace('%', "%25").replace('/', "%2F").replace(' ', "%20").replace(':', "%3A");
            assert_hidden_everywhere(&pct, &format!("percent x{level}"));
        }
    }

    /// Why: #3756.
    #[test]
    fn a_percent_sign_before_an_address_does_not_hide_it_from_the_rules() {
        for text in ["%100.64.7.7", "50%100.64.7.7:22", "at %10.0.0.1", "%192.168.1.5 up"] {
            assert_hidden_everywhere(text, text);
        }
    }

    #[test]
    fn random_escape_mixes_never_show_a_fact() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let facts = ["/Users/someone/w", "100.64.7.7", "fd7a:115c:a1e0::53", concat!("box.example", ".ts", ".net"), "10.0.0.1:22"];
        let seps = ["\n", "\t", " ", "\x1b[1m", "\x1b[0m\x1b[K", "é", "日本", "\"", "\\", "(", "\r\n", ": "];
        for case in 0..400 {
            let mut t = String::new();
            for _ in 0..1 + next(5) {
                t.push_str(seps[next(seps.len())]);
                t.push_str(facts[next(facts.len())]);
                t.push_str(seps[next(seps.len())]);
            }
            for _ in 0..1 + next(3) {
                t = match next(4) {
                    0 => serde_json::to_string(&t).unwrap(),
                    1 => format!("{t:?}"),
                    2 => t.replace('\\', "\\\\").replace('\x1b', "\\x1b").replace('\n', "\\n").replace('\t', "\\t"),
                    _ => t.replace('%', "%25").replace('/', "%2F").replace(' ', "%20"),
                };
            }
            assert_hidden_everywhere(&format!("case {case}: {t}"), &format!("case {case}"));
        }
    }

    #[test]
    fn overlapping_spans_hide_their_union() {
        let span = |start, end| Span { start, end, with: ADDRESS_HIDDEN };
        assert_eq!(apply_spans("abcdefghij", vec![span(3, 8), span(0, 5)]), format!("{ADDRESS_HIDDEN}ij"));
        assert_eq!(apply_spans("abcdefghij", vec![span(0, 5), span(2, 4)]), format!("{ADDRESS_HIDDEN}fghij"));
    }

    // Why: #3756.

    #[test]
    fn a_fact_after_a_non_ascii_or_go_or_caret_escape_is_hidden() {
        for text in [
            "\\u2192/Users/someone/x",
            "\\u2022100.64.7.7",
            "\\u{2192}/Users/someone/x",
            "%E2%86%92/Users/someone/x",
            "^[[1m100.64.7.7^[[0m",
            "^[[35m/Users/someone/x",
            "\\v/Users/someone/x",
            "\\a100.64.7.7",
        ] {
            assert_hidden_everywhere(text, text);
        }
    }

    fn pinning_prefix() -> String {
        format!("%{}2F \\012 ", "25".repeat(16))
    }

    /// A quadratic rule takes many seconds; the bound is generous because the suite runs on a loaded host.
    /// Why: #3756.
    #[test]
    fn crafted_text_of_a_tool_results_size_redacts_quickly() {
        let fill = |unit: &str| unit.repeat(65_536 / unit.len());
        let half = |unit: &str| unit.repeat(32_768 / unit.len());
        let cases = [
            ("tailnet labels", format!("a{}", fill(".ts.net."))),
            ("tailnet labels, pinned", format!("{}a{}", pinning_prefix(), fill(".ts.net."))),
            ("homes and dots", format!("{}{}", half("/users/"), ".".repeat(32_768))),
            ("homes and dots, pinned", format!("{}{}{}", pinning_prefix(), half("/users/"), ".".repeat(32_768))),
            ("an IPv6-shaped run, pinned", format!("{}{}", pinning_prefix(), fill("1:"))),
            ("percent, deep", format!("%{}", fill("25"))),
            ("backslashes", fill("\\")),
        ];
        let r = Arc::new(rules());
        for (what, text) in cases {
            let t = std::time::Instant::now();
            let _ = redact_text(&text, &r);
            let line = serde_json::json!({"payload": {"result": text}}).to_string();
            let _ = Redaction::for_reader(Some(&r), line);
            let took = t.elapsed();
            assert!(took < std::time::Duration::from_secs(5), "{what}: {took:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn redaction_runs_off_the_async_workers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let ticked = Arc::new(AtomicBool::new(false));
        let t2 = Arc::clone(&ticked);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            t2.store(true, Ordering::SeqCst);
        });
        let seen = off_worker(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            ticked.load(Ordering::SeqCst)
        })
        .await;
        assert_eq!(seen, Some(true), "another task ran while the redaction did");
    }

    /// Why: #3756.
    #[test]
    fn decoding_a_crafted_text_stays_within_its_byte_budget() {
        let text = format!("{}a{}", pinning_prefix(), ".ts.net.".repeat(8192));
        for octal in [true, false] {
            let decoded: usize = unescape_layers(&text, octal).iter().map(|l| l.text.len()).sum();
            assert!(decoded <= UNESCAPE_BUDGET_FACTOR * text.len() + UNESCAPE_BUDGET_FLOOR, "{decoded}");
        }
        let short = debug_times(8);
        assert!(unescape_layers(&short, true).len() >= 8, "a short text gets every level");
    }

    #[test]
    fn a_fact_after_caret_notation_is_hidden() {
        for text in [
            "^I/Users/someone/bin/tool --flag$",
            "name^I/Users/someone/x$\nhost^Ifd7a:115c:a1e0::53$",
            "x ^I100.64.7.7",
            "line^M/Users/someone/x",
        ] {
            assert_hidden_everywhere(text, text);
        }
    }
}
