//! (#2902) The operator's budgets at an endpoint and per dispatch: nothing runs unless one is set, and a
//! breach never stops the run. The rolling window is read incrementally (#2891); limits apply to any endpoint (#3035).

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use darkmux_flow::payload::{BudgetPayload, BudgetPolicyKind, BudgetScope};
use darkmux_types::execution_id::ExecutionId;
use darkmux_types::session_id::SessionId;
use darkmux_types::{BudgetPolicy, ModelEndpoint, WindowBudget};

// Every budget record carries `FlowSource::Budget` and a `FlowAction::Budget*` action.

/// The wait re-reads the window and limits at least this often, so a raised or switched-off budget releases it.
pub const WAIT_POLL_MAX: Duration = Duration::from_secs(30);
/// How often an interrupt is noticed while a wait sleeps.
const WAIT_SLICE: Duration = Duration::from_millis(500);

/// The session names the run, so two launches of one config never share a budget record or a stop.
#[derive(Clone, Copy, Debug)]
pub struct BudgetCaller<'a> {
    pub session: &'a SessionId,
    pub execution: &'a ExecutionId,
    pub role_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub phase_id: Option<&'a str>,
    /// The `--profiles-file` the endpoint was resolved from, re-read while a call waits; `None` is the default search.
    pub profiles_file: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EndpointBudget {
    pub endpoint_id: String,
    pub policy: BudgetPolicy,
    pub warn_at: Option<f64>,
    pub window: WindowBudget,
    /// The period as written (`"1d"`), for messages.
    pub period: String,
    /// (#3160) `limits.max_wait`: the longest one call may wait, in seconds
    /// and as written. `None`: a wait holds until the window has room.
    pub max_wait: Option<(u64, String)>,
}

fn endpoint_phrase(ep: &ModelEndpoint) -> String {
    match ep.named_id() {
        Some(id) => format!("endpoint `{id}`"),
        None => "an inline endpoint".to_string(),
    }
}

/// The one reading of the limits the window budget and per-dispatch cap share; `Err` when unusable,
/// including `concurrent_calls` on a managed endpoint (#3035).
pub(crate) fn checked_limits(ep: &ModelEndpoint) -> Result<Option<&darkmux_types::UsageLimits>, String> {
    let at = endpoint_phrase(ep);
    let limits = match ep.limits.as_ref() {
        None => return Ok(None),
        Some(darkmux_types::Lenient::Known(l)) => l,
        Some(darkmux_types::Lenient::Unrecognized(raw)) => {
            let why = serde_json::from_value::<darkmux_types::UsageLimits>(raw.clone())
                .err()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            return Err(format!(
                "darkmux: {at}'s `limits` could not be read{why}; a budget that cannot be read is refused, \
                 never run as no budget. valid: {} (#2902)",
                darkmux_types::config_enum::LIMITS_SHAPE
            ));
        }
    };
    limits.validate().map_err(|e| format!("darkmux: {at}: {e} (#2902)"))?;
    ep.concurrent_calls_allowed().map_err(|e| format!("darkmux: {at}: {e} (#3035)"))?;
    // (#3035) An inline endpoint has no id to sum usage by, so a counting window is refused, never run as none.
    if ep.named_id().is_none() && limits.window_budget().is_some() && limits.resolved_policy().is_ok_and(BudgetPolicy::counts) {
        return Err(format!(
            "darkmux: {at}: a rolling `limits.window` is summed from the usage records that carry the endpoint's \
             id, and an inline endpoint has none. Declare it once under `endpoints` in profiles.json and name it \
             by id (`\"endpoint\": \"<id>\"`), or drop the `window` (#3035)"
        ));
    }
    Ok(Some(limits))
}

impl EndpointBudget {
    /// `None` when there is nothing to enforce. `Err`, never `Ok(None)`, when the limits cannot be used as
    /// written, so a caller that skipped preflight never runs a typo'd budget as none (#3035).
    pub fn of(ep: &ModelEndpoint) -> Result<Option<Self>, String> {
        let Some(limits) = checked_limits(ep)? else { return Ok(None) };
        let at = endpoint_phrase(ep);
        let policy = limits.resolved_policy().map_err(|raw| {
            format!(
                "darkmux: {at}'s budget policy `{raw}` is not one of {} (#2902)",
                <BudgetPolicy as darkmux_types::config_enum::ConfigEnum>::TOKENS.join(", ")
            )
        })?;
        if !policy.counts() {
            return Ok(None);
        }
        let Some(window) = limits.window_budget() else { return Ok(None) };
        let Some(id) = ep.named_id() else { return Ok(None) };
        Ok(Some(EndpointBudget {
            endpoint_id: id.to_string(),
            policy,
            warn_at: limits.warn_at,
            window,
            period: limits.window.as_ref().and_then(|w| w.period.clone()).unwrap_or_default(),
            max_wait: limits.max_wait_secs().zip(limits.max_wait.clone()),
        }))
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(t) = self.window.tokens {
            parts.push(format!("{t} tokens"));
        }
        if let Some(c) = self.window.calls {
            parts.push(format!("{c} calls"));
        }
        format!("{} per {}", parts.join(", "), self.period)
    }
}

pub use darkmux_flow::payload::BudgetMetric as Metric;

/// Ordered: a higher level is news. Unmetered spend is a separate fact ([`Breach::unmetered`]), never a level.
pub use darkmux_flow::payload::BreachLevel;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Breach {
    /// `None`: the known spend is under every threshold, and the breach is
    /// only that the window is not fully metered.
    pub level: Option<BreachLevel>,
    pub metric: Metric,
    /// The known spend, a lower bound when `unmetered > 0`.
    pub spent: u64,
    pub limit: u64,
    /// Calls in the window whose full spend is unknown (no prompt count, or
    /// no usage at all).
    pub unmetered: u64,
}

/// What a warning for one budget already said, so it is said again only
/// when it says more: a higher level, or a window newly not fully metered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Surfaced {
    pub level: Option<BreachLevel>,
    pub unmetered: bool,
}

impl Surfaced {
    pub fn of(br: &Breach) -> Self {
        Surfaced { level: br.level, unmetered: br.unmetered > 0 }
    }

    pub fn is_news_after(&self, before: Option<Surfaced>) -> bool {
        let before = before.unwrap_or_default();
        self.level > before.level || (self.unmetered && !before.unmetered)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spend {
    /// The call's full total when known, else the halves it reported: never
    /// more than it spent.
    pub known: u64,
    /// True when `known` is the call's full spend
    /// ([`darkmux_trajectory::UsageCounts::total_tokens`] was known).
    pub metered: bool,
}

impl Spend {
    pub fn full(tokens: u64) -> Self {
        Spend { known: tokens, metered: true }
    }

    /// A call whose full spend is unknown; `known` is what it did report.
    pub fn partial(known: u64) -> Self {
        Spend { known, metered: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Proceed,
    Warn(Breach),
    /// `wait`: hold the call. `resume_at` is the epoch second the window
    /// next has room, `None` when it never will on its own (a budget of 0).
    Wait { breach: Breach, resume_at: Option<i64> },
}

/// Spend inside the window: `(epoch second, spend)` per usage record,
/// oldest first.
pub type WindowEntries = Vec<(i64, Spend)>;

/// THE decision, pure: a record at `t` leaves the window at exactly `t + period`. Known halves of an
/// unknown spend count; a call reporting no usage adds 0 and alone never makes a window wait.
pub fn evaluate(b: &EndpointBudget, entries: &[(i64, Spend)], now: i64) -> Verdict {
    if !b.policy.counts() {
        return Verdict::Proceed;
    }
    let period = b.window.period_secs as i64;
    let inside: Vec<(i64, Spend)> = entries.iter().copied().filter(|(t, _)| now < t + period && *t <= now).collect();
    let tokens: u64 = inside.iter().map(|(_, s)| s.known).fold(0u64, u64::saturating_add);
    let unmetered = inside.iter().filter(|(_, s)| !s.metered).count() as u64;
    let calls = inside.len() as u64;
    let measured = [(Metric::Tokens, tokens, b.window.tokens), (Metric::Calls, calls, b.window.calls)];

    let mut at_limit: Vec<Breach> = Vec::new();
    let mut early: Option<Breach> = None;
    for (metric, spent, limit) in measured {
        let Some(limit) = limit else { continue };
        // A call count is always exact: only a token metric can be unmetered.
        let unmetered = match metric {
            Metric::Tokens => unmetered,
            // `measured` above names only tokens and calls; `Unknown` is a reader's word.
            Metric::Calls | Metric::Unknown => 0,
        };
        if spent >= limit {
            at_limit.push(Breach { level: Some(BreachLevel::AtLimit), metric, spent, limit, unmetered });
        } else if let Some(f) = b.warn_at {
            let threshold = ((limit as f64) * f).ceil() as u64;
            if spent >= threshold && early.is_none() {
                early = Some(Breach { level: Some(BreachLevel::Early), metric, spent, limit, unmetered });
            }
        }
    }
    if let Some(first) = at_limit.first().copied() {
        if b.policy == BudgetPolicy::Wait {
            // Room returns when EVERY breached metric is back under its
            // limit: the latest of their individual resume times.
            let mut resume: Option<i64> = Some(i64::MIN);
            for br in &at_limit {
                let r = resume_at_for(&inside, br, period);
                resume = match (resume, r) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            }
            return Verdict::Wait { breach: first, resume_at: resume };
        }
        return Verdict::Warn(first);
    }
    match (early, unmetered > 0, b.window.tokens) {
        (Some(br), _, _) => Verdict::Warn(br),
        (None, true, Some(limit)) => {
            Verdict::Warn(Breach { level: None, metric: Metric::Tokens, spent: tokens, limit, unmetered })
        }
        _ => Verdict::Proceed,
    }
}

/// `None` for a limit of 0: there is never room.
fn resume_at_for(inside: &[(i64, Spend)], br: &Breach, period: i64) -> Option<i64> {
    if br.limit == 0 {
        return None;
    }
    let mut remaining = br.spent;
    for (t, n) in inside {
        remaining = remaining.saturating_sub(match br.metric {
            Metric::Tokens => n.known,
            Metric::Calls | Metric::Unknown => 1,
        });
        if remaining < br.limit {
            return Some(t + period);
        }
    }
    None
}

/// (#1442) An unknown spend is charged `max_tokens` plus the estimated prompt: over-counting is the safe
/// direction, and charging less would let the endpoint run off the meter.
pub fn conservative_hosted_spend(total_tokens: Option<u64>, granted_max_tokens: u32, request: &serde_json::Value) -> u64 {
    conservative_spend(total_tokens, granted_max_tokens, &request.to_string())
}

/// (#3035) THE charge rule against a dispatch's cap on every path: the reported total, else the grant
/// plus the estimated prompt, so a call reporting no usage still reaches its cap.
pub fn conservative_spend(total_tokens: Option<u64>, granted_max_tokens: u32, prompt_text: &str) -> u64 {
    total_tokens.unwrap_or_else(|| {
        u64::from(granted_max_tokens).saturating_add(darkmux_trajectory::estimate_tokens(prompt_text) as u64)
    })
}


#[derive(Default)]
struct DayFile {
    /// Bytes read so far (always at a line boundary).
    offset: u64,
    /// Inode plus head and tail bytes: an append changes none, a replace or rewrite resets the file. Not
    /// mtime: every append changes that. Why: #3914.
    inode: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
    /// `(endpoint id, epoch second, spend)` for every usage record in the
    /// bytes read that carries an `endpoint_id`.
    entries: Vec<(String, i64, Spend)>,
}

/// How many bytes of a day file's start, and of the bytes just before the
/// read offset, identify what was already read.
const FINGERPRINT_BYTES: u64 = 64;

/// An incremental reader of the flow day files for the usage records a window budget sums (#2891).
pub struct Ledger {
    dir: PathBuf,
    days: BTreeMap<String, DayFile>,
    /// Bytes read over this ledger's life: the cost check's instrument.
    bytes_read: u64,
}

impl Ledger {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Ledger { dir: dir.into(), days: BTreeMap::new(), bytes_read: 0 }
    }

    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// Reads only the day files `(now - period, now]` touches, and only bytes appended since the last call.
    pub fn window(&mut self, endpoint_id: &str, now: i64, period_secs: u64) -> WindowEntries {
        let from = now - period_secs as i64;
        let first_day = darkmux_flow::day_utc_at(from);
        let last_day = darkmux_flow::day_utc_at(now);
        let mut day = from.div_euclid(86_400) * 86_400;
        while darkmux_flow::day_utc_at(day) <= last_day {
            let stem = darkmux_flow::day_utc_at(day);
            self.refresh(&stem);
            day += 86_400;
        }
        // Day files older than the widest window asked are dropped, and re-read if a wider one is ever asked.
        let keep_from = first_day.clone();
        let stale: Vec<String> = self.days.keys().filter(|d| **d < keep_from).cloned().collect();
        if self.days.len() > 64 {
            for d in stale {
                self.days.remove(&d);
            }
        }
        let mut out: WindowEntries = self
            .days
            .range(first_day..=last_day)
            .flat_map(|(_, f)| f.entries.iter())
            .filter(|(id, t, _)| id == endpoint_id && *t > from && *t <= now)
            .map(|(_, t, n)| (*t, *n))
            .collect();
        out.sort_by_key(|(t, _)| *t);
        out
    }

    fn refresh(&mut self, stem: &str) {
        let path = self.dir.join(format!("{stem}.jsonl"));
        let Ok(mut file) = std::fs::File::open(&path) else { return };
        let Ok(meta) = file.metadata() else { return };
        let len = meta.len();
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&meta);
        #[cfg(not(unix))]
        let inode = 0u64;
        let entry = self.days.entry(stem.to_string()).or_default();
        if entry.offset > 0 {
            let same = entry.inode == inode
                && len >= entry.offset
                && read_at(&mut file, 0, entry.head.len() as u64).as_deref() == Some(entry.head.as_slice())
                && read_at(&mut file, entry.offset - entry.tail.len() as u64, entry.tail.len() as u64).as_deref()
                    == Some(entry.tail.as_slice());
            if !same {
                // Replaced, truncated or rewritten: start the file over.
                *entry = DayFile::default();
            }
        }
        entry.inode = inode;
        if len == entry.offset {
            return;
        }
        let Some(buf) = read_at(&mut file, entry.offset, len - entry.offset) else { return };
        self.bytes_read += buf.len() as u64;
        // Only COMPLETE lines: a record still being appended is read next
        // time, from the start of its line.
        let Some(last_nl) = buf.iter().rposition(|b| *b == b'\n') else { return };
        for line in buf[..=last_nl].split(|b| *b == b'\n') {
            if let Some(e) = parse_entry(&path, line) {
                entry.entries.push(e);
            }
        }
        entry.offset += (last_nl + 1) as u64;
        let head_len = entry.offset.min(FINGERPRINT_BYTES);
        entry.head = read_at(&mut file, 0, head_len).unwrap_or_default();
        let tail_len = entry.offset.min(FINGERPRINT_BYTES);
        entry.tail = read_at(&mut file, entry.offset - tail_len, tail_len).unwrap_or_default();
    }
}

fn read_at(file: &mut std::fs::File, at: u64, len: u64) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut buf = Vec::with_capacity(len as usize);
    std::io::Read::by_ref(file).take(len).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 == len).then_some(buf)
}

/// A cheap substring test first, so every OTHER record's JSON is never parsed.
fn parse_entry(path: &Path, line: &[u8]) -> Option<(String, i64, Spend)> {
    const NEEDLE: &[u8] = b"\"endpoint_id\"";
    if line.len() < NEEDLE.len() || !line.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
        return None;
    }
    let v = darkmux_flow::reader::parse_value(darkmux_flow::reader::utf8_line(path, line)?)?;
    let amount = crate::usage::usage_contribution(&v)?;
    let id = crate::usage::payload_of(&v).get("endpoint_id")?.as_str()?.to_string();
    let ts = darkmux_flow::parse_ts_utc(v.get("ts")?.as_str()?)?;
    // `total` is the record's full total when known, else the halves it
    // reported; `spend` says which.
    Some((id, ts, Spend { known: amount.total, metered: amount.spend.is_some() }))
}

fn live_ledger() -> &'static Mutex<Ledger> {
    static LEDGER: std::sync::OnceLock<Mutex<Ledger>> = std::sync::OnceLock::new();
    LEDGER.get_or_init(|| Mutex::new(Ledger::new(darkmux_types::config_access::flows_dir())))
}


/// Everything the gate touches outside itself, so it tests with a frozen clock and no real sleep.
pub trait BudgetEnv {
    /// Epoch seconds now.
    fn now(&self) -> i64;
    /// This endpoint's spend in the window ending now.
    fn window(&self, b: &EndpointBudget, now: i64) -> WindowEntries;
    /// Sleep `d` (a test advances its clock instead).
    fn sleep(&self, d: Duration);
    /// Read from disk: `darkmux mission abort` runs in another process. `None`: keep waiting.
    fn stop_reason(&self, caller: &BudgetCaller<'_>) -> Option<String>;
    /// Re-read while a call waits, so a raised, switched-off or removed budget releases it (`Some(None)`).
    /// `None`: the registry could not be read, keep the one in hand.
    fn reload(&self, endpoint_id: &str, profiles_file: Option<&str>) -> Option<Option<EndpointBudget>>;
    fn emit(&self, rec: darkmux_flow::FlowRecord);
    fn say(&self, line: &str);
    /// Record deliberate pause time ([`darkmux_types::run_pause`]).
    fn paused(&self, ms: u64);
    /// What was already surfaced for `key` in this process.
    fn last_surfaced(&self, key: &str) -> Option<Surfaced>;
    fn set_surfaced(&self, key: &str, surfaced: Option<Surfaced>);
}

/// The production environment: the system clock, the configured flows dir,
/// the live profile registry, the mission store, the process-wide flow sink.
pub struct LiveEnv;

fn warned_levels() -> &'static Mutex<HashMap<String, Surfaced>> {
    static LEVELS: std::sync::OnceLock<Mutex<HashMap<String, Surfaced>>> = std::sync::OnceLock::new();
    LEVELS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `Ok(None)` when the operator took the budget away, which releases a wait; `Err` when the limits are unusable.
pub(crate) fn reloaded_budget(
    reg: &darkmux_types::ProfileRegistry,
    endpoint_id: &str,
) -> Result<Option<EndpointBudget>, String> {
    let Some(ep) = reg.endpoints.get(endpoint_id) else { return Ok(None) };
    let mut named = ep.clone();
    named.source = darkmux_types::EndpointSource::Named(endpoint_id.to_string());
    EndpointBudget::of(&named)
}

pub(crate) fn refused_edit_line(endpoint_id: &str, why: &str) -> String {
    format!(
        "darkmux: ⚠ endpoint `{endpoint_id}`'s edited limits were refused ({why}); the wait keeps the budget it had"
    )
}

pub(crate) use darkmux_flow::first_refusal;

pub(crate) fn status_at(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(v.get("status")?.as_str()?.to_ascii_lowercase())
}

/// Why a run was stopped, read from what `darkmux mission abort` / `finalize` write.
pub fn run_stop_reason(mission_id: Option<&str>, phase_id: Option<&str>) -> Option<String> {
    ended_reason(mission_id, phase_id, &["aborted", "finalized"])
}

/// Only what `abort` writes: a running dispatch outlives `finalize`, a budget wait does not. Why: #3763.
pub(crate) fn run_abort_reason(mission_id: Option<&str>, phase_id: Option<&str>) -> Option<String> {
    ended_reason(mission_id, phase_id, &["aborted"])
}

fn ended_reason(mission_id: Option<&str>, phase_id: Option<&str>, mission_ends: &[&str]) -> Option<String> {
    let mid = mission_id?;
    if let Some(status) = status_at(&crate::lifecycle::mission_path(mid)) {
        if mission_ends.contains(&status.as_str()) {
            return Some(format!("mission `{mid}` is {status}"));
        }
    }
    let pid = phase_id?;
    match status_at(&crate::lifecycle::phase_path(mid, pid)).as_deref() {
        Some("abandoned") => Some(format!("phase `{pid}` of mission `{mid}` is abandoned")),
        _ => None,
    }
}

impl BudgetEnv for LiveEnv {
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }
    fn window(&self, b: &EndpointBudget, now: i64) -> WindowEntries {
        let mut ledger = live_ledger().lock().unwrap_or_else(|p| p.into_inner());
        ledger.window(&b.endpoint_id, now, b.window.period_secs)
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d)
    }
    fn stop_reason(&self, caller: &BudgetCaller<'_>) -> Option<String> {
        if darkmux_types::interrupt::is_set() {
            return Some("the run was interrupted".to_string());
        }
        run_stop_reason(caller.session.mission_id(), caller.phase_id)
            .or_else(|| crate::step_stop::of_this_step(run_stop_reason))
            .or_else(|| crate::step_stop::is_canceled().then(|| crate::step_stop::CANCELED.to_string()))
    }
    fn reload(&self, endpoint_id: &str, profiles_file: Option<&str>) -> Option<Option<EndpointBudget>> {
        // Quiet: a quarantine warning every 30 s of a wait is noise; the
        // command's own load already printed it once.
        let loaded = darkmux_profiles::profiles::load_registry_quiet(profiles_file).ok()?;
        match reloaded_budget(&loaded.registry, endpoint_id) {
            Ok(b) => Some(b),
            // An edit the budget cannot take keeps the one in hand, said once.
            Err(e) => {
                let line = refused_edit_line(endpoint_id, &e);
                if first_refusal(&line) {
                    eprintln!("{line}");
                }
                None
            }
        }
    }
    fn emit(&self, rec: darkmux_flow::FlowRecord) {
        let _ = darkmux_flow::record(rec);
    }
    fn say(&self, line: &str) {
        eprintln!("{line}");
    }
    fn paused(&self, ms: u64) {
        darkmux_types::run_pause::add(ms);
    }
    fn last_surfaced(&self, key: &str) -> Option<Surfaced> {
        warned_levels().lock().unwrap_or_else(|p| p.into_inner()).get(key).copied()
    }
    fn set_surfaced(&self, key: &str, level: Option<Surfaced>) {
        let mut m = warned_levels().lock().unwrap_or_else(|p| p.into_inner());
        match level {
            Some(l) => {
                m.insert(key.to_string(), l);
            }
            None => {
                m.remove(key);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// A test's stand-in for [`admit_endpoint`], so a test drives a real production path. Thread-local:
    /// the paths under test gate on the thread that runs them.
    static TEST_ENV: std::cell::RefCell<Option<std::rc::Rc<dyn BudgetEnv>>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with `env` standing in for [`LiveEnv`] in [`admit_endpoint`] on
/// this thread.
#[cfg(test)]
pub(crate) fn with_test_env<T>(env: std::rc::Rc<dyn BudgetEnv>, f: impl FnOnce() -> T) -> T {
    TEST_ENV.with(|e| *e.borrow_mut() = Some(env));
    let out = f();
    TEST_ENV.with(|e| *e.borrow_mut() = None);
    out
}

/// The live environment or a test's stand-in ([`with_test_env`]); the sampler's pacer tick goes through this.
pub fn with_env<T>(f: impl FnOnce(&dyn BudgetEnv) -> T) -> T {
    #[cfg(test)]
    if let Some(env) = TEST_ENV.with(|e| e.borrow().clone()) {
        return f(&*env);
    }
    f(&LiveEnv)
}

/// THE gate before every hosted call to an endpoint. `Err` for unusable limits or a run stopped during
/// a wait (nothing was sent); no budget returns at once.
pub fn admit_endpoint(ep: &ModelEndpoint, caller: &BudgetCaller<'_>) -> anyhow::Result<()> {
    let Some(budget) = EndpointBudget::of(ep).map_err(|e| anyhow::anyhow!(e))? else { return Ok(()) };
    with_env(|env| admit_with(budget, caller, env))
}

/// [`admit_endpoint`] against an explicit environment.
pub fn admit_with(mut b: EndpointBudget, caller: &BudgetCaller<'_>, env: &dyn BudgetEnv) -> anyhow::Result<()> {
    let key = format!("endpoint:{}", b.endpoint_id);
    let mut waited_ms: u64 = 0;
    let mut announced: Option<Option<i64>> = None;
    loop {
        let now = env.now();
        let entries = env.window(&b, now);
        match evaluate(&b, &entries, now) {
            Verdict::Proceed | Verdict::Warn(_) if waited_ms > 0 && env.stop_reason(caller).is_some() => {
                // Room returned, but the run was stopped in the wait's last slice: never send.
                let why = env.stop_reason(caller).unwrap_or_default();
                return Err(stopped_wait(&b, why, waited_ms, announced.is_some(), caller, env));
            }
            Verdict::Proceed => {
                env.set_surfaced(&key, None);
                resume_if_waited(&b, caller, env, waited_ms);
                return Ok(());
            }
            Verdict::Warn(br) => {
                if Surfaced::of(&br).is_news_after(env.last_surfaced(&key)) {
                    warn(&b, &br, caller, env);
                }
                env.set_surfaced(&key, Some(Surfaced::of(&br)));
                resume_if_waited(&b, caller, env, waited_ms);
                return Ok(());
            }
            Verdict::Wait { breach, resume_at } => {
                if let Some(err) = wait_must_end(&b, resume_at, now, waited_ms, announced.is_some(), caller, env) {
                    return Err(err);
                }
                if announced != Some(resume_at) {
                    announce_wait(&b, &breach, resume_at, now, caller, env);
                    announced = Some(resume_at);
                }
                env.set_surfaced(&key, Some(Surfaced::of(&breach)));
                // +1: a record leaves the window AT `t + period`; bounded slices notice a stop or a raised budget.
                let until = resume_at.map(|r| r + 1).unwrap_or(now + WAIT_POLL_MAX.as_secs() as i64);
                let span = Duration::from_secs((until - now).clamp(1, WAIT_POLL_MAX.as_secs() as i64) as u64);
                let slept = sleep_sliced(env, span, caller);
                waited_ms = waited_ms.saturating_add(slept);
                env.paused(slept);
                match env.reload(&b.endpoint_id, caller.profiles_file) {
                    Some(Some(fresh)) => b = fresh,
                    Some(None) => {
                        // The operator took the budget away, so go ahead; a stop is re-checked at the loop's top.
                        if let Some(why) = env.stop_reason(caller) {
                            return Err(stopped_wait(&b, why, waited_ms, announced.is_some(), caller, env));
                        }
                        resume_if_waited(&b, caller, env, waited_ms);
                        return Ok(());
                    }
                    None => {}
                }
            }
        }
    }
}

/// Records `budget.stop` when a `budget.wait` was announced, so the wait is ended, not inferred.
fn stopped_wait(
    b: &EndpointBudget,
    why: String,
    waited_ms: u64,
    announced: bool,
    caller: &BudgetCaller<'_>,
    env: &dyn BudgetEnv,
) -> anyhow::Error {
    let message = format!(
        "darkmux: stopped waiting on endpoint `{}`'s budget ({}): {why}; nothing was sent",
        b.endpoint_id,
        b.describe()
    );
    if announced {
        stop_record(&b.endpoint_id, &why, waited_ms, &message, caller, env);
    }
    anyhow::anyhow!(message)
}

/// Why a wait ends here without sending: its run was stopped, or (#3160)
/// the window cannot have room within the endpoint's `max_wait`.
fn wait_must_end(
    b: &EndpointBudget,
    resume_at: Option<i64>,
    now: i64,
    waited_ms: u64,
    announced: bool,
    caller: &BudgetCaller<'_>,
    env: &dyn BudgetEnv,
) -> Option<anyhow::Error> {
    if let Some(why) = env.stop_reason(caller) {
        return Some(stopped_wait(b, why, waited_ms, announced, caller, env));
    }
    past_max_wait(b, resume_at, now, waited_ms, caller, env)
}

/// (#3160) The window frees later than `max_wait` from the wait's start, or no resume time is known and
/// the wait has held that long. Nothing is sent.
fn past_max_wait(
    b: &EndpointBudget,
    resume_at: Option<i64>,
    now: i64,
    waited_ms: u64,
    caller: &BudgetCaller<'_>,
    env: &dyn BudgetEnv,
) -> Option<anyhow::Error> {
    let (limit_secs, written) = b.max_wait.as_ref()?;
    let ahead_secs = resume_at.map(|r| (r + 1 - now).max(0) as u64);
    let held_secs = waited_ms / 1_000;
    let over = match ahead_secs {
        Some(ahead) => held_secs + ahead > *limit_secs,
        None => held_secs >= *limit_secs,
    };
    if !over {
        return None;
    }
    let when = match ahead_secs {
        Some(ahead) => format!("its window has room again in about {}", human_duration(ahead)),
        None => format!("no time is known when its window has room, after waiting {}", human_duration(held_secs)),
    };
    let reason = format!("{when}, past this endpoint's max_wait {written}");
    let message = format!(
        "darkmux: endpoint `{}` has reached its budget ({}): {reason}; the call fails now and nothing was sent. \
         Raise the budget or max_wait in profiles.json, or run again once the window has room",
        b.endpoint_id,
        b.describe()
    );
    env.say(&message);
    env.emit(record(
        darkmux_flow::Level::Warn,
        caller,
        darkmux_flow::Payload::BudgetStop(BudgetPayload {
            endpoint_id: Some(b.endpoint_id.clone()),
            reason: Some(reason),
            waited_ms: Some(waited_ms),
            resume_at_ms: resume_at.map(|r| (r as u64) * 1_000),
            period: Some(b.period.clone()),
            pid: Some(std::process::id()),
            ..budget_payload(BudgetScope::Endpoint, &message)
        }),
    ));
    Some(anyhow::anyhow!(message))
}

fn stop_record(endpoint_id: &str, reason: &str, waited_ms: u64, message: &str, caller: &BudgetCaller<'_>, env: &dyn BudgetEnv) {
    env.emit(record(
        darkmux_flow::Level::Warn,
        caller,
        darkmux_flow::Payload::BudgetStop(BudgetPayload {
            endpoint_id: Some(endpoint_id.to_string()),
            reason: Some(reason.to_string()),
            waited_ms: Some(waited_ms),
            pid: Some(std::process::id()),
            ..budget_payload(BudgetScope::Endpoint, message)
        }),
    ));
}

/// Returns the milliseconds slept. Also the queued dispatch's sleep (#3504).
pub(crate) fn sleep_sliced(env: &dyn BudgetEnv, span: Duration, caller: &BudgetCaller<'_>) -> u64 {
    let mut left = span;
    let mut slept = 0u64;
    while !left.is_zero() {
        if env.stop_reason(caller).is_some() {
            break;
        }
        let step = left.min(WAIT_SLICE);
        env.sleep(step);
        slept += step.as_millis() as u64;
        left = left.saturating_sub(step);
    }
    slept
}

fn metric_word(m: Metric) -> &'static str {
    match m {
        Metric::Tokens => "tokens",
        Metric::Calls => "calls",
        Metric::Unknown => "units",
    }
}

fn policy_kind(policy: BudgetPolicy) -> BudgetPolicyKind {
    match policy {
        BudgetPolicy::Off => BudgetPolicyKind::Off,
        BudgetPolicy::Warn => BudgetPolicyKind::Warn,
        BudgetPolicy::Wait => BudgetPolicyKind::Wait,
    }
}

/// `1h 4m`, `3m 20s`, `45s`.
pub fn human_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m {s}s"),
        _ => format!("{h}h {m}m"),
    }
}

fn record(level: darkmux_flow::Level, caller: &BudgetCaller<'_>, payload: darkmux_flow::Payload) -> darkmux_flow::FlowRecord {
    crate::dispatch::build_telemetry_record(
        level,
        darkmux_flow::FlowSource::Budget,
        caller.role_id.unwrap_or("budget"),
        caller.session,
        caller.execution,
        caller.model,
        caller.phase_id,
        payload,
    )
}

fn budget_payload(scope: BudgetScope, message: &str) -> BudgetPayload {
    BudgetPayload {
        scope,
        message: message.to_string(),
        endpoint_id: None,
        dispatch: None,
        policy: None,
        level: None,
        metric: None,
        spent: None,
        limit: None,
        unmetered_calls: None,
        period: None,
        warn_at: None,
        resume_at_ms: None,
        wait_ms: None,
        waited_ms: None,
        reason: None,
        pid: None,
        step_id: None,
        context: None,
    }
}

fn warn(b: &EndpointBudget, br: &Breach, caller: &BudgetCaller<'_>, env: &dyn BudgetEnv) {
    let what = match br.level {
        Some(BreachLevel::AtLimit) => "has reached its budget".to_string(),
        Some(BreachLevel::Early) => format!("is at {}% of its budget", (br.spent.saturating_mul(100)) / br.limit.max(1)),
        Some(BreachLevel::Unknown) => "is over a budget level this build does not name".to_string(),
        None => "is not fully metered".to_string(),
    };
    // Not fully metered is its own fact beside any level: the spend shown is a floor.
    let (floor, unmetered) = match br.unmetered {
        0 => ("", String::new()),
        n => (
            "at least ",
            format!("; {n} call(s) reported no complete token count (no prompt count, or no usage)"),
        ),
    };
    let message = format!(
        "darkmux: ⚠ endpoint `{}` {what}: {floor}{} of {} {} in the last {}{unmetered} ({})",
        b.endpoint_id,
        br.spent,
        br.limit,
        metric_word(br.metric),
        b.period,
        match b.policy {
            // An early warning under `wait` continues too: calls wait only once the budget is reached.
            BudgetPolicy::Wait => "policy wait: continuing; calls wait once the budget is reached",
            _ => "policy warn: continuing",
        }
    );
    env.say(&message);
    env.emit(record(
        darkmux_flow::Level::Warn,
        caller,
        darkmux_flow::Payload::BudgetWarn(BudgetPayload {
            endpoint_id: Some(b.endpoint_id.clone()),
            policy: Some(policy_kind(b.policy)),
            level: br.level,
            metric: Some(br.metric),
            spent: Some(br.spent),
            limit: Some(br.limit),
            unmetered_calls: Some(br.unmetered),
            period: Some(b.period.clone()),
            warn_at: b.warn_at,
            ..budget_payload(BudgetScope::Endpoint, &message)
        }),
    ));
}

fn announce_wait(
    b: &EndpointBudget,
    br: &Breach,
    resume_at: Option<i64>,
    now: i64,
    caller: &BudgetCaller<'_>,
    env: &dyn BudgetEnv,
) {
    let when = match resume_at {
        Some(r) => format!(
            "resuming in about {} (at {})",
            human_duration((r - now).max(0) as u64),
            darkmux_flow::ts_utc_at(r)
        ),
        None => "until its window has room".to_string(),
    };
    let how_to_stop = match caller.session.mission_id() {
        Some(mid) => format!("`darkmux mission abort {mid}` ends the wait without sending"),
        None => "Ctrl-C ends the wait without sending".to_string(),
    };
    let floor = if br.unmetered > 0 { "at least " } else { "" };
    let message = format!(
        "darkmux: endpoint `{}` has reached its budget ({floor}{} of {} {} in the last {}); calls to it are \
         waiting, {when}. {how_to_stop}.",
        b.endpoint_id,
        br.spent,
        br.limit,
        metric_word(br.metric),
        b.period
    );
    env.say(&message);
    env.emit(record(
        darkmux_flow::Level::Warn,
        caller,
        darkmux_flow::Payload::BudgetWait(BudgetPayload {
            endpoint_id: Some(b.endpoint_id.clone()),
            policy: Some(BudgetPolicyKind::Wait),
            metric: Some(br.metric),
            spent: Some(br.spent),
            limit: Some(br.limit),
            unmetered_calls: Some(br.unmetered),
            period: Some(b.period.clone()),
            resume_at_ms: resume_at.map(|r| r.saturating_mul(1_000) as u64),
            wait_ms: resume_at.map(|r| (r - now).max(0).saturating_mul(1_000) as u64),
            pid: Some(std::process::id()),
            ..budget_payload(BudgetScope::Endpoint, &message)
        }),
    ));
}

fn resume_if_waited(b: &EndpointBudget, caller: &BudgetCaller<'_>, env: &dyn BudgetEnv, waited_ms: u64) {
    if waited_ms == 0 {
        return;
    }
    let message = format!(
        "darkmux: endpoint `{}` has room again after waiting {}; resuming",
        b.endpoint_id,
        human_duration(waited_ms / 1000)
    );
    env.say(&message);
    env.emit(record(
        darkmux_flow::Level::Info,
        caller,
        darkmux_flow::Payload::BudgetResume(BudgetPayload {
            endpoint_id: Some(b.endpoint_id.clone()),
            waited_ms: Some(waited_ms),
            pid: Some(std::process::id()),
            ..budget_payload(BudgetScope::Endpoint, &message)
        }),
    ));
}


/// The runtime echoes it into rest events, so a budget rest reads as its own state, not thermal.
pub const PACE_REASON: &str = "budget";

/// How often the pacer re-reads the window while NOT waiting. While it
/// waits it re-reads on every sampler tick (~2 s).
pub const PACER_CHECK_MS: u64 = 5_000;
/// How often a waiting pacer re-reads the endpoint's limits from the
/// registry (a raised or switched-off budget releases the wait).
pub const PACER_RELOAD_MS: u64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PacerEvent {
    Paused { state: String },
    Resumed { state: String },
    /// The run was stopped while the pacer held it: never released, ended as an interrupt is. Reported once.
    Stopped { reason: String },
}

/// What the other governors hold on the pace file this tick; see `pace_file`'s module doc.
pub use crate::pace_file::OtherPacing;

/// (#1187) The budget gate for calls made inside the runtime container: rides the host sampler and pauses
/// the runtime between turns through the pace file, yielding to thermal and battery pauses.
pub struct BudgetPacer {
    budget: EndpointBudget,
    profiles_file: Option<String>,
    since_check_ms: u64,
    since_reload_ms: u64,
    checked_once: bool,
    pausing: bool,
    waited_ms: u64,
    announced: Option<Option<i64>>,
    /// The run was stopped and `Stopped` was reported: hold, never release.
    stopped: bool,
}

impl BudgetPacer {
    pub fn new(budget: EndpointBudget, profiles_file: Option<String>) -> Self {
        BudgetPacer {
            budget,
            profiles_file,
            since_check_ms: 0,
            since_reload_ms: 0,
            checked_once: false,
            pausing: false,
            waited_ms: 0,
            announced: None,
            stopped: false,
        }
    }

    pub fn is_pausing(&self) -> bool {
        self.pausing
    }

    /// The endpoint id; the rest reason reads "budget · <id>".
    fn state(&self) -> String {
        self.budget.endpoint_id.clone()
    }

    /// `elapsed_ms` is the real gap since the last tick.
    pub fn on_tick(
        &mut self,
        elapsed_ms: u64,
        host_out: &Path,
        others: &OtherPacing,
        caller: &BudgetCaller<'_>,
        env: &dyn BudgetEnv,
    ) -> Option<PacerEvent> {
        self.since_check_ms = self.since_check_ms.saturating_add(elapsed_ms);
        if self.stopped {
            // Reported already; keep holding (the sampler is ending the run).
            if self.pausing {
                self.hold(host_out, others);
            }
            return None;
        }
        if self.pausing {
            if let ControlFlow::Break(event) = self.while_holding(elapsed_ms, host_out, others, caller, env) {
                return event;
            }
        }
        if !self.check_due() {
            return None;
        }
        self.checked_once = true;
        self.since_check_ms = 0;
        let now = env.now();
        let entries = env.window(&self.budget, now);
        let verdict = evaluate(&self.budget, &entries, now);
        self.act_on(verdict, now, host_out, others, caller, env)
    }

    /// A stopped run is never released and ends here; otherwise held time counts as pause and the limits are
    /// re-read every [`PACER_RELOAD_MS`].
    fn while_holding(
        &mut self,
        elapsed_ms: u64,
        host_out: &Path,
        others: &OtherPacing,
        caller: &BudgetCaller<'_>,
        env: &dyn BudgetEnv,
    ) -> ControlFlow<Option<PacerEvent>> {
        if let Some(reason) = env.stop_reason(caller) {
            return ControlFlow::Break(Some(self.stop(reason, caller, env)));
        }
        self.waited_ms = self.waited_ms.saturating_add(elapsed_ms);
        env.paused(elapsed_ms);
        self.since_reload_ms = self.since_reload_ms.saturating_add(elapsed_ms);
        if self.since_reload_ms < PACER_RELOAD_MS {
            return ControlFlow::Continue(());
        }
        self.since_reload_ms = 0;
        match env.reload(&self.budget.endpoint_id, self.profiles_file.as_deref()) {
            Some(Some(fresh)) => self.budget = fresh,
            Some(None) => return ControlFlow::Break(self.release(host_out, others, caller, env)),
            None => {}
        }
        ControlFlow::Continue(())
    }

    /// Whether this tick judges the window: every tick while holding, the
    /// first tick, then every [`PACER_CHECK_MS`].
    fn check_due(&self) -> bool {
        self.pausing || !self.checked_once || self.since_check_ms >= PACER_CHECK_MS
    }

    /// Written unless another governor is pausing: theirs is the stronger reason to hold.
    fn hold(&self, host_out: &Path, others: &OtherPacing) {
        if !others.pausing {
            crate::pace_file::write(host_out, true, PACE_REASON, &self.state());
        }
    }

    /// Under `wait` a full window holds the runtime, a `warn` breach is surfaced once, else a hold is released.
    fn act_on(
        &mut self,
        verdict: Verdict,
        now: i64,
        host_out: &Path,
        others: &OtherPacing,
        caller: &BudgetCaller<'_>,
        env: &dyn BudgetEnv,
    ) -> Option<PacerEvent> {
        let key = format!("endpoint:{}", self.budget.endpoint_id);
        match verdict {
            Verdict::Wait { breach, resume_at } => {
                if let Some(reason) = env.stop_reason(caller) {
                    // A stopped run whose window is full: hold it (never let
                    // another turn go out) and end it.
                    self.hold(host_out, others);
                    self.pausing = true;
                    return Some(self.stop(reason, caller, env));
                }
                if self.announced != Some(resume_at) {
                    announce_wait(&self.budget, &breach, resume_at, now, caller, env);
                    self.announced = Some(resume_at);
                }
                env.set_surfaced(&key, Some(Surfaced::of(&breach)));
                self.hold(host_out, others);
                if self.pausing {
                    return None;
                }
                self.pausing = true;
                Some(PacerEvent::Paused { state: self.state() })
            }
            Verdict::Warn(br) => {
                if Surfaced::of(&br).is_news_after(env.last_surfaced(&key)) {
                    warn(&self.budget, &br, caller, env);
                }
                env.set_surfaced(&key, Some(Surfaced::of(&br)));
                self.release(host_out, others, caller, env)
            }
            Verdict::Proceed => {
                env.set_surfaced(&key, None);
                self.release(host_out, others, caller, env)
            }
        }
    }

    fn release(
        &mut self,
        host_out: &Path,
        others: &OtherPacing,
        caller: &BudgetCaller<'_>,
        env: &dyn BudgetEnv,
    ) -> Option<PacerEvent> {
        if !self.pausing {
            return None;
        }
        // A held run checks the stop first in `on_tick`, so a stopped run never reaches here.
        self.pausing = false;
        self.announced = None;
        let state = self.state();
        crate::pace_file::release(host_out, others, PACE_REASON, &state);
        resume_if_waited(&self.budget, caller, env, self.waited_ms.max(1));
        self.waited_ms = 0;
        Some(PacerEvent::Resumed { state })
    }
}

impl BudgetPacer {
    /// A CLI line, and a `budget.stop` record when a wait was announced. The sampler ends the run.
    fn stop(&mut self, reason: String, caller: &BudgetCaller<'_>, env: &dyn BudgetEnv) -> PacerEvent {
        self.stopped = true;
        let message = format!(
            "darkmux: stopped waiting on endpoint `{}`'s budget: {reason}; ending the run, nothing more is sent",
            self.budget.endpoint_id
        );
        env.say(&message);
        if self.announced.is_some() {
            stop_record(&self.budget.endpoint_id, &reason, self.waited_ms, &message, caller, env);
        }
        PacerEvent::Stopped { reason }
    }
}


/// What production call sites use, so a behavioral test sees the settle they perform.
pub fn settle_dispatch_live(
    bucket: &Mutex<crate::dispatch_budget::DispatchBudget>,
    actual: u64,
    label: &str,
    caller: &BudgetCaller<'_>,
) {
    with_env(|env| settle_dispatch(bucket, actual, label, caller, env))
}

/// Surfaces the breach once, if this call's spend reached the cap. `label` names the dispatch.
pub fn settle_dispatch(
    bucket: &Mutex<crate::dispatch_budget::DispatchBudget>,
    actual: u64,
    label: &str,
    caller: &BudgetCaller<'_>,
    env: &dyn BudgetEnv,
) {
    let breach = {
        let mut b = bucket.lock().unwrap_or_else(|p| p.into_inner());
        b.settle(actual);
        b.take_breach()
    };
    let Some(br) = breach else { return };
    let message = format!(
        "darkmux: ⚠ dispatch `{label}` has reached its per-dispatch cap: {} of {} tokens \
         (limits.tokens_per_dispatch); policy warn: continuing",
        br.used, br.budget
    );
    env.say(&message);
    env.emit(record(
        darkmux_flow::Level::Warn,
        caller,
        darkmux_flow::Payload::BudgetWarn(BudgetPayload {
            dispatch: Some(label.to_string()),
            policy: Some(BudgetPolicyKind::Warn),
            level: Some(BreachLevel::AtLimit),
            metric: Some(Metric::Tokens),
            spent: Some(br.used),
            limit: Some(br.budget),
            ..budget_payload(BudgetScope::Dispatch, &message)
        }),
    ));
}


/// A wait still in progress, read back from the flow log.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct ActiveWait {
    /// `endpoint` (the one budget that waits).
    pub scope: String,
    /// The endpoint id.
    pub subject: String,
    pub mission_id: Option<String>,
    pub execution_id: Option<String>,
    /// When it resumes, when known (`YYYY-MM-DDTHH:MM:SSZ`).
    pub resume_at: Option<String>,
    /// Seconds from `now` to `resume_at`.
    pub resumes_in_secs: Option<u64>,
    pub message: String,
}

/// A wait lasts at most the widest window it waits on; never less than a day.
pub fn waits_lookback_secs(widest_window_secs: Option<u64>) -> u64 {
    widest_window_secs.unwrap_or(0).max(86_400)
}

pub fn widest_window_secs(reg: &darkmux_types::ProfileRegistry) -> Option<u64> {
    reg.endpoints
        .values()
        .filter_map(|ep| ep.known_limits()?.window_budget().map(|w| w.period_secs))
        .max()
}

/// (scope, subject, session, pid): one process's wait on one subject.
type WaitKey = (String, String, String, u64);

/// Every wait still open at `now`: the newest `budget.wait` per key with no later `budget.resume`, a live
/// process, an unstopped run and a resume time not passed. For `darkmux mission status`.
pub fn active_waits(dir: &Path, now: i64, lookback_secs: u64, alive: &dyn Fn(u32) -> bool) -> Vec<ActiveWait> {
    let mut latest: BTreeMap<WaitKey, (bool, serde_json::Value, BudgetPayload)> = BTreeMap::new();
    let mut day = (now - lookback_secs as i64).div_euclid(86_400) * 86_400;
    let last = darkmux_flow::day_utc_at(now);
    while darkmux_flow::day_utc_at(day) <= last {
        let stem = darkmux_flow::day_utc_at(day);
        day += 86_400;
        let Ok(text) = std::fs::read_to_string(dir.join(format!("{stem}.jsonl"))) else { continue };
        // Cheap pre-filter: only a budget record can be one of the three.
        for v in text.lines().filter(|l| l.contains("\"budget.")).filter_map(darkmux_flow::reader::parse_value) {
            let (waiting, p) = match darkmux_flow::reader::payload_of(&v) {
                Some(darkmux_flow::Payload::BudgetWait(p)) => (true, p),
                Some(darkmux_flow::Payload::BudgetResume(p) | darkmux_flow::Payload::BudgetStop(p)) => (false, p),
                _ => continue,
            };
            let scope = serde_json::to_value(p.scope).ok().and_then(|x| x.as_str().map(str::to_string)).unwrap_or_default();
            let subject = p.endpoint_id.clone().unwrap_or_default();
            let session = v.get("session_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let pid = u64::from(p.pid.unwrap_or(0));
            latest.insert((scope, subject, session, pid), (waiting, v, p));
        }
    }
    latest
        .into_iter()
        .filter_map(|((scope, subject, session, pid), (waiting, v, p))| {
            if !waiting || !alive(pid as u32) {
                return None;
            }
            let s = |k: &str| v.get(k).and_then(|x| x.as_str());
            if run_stop_reason(s("mission_id"), s("phase_id")).is_some() {
                return None;
            }
            let resume_secs = p.resume_at_ms.map(|ms| (ms / 1_000) as i64);
            let resume_at = resume_secs.map(darkmux_flow::ts_utc_at);
            if resume_secs.is_some_and(|r| r + 1 < now) {
                return None;
            }
            Some(ActiveWait {
                scope,
                subject,
                mission_id: s("mission_id").map(str::to_string),
                execution_id: (!session.is_empty()).then_some(session),
                resume_at,
                resumes_in_secs: resume_secs.map(|r| (r - now).max(0) as u64),
                message: p.message,
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "budget_tests.rs"]
pub(crate) mod tests;
