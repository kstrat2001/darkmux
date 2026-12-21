//! (#2902 steps 3 and 4) Endpoints: where a model's requests go, and what
//! darkmux does there.
//!
//! darkmux records what it INVOKED (the endpoint and the model) and never
//! classifies an endpoint by where it is or what it costs. The one
//! distinction it draws is what darkmux itself DOES at the endpoint,
//! [`EndpointKind`]: on a managed endpoint it loads and unloads models
//! (`lms`), on an unmanaged one it only sends requests.
//!
//! An endpoint is declared once in the registry's `endpoints` map and named
//! by id from each profile model (`"endpoint": "<id>"`). A profile model has
//! no inline endpoint object: 4.0 refuses one, naming the rewrite
//! ([`crate::ProfileRegistry::inline_endpoint_rewrites`]). Everything that
//! decides a URL, a dialect, a host or a credential source reads a
//! [`ModelEndpoint`] through the methods here, so the rules live in one
//! place.

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};

/// What darkmux does at an endpoint: its own action, never the endpoint's
/// location, owner or cost.
///
/// An enum so a later kind is additive: every `match` on this type then names
/// what darkmux does for the new one. (A fleet machine is not a kind: running
/// on another machine is a property of the profile address.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// darkmux manages what is loaded: it runs the backend's own tool to load
    /// and unload models, dispatches to its own `darkmux:`-namespaced
    /// instance (#2240), and knows the loaded model and window because it
    /// loaded them. The address is the machine's configured backend URL
    /// (`lmstudio_url` for LM Studio), never a per-endpoint `url`.
    Managed(ManagedBackend),
    /// darkmux only sends requests. What serves them can change without
    /// darkmux seeing it; darkmux knows the model it requested and whatever
    /// the response reports, nothing more.
    Unmanaged,
}

impl EndpointKind {
    pub fn is_managed(self) -> bool {
        matches!(self, EndpointKind::Managed(_))
    }

    /// (#3453) Whether darkmux serves this kind by starting a server of its
    /// own for the profile's model ([`ManagedBackend::starts_servers`]).
    pub fn starts_servers(self) -> bool {
        match self {
            EndpointKind::Managed(backend) => backend.starts_servers(),
            EndpointKind::Unmanaged => false,
        }
    }

    /// The dialect this kind speaks when the endpoint declares none.
    pub fn default_dialect(self) -> Dialect {
        match self {
            EndpointKind::Managed(ManagedBackend::Lmstudio) => Dialect::ChatCompletionsMaxTokens,
            // (#3448) What `tensorfold-native serve` answered on this machine
            // as a plain `url` endpoint before darkmux managed it.
            EndpointKind::Managed(ManagedBackend::Tensorfold) => Dialect::ChatCompletions,
            // (#3453) What rec's own server answered as a plain `url`
            // endpoint (`chat-completions`, the unmanaged default) before
            // darkmux managed it.
            EndpointKind::Managed(ManagedBackend::Flint) => Dialect::ChatCompletions,
            EndpointKind::Unmanaged => Dialect::ChatCompletions,
        }
    }

    /// (#3833) What this kind does with a trailing assistant message when
    /// the endpoint declares nothing. LM Studio continues it (verified,
    /// `Message::assistant_prefill` in the runtime). No other kind is assumed
    /// to: a prefill sent to a server that restarts it silently starts the
    /// cut-off turn over, while the note that replaces it works everywhere.
    pub fn default_assistant_prefill(self) -> AssistantPrefill {
        match self {
            EndpointKind::Managed(ManagedBackend::Lmstudio) => AssistantPrefill::Continues,
            EndpointKind::Managed(ManagedBackend::Tensorfold | ManagedBackend::Flint) | EndpointKind::Unmanaged => {
                AssistantPrefill::Restarts
            }
        }
    }
}

/// The backend darkmux manages at a managed endpoint. Named only as a VALUE
/// (`"managed": "lmstudio"`), never in a field or type name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ManagedBackend {
    /// LM Studio, loaded and unloaded through `lms`.
    Lmstudio,
    /// (#3448) Tensorfold: one model per server process, so darkmux loads a
    /// model by starting `tensorfold-native serve` on the endpoint's `port`
    /// and unloads it by stopping the server it started.
    Tensorfold,
    /// (#3453) rec's Flint: one model per server process, so darkmux loads it
    /// by starting rec's own `rec-mlx serve flint` on the endpoint's `port`
    /// (paths read from rec's install) and unloads it by stopping that server.
    Flint,
}

impl ManagedBackend {
    /// (#3453) Whether darkmux loads a model here by starting a server of its
    /// own (one model per server process) rather than asking a running
    /// server to load one. Every `Managed(_)` decision that differs for such
    /// an engine asks this, so a new one is named here once.
    pub fn starts_servers(self) -> bool {
        match self {
            ManagedBackend::Lmstudio => false,
            ManagedBackend::Tensorfold | ManagedBackend::Flint => true,
        }
    }

    /// Where this backend's endpoint is served, for a refusal that names it.
    fn address_rule(self) -> &'static str {
        match self {
            ManagedBackend::Lmstudio => "darkmux sends to the machine's LM Studio at `lmstudio_url`",
            ManagedBackend::Tensorfold | ManagedBackend::Flint => "darkmux serves it on this machine at its `port`",
        }
    }

    /// The backend's name in an operator message.
    pub(crate) fn display(self) -> &'static str {
        match self {
            ManagedBackend::Lmstudio => "LM Studio",
            ManagedBackend::Tensorfold => "Tensorfold",
            ManagedBackend::Flint => "Flint",
        }
    }
}

/// The request shape an endpoint accepts. Both are OpenAI-compatible chat
/// completions; they differ in the fields around the messages, which are
/// assembled identically for both (contract 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Dialect {
    /// `max_completion_tokens`, an optional `reasoning_effort`, no
    /// `temperature`: what hosted reasoning models require (they reject
    /// `max_tokens` and a non-default temperature). The default for an
    /// unmanaged endpoint.
    ChatCompletions,
    /// `max_tokens` and `temperature` (and, for a single-shot call,
    /// `"stream": false`); `reasoning_effort` is never sent. What LM Studio
    /// takes; the default for a managed endpoint.
    ChatCompletionsMaxTokens,
    /// (#3162) Anthropic's native Messages API at `{url}/messages`:
    /// `max_tokens`, a top-level `system`, no `temperature` or
    /// `reasoning_effort`. The one dialect with prompt caching on Claude
    /// endpoints (the OpenAI-compatible layer neither caches nor reports it).
    Messages,
}

impl Dialect {
    /// The request field that carries the completion cap.
    pub fn cap_field(self) -> &'static str {
        match self {
            Dialect::ChatCompletions => "max_completion_tokens",
            Dialect::ChatCompletionsMaxTokens | Dialect::Messages => "max_tokens",
        }
    }

    /// The `serde` spelling, for messages and the runtime's `--dialect` flag.
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

/// (#2947) `"a"`, `"a" and "b"`, `"a", "b" and "c"`: a value list for an
/// endpoint refusal, generated from the enum's own table.
fn quoted_tokens<T: crate::config_enum::ConfigEnum>() -> String {
    let q: Vec<String> = T::TOKENS.iter().map(|t| format!("\"{t}\"")).collect();
    match q.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

// (#2947) The value tables for the two per-endpoint enums. They stay
// `serde`-deserialized through `Lenient<T>` (an unknown value is kept and
// refused by name at use); these give them the same token + meaning table
// every config enum has, and `serde_spelling_matches_the_config_enum_token`
// pins that `serde`'s spelling and the table cannot drift apart.
crate::config_enum!(ManagedBackend, "managed backend", [
    Lmstudio = "lmstudio" => "LM Studio, loaded and unloaded through `lms`",
    Tensorfold = "tensorfold" => "Tensorfold: darkmux starts and stops `tensorfold-native serve` on the endpoint's `port`",
    Flint = "flint" => "rec's Flint: darkmux starts and stops rec's `rec-mlx serve flint` on the endpoint's `port`",
]);
crate::config_enum!(Dialect, "endpoint dialect", [
    ChatCompletions = "chat-completions" =>
        "`max_completion_tokens` + optional `reasoning_effort`, no `temperature` (unmanaged default)",
    ChatCompletionsMaxTokens = "chat-completions-max-tokens" =>
        "`max_tokens` + `temperature`, no `reasoning_effort` (managed LM Studio default)",
    Messages = "messages" =>
        "Anthropic's native Messages API at `{url}/messages`, with prompt caching (Claude endpoints)",
]);

/// (#3397) Which machine served an unmanaged endpoint's runs, as far as
/// darkmux can vouch: the one that submits them, or one whose hardware it
/// does not know. Declared per endpoint (`"hardware"`) for every `url`
/// endpoint whose host the built-in provider registry
/// ([`crate::provider`]) does not list; a listed host is always `unknown`,
/// and a managed (LM Studio) endpoint always the submitting machine.
/// darkmux never infers it from the address: the same Mac can serve a model
/// to itself on one port and to another machine on the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Hardware {
    /// The machine that submits the run served it: its chip, memory and
    /// power figures are the run's own.
    SubmittingMachine,
    /// Another machine served it (a provider's, or another Mac): the
    /// submitting machine's figures describe a waiting client.
    Unknown,
}

crate::config_enum!(Hardware, "endpoint hardware", [
    SubmittingMachine = "submitting-machine" =>
        "this machine serves the endpoint, so a run's hardware figures are its own",
    Unknown = "unknown" =>
        "another machine serves it (a provider, or another Mac), so its hardware is not known",
]);

impl Hardware {
    /// The `serde` spelling, for a bundle and a message.
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

/// (#3833) What an endpoint does with a conversation that ends on an
/// assistant message, which is how the runtime hands back a turn cut off at
/// the output limit. Declared per endpoint (`"assistant_prefill"`) where it
/// differs from the kind's default ([`EndpointKind::default_assistant_prefill`]).
/// Read leniently: an unknown value is kept and refused by name at use and
/// at preflight (contract 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AssistantPrefill {
    /// It continues that message, so the cut-off turn resumes mid-sentence.
    Continues,
    /// It closes that message and opens a new turn, so darkmux sends the
    /// cut-off turn as a note instead.
    Restarts,
}

crate::config_enum!(AssistantPrefill, "endpoint assistant prefill", [
    Continues = "continues" =>
        "the endpoint continues a trailing assistant message, so a cut-off turn is handed back as one (LM Studio default)",
    Restarts = "restarts" =>
        "the endpoint opens a new turn after one, so a cut-off turn is sent as a `[darkmux-runtime]` note (default elsewhere)",
]);

impl AssistantPrefill {
    /// The `serde` spelling, for a message and the runtime's
    /// `--assistant-prefill` flag.
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

/// (#3397) How darkmux knows which machine served an endpoint's runs. The
/// one classification: the lab run's snapshot and `lab submit` both read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareBasis {
    /// A managed (LM Studio) endpoint: always the submitting machine.
    Managed,
    /// An unmanaged endpoint on a host the built-in registry lists: always
    /// `unknown`, served by this provider.
    Provider(&'static crate::provider::Provider),
    /// Any other unmanaged endpoint, which declares `hardware`.
    Declared(Hardware),
    /// Any other unmanaged endpoint that declares none (or a value this
    /// darkmux does not know, which preflight refuses).
    Undeclared,
    /// An endpoint darkmux cannot use as written (`kind()` refuses it).
    Unusable,
    /// (#3399 review) An unmanaged endpoint whose host darkmux cannot read
    /// unambiguously ([`readable_host`]): a client may reach a provider there
    /// that darkmux would not see, so it fixes no answer, the declaration is
    /// never taken, and every dispatching preflight refuses the endpoint.
    UnreadableHost,
}

impl HardwareBasis {
    /// The hardware it fixes, when it fixes one.
    pub fn hardware(self) -> Option<Hardware> {
        match self {
            HardwareBasis::Managed => Some(Hardware::SubmittingMachine),
            HardwareBasis::Provider(_) => Some(Hardware::Unknown),
            HardwareBasis::Declared(h) => Some(h),
            HardwareBasis::Undeclared | HardwareBasis::Unusable | HardwareBasis::UnreadableHost => None,
        }
    }
}

/// (#2902 step 5) What darkmux does when an endpoint's budget is reached.
/// Registered on the #2947 `ConfigEnum` rule: an unregistered value is
/// refused at preflight, never resolved to a fallback. `wait` governs the
/// rolling `window` only (a dispatch's own spend never expires, so nothing
/// would free room under `tokens_per_dispatch`); there the cap warns.
///
/// There is deliberately no action that stops a run: a hard stop is the
/// operator's own `darkmux mission abort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BudgetPolicy {
    /// Nothing is counted.
    Off,
    /// A breach is surfaced (CLI line, flow record, doctor) and the work
    /// keeps going.
    Warn,
    /// Calls to the endpoint pause until the budget has room again (for a
    /// rolling window: until enough of it has expired), then resume. The
    /// run is never killed and no work is lost.
    Wait,
}

crate::config_enum!(BudgetPolicy, "budget policy", [
    Off = "off" => "nothing is counted",
    Warn = "warn" => "a breach is surfaced and the work keeps going (the default once a budget is set)",
    Wait = "wait" => "calls pause until the budget has room again, then resume; the run is never stopped",
]);

impl BudgetPolicy {
    /// True when the policy counts spend at all.
    pub fn counts(self) -> bool {
        !matches!(self, BudgetPolicy::Off)
    }
}

/// Standard usage limits for one endpoint, managed or not (#3035: "remote"
/// was the wrong axis, so the old `remote.*` knobs live here, per endpoint).
///
/// **Spend limits apply to any endpoint.** `tokens_per_dispatch` caps what
/// ONE dispatch (one role execution) may spend there; `window` is a rolling
/// budget (`tokens`, `calls`, or both, over `period`) summed from this
/// machine's usage records, which carry the endpoint's id (`endpoint_id`),
/// so the endpoint must be declared in the `endpoints` map and named by id.
/// `policy` (`off` / `warn` / `wait`, see [`BudgetPolicy`]) says what a
/// breach does, and absent means `warn` once a budget is set; with none,
/// nothing is counted. `warn_at` is an early warning at a fraction of the
/// `window` budget. Under `wait` a dispatch that finds the window full
/// pauses in place, holding its seat, until the window has room.
///
/// **`concurrent_calls` is for an endpoint darkmux does NOT manage.** It is
/// how many calls to it run at once; absent, they run one at a time and
/// darkmux says so once per process (it never guesses a number). On a managed
/// endpoint darkmux's scheduler owns parallelism (residency and the
/// backend's parallel slots), so declaring it there is refused
/// ([`ModelEndpoint::validate`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UsageLimits {
    /// Tokens one dispatch (one role execution) may spend at this endpoint,
    /// managed or not. Reaching it is surfaced once (`warn`) and the dispatch
    /// keeps going; `0` is no cap (a `0` bound is unbounded, never
    /// "instantly"). A whole-run budget is `window`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_dispatch: Option<u64>,
    /// Calls in flight at once, on an endpoint darkmux does not manage;
    /// refused on a managed one. Absent: one at a time, within ONE darkmux
    /// process (two missions, radio or a fleet job at the same endpoint are not
    /// serialized together). `0` is unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrent_calls: Option<u32>,
    /// A budget over a rolling period of time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<UsageWindow>,
    /// What a breach does. Absent: `warn` once a budget is set (with no
    /// budget set, nothing is counted either way). `wait` needs a `window`.
    /// Read leniently: an unknown value is kept and refused by name at
    /// preflight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Lenient<BudgetPolicy>>,
    /// An early warning at this fraction of the budget (e.g. `0.8`), ahead
    /// of the at-limit one. Unset: only the at-limit warning fires; darkmux
    /// never picks a threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_at: Option<f64>,
    /// (#3160) The longest a `wait` may hold one call, as a period
    /// (`"30m"`, `"2h"`, `"1d"`). A wait whose window frees later than that
    /// fails at once, naming when it would have room, instead of holding the
    /// call past what the caller can outlive (a CI job's timeout). Only
    /// under `wait`; `0` is no bound; absent, a wait holds until the window
    /// has room, however long that is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait: Option<String>,
    /// Forward-compat overflow.
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// A usage budget over a ROLLING period (`"period": "1d"` is the last 24
/// hours from now, with no calendar reset), in tokens, calls, or both.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UsageWindow {
    /// `<n>m`, `<n>h` or `<n>d`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<u64>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3035) How many calls to an unmanaged endpoint run at once, given its declared
/// `limits.concurrent_calls`: the number (`0` is unbounded, the darkmux bound
/// convention), else one (darkmux never guesses a number). The one rule; the
/// scheduler's batches and a fleet receiver's seat book both ask here.
pub fn concurrent_width(declared: Option<u32>) -> usize {
    declared.map_or(1, |n| crate::config_access::jobs_at_once(n as usize))
}

impl UsageWindow {
    /// True when a number is set: a window with neither `tokens` nor
    /// `calls` (the shipped example's all-null shape) is no budget.
    pub fn is_set(&self) -> bool {
        self.tokens.is_some() || self.calls.is_some()
    }

    /// The period in seconds, when it parses.
    pub fn period_secs(&self) -> Option<u64> {
        self.period.as_deref().and_then(period_secs)
    }
}

/// A window budget ready to enforce: the parsed period and the numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBudget {
    pub period_secs: u64,
    pub tokens: Option<u64>,
    pub calls: Option<u64>,
}

impl UsageLimits {
    /// One line for `darkmux doctor`, e.g. `500000 tokens/dispatch · 2
    /// concurrent calls · 2000000 tokens, 400 calls per 1d`. Empty when no
    /// limit is set.
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(n) = self.tokens_per_dispatch {
            parts.push(format!("{n} tokens/dispatch"));
        }
        if let Some(n) = self.concurrent_calls {
            parts.push(format!("{n} concurrent calls"));
        }
        if let Some(w) = &self.window {
            let mut budget: Vec<String> = Vec::new();
            if let Some(t) = w.tokens {
                budget.push(format!("{t} tokens"));
            }
            if let Some(c) = w.calls {
                budget.push(format!("{c} calls"));
            }
            if !budget.is_empty() {
                let period = w.period.as_deref().unwrap_or("(no period)");
                parts.push(format!("{} per {period}", budget.join(", ")));
            }
        }
        if let (Some(_), Some(m)) = (self.max_wait_secs(), self.max_wait.as_deref()) {
            parts.push(format!("waits at most {m}"));
        }
        parts.join(" · ")
    }

    /// True when any spend budget is set: the rolling `window`, or a
    /// per-dispatch cap (a `0` cap is no cap).
    pub fn has_budget(&self) -> bool {
        self.window.as_ref().is_some_and(UsageWindow::is_set) || self.dispatch_cap().is_some()
    }

    /// The per-dispatch token cap, when one is set (`0` is none).
    pub fn dispatch_cap(&self) -> Option<u64> {
        self.tokens_per_dispatch.filter(|n| *n > 0)
    }

    /// (#3160) The `max_wait` bound in seconds, when one is set, parses, and
    /// is not `0`.
    pub fn max_wait_secs(&self) -> Option<u64> {
        self.max_wait.as_deref().and_then(period_secs).filter(|s| *s > 0)
    }

    /// `warn_at` is a fraction strictly between 0 and 1.
    fn validate_warn_at(&self) -> Result<(), String> {
        match self.warn_at {
            Some(f) if !(f.is_finite() && f > 0.0 && f < 1.0) => {
                Err(format!("limits.warn_at must be a fraction between 0 and 1 (e.g. 0.8), got {f}"))
            }
            _ => Ok(()),
        }
    }

    /// `max_wait` is a period, and it bounds only a `wait`.
    fn validate_max_wait(&self) -> Result<(), String> {
        let Some(m) = self.max_wait.as_deref() else { return Ok(()) };
        // (zero doctrine) `0` in any unit is no bound, never "instantly".
        let zero = m.strip_suffix(['m', 'h', 'd']).is_some_and(|n| n.parse() == Ok(0u64));
        if !zero && !is_period(m) {
            return Err(format!("limits.max_wait must be `<n>m`, `<n>h` or `<n>d` (got {m:?})"));
        }
        if self.max_wait_secs().is_some() && self.resolved_policy() != Ok(BudgetPolicy::Wait) {
            return Err("limits.max_wait bounds a wait, and only policy `wait` waits: set policy `wait`, or \
                 drop max_wait"
                .to_string());
        }
        Ok(())
    }

    /// The window budget, when one is set and its period parses.
    pub fn window_budget(&self) -> Option<WindowBudget> {
        let w = self.window.as_ref().filter(|w| w.is_set())?;
        Some(WindowBudget { period_secs: w.period_secs()?, tokens: w.tokens, calls: w.calls })
    }

    /// The policy in force. Written: that value (an unregistered one is an
    /// error naming it). Absent: `warn` when a budget is set (a window or a
    /// per-dispatch cap), `off` otherwise, so a budget the operator writes
    /// warns by default and no budget counts nothing.
    pub fn resolved_policy(&self) -> Result<BudgetPolicy, String> {
        match &self.policy {
            Some(Lenient::Known(p)) => Ok(*p),
            Some(Lenient::Unrecognized(raw)) => Err(raw.as_str().map(str::to_string).unwrap_or_else(|| raw.to_string())),
            None if self.has_budget() => Ok(BudgetPolicy::Warn),
            None => Ok(BudgetPolicy::Off),
        }
    }

    /// A counting policy needs a budget to govern, and `wait` needs a rolling
    /// window (a dispatch's own spend never expires, so nothing would free
    /// room under `tokens_per_dispatch` alone).
    fn validate_policy_has_a_budget(&self, p: BudgetPolicy) -> Result<(), String> {
        if p.counts() && !self.has_budget() {
            return Err(format!(
                "limits.policy `{}` is set but no budget is: a policy with no budget governs \
                 nothing. Set `tokens_per_dispatch` or `window` (`period` and `tokens` or `calls`), \
                 or drop `policy`",
                crate::config_enum::ConfigEnum::token(p)
            ));
        }
        if p == BudgetPolicy::Wait && !self.window.as_ref().is_some_and(UsageWindow::is_set) {
            return Err("limits.policy `wait` needs a rolling `window` budget: a dispatch's own spend never \
                 expires, so nothing would free room under `tokens_per_dispatch` alone. Set `window`, \
                 or use `warn`"
                .to_string());
        }
        Ok(())
    }

    /// Shape checks: the window's period, `warn_at`'s range, and the
    /// policy's value.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(Lenient::Known(p)) = &self.policy {
            self.validate_policy_has_a_budget(*p)?;
        }
        if let Some(w) = &self.window {
            // (zero doctrine) A `0` on a darkmux bound means unbounded,
            // never "instantly"; a zero budget would be an eternal wait, so
            // it is refused rather than read either way. Under `off` the
            // number is inert (nothing is counted), so it is left alone:
            // `off` is exactly what the refusal tells the operator to set.
            let off = matches!(&self.policy, Some(Lenient::Known(p)) if !p.counts());
            for (field, n) in [("tokens", w.tokens), ("calls", w.calls)] {
                if !off && n == Some(0) {
                    return Err(format!(
                        "limits.window.{field} is 0: 0 is not a budget; set policy off to turn it off"
                    ));
                }
            }
            if !w.is_set() && w.period.is_some() {
                return Err("limits.window sets neither `tokens` nor `calls`".to_string());
            }
            if w.is_set() {
                match w.period.as_deref() {
                    Some(p) if is_period(p) => {}
                    Some(p) => {
                        return Err(format!(
                            "limits.window.period must be `<n>m`, `<n>h` or `<n>d` (got {p:?})"
                        ))
                    }
                    None => return Err("limits.window needs a `period` (`<n>m`, `<n>h` or `<n>d`)".to_string()),
                }
            }
        }
        self.validate_max_wait()?;
        self.validate_warn_at()?;
        if let Err(raw) = self.resolved_policy() {
            return Err(format!(
                "limits.policy `{raw}` is not a budget policy; valid: {}",
                <BudgetPolicy as crate::config_enum::ConfigEnum>::TOKENS.join(", ")
            ));
        }
        Ok(())
    }
}

/// `<n>m`, `<n>h` or `<n>d` in seconds, `n >= 1`.
pub fn period_secs(p: &str) -> Option<u64> {
    let unit = p.chars().last()?;
    let n: u64 = p[..p.len() - unit.len_utf8()].parse().ok().filter(|n| *n >= 1)?;
    let per = match unit {
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return None,
    };
    n.checked_mul(per)
}

/// `<n>m`, `<n>h` or `<n>d` with `n >= 1`.
fn is_period(p: &str) -> bool {
    period_secs(p).is_some()
}

/// (#2902 review M1) A value read leniently: the known shape, or whatever was
/// written when it does not match (a newer darkmux's value, a typo). An
/// unknown value never fails the registry parse (contract 7); the consumer
/// that needs the value refuses it by name, and `darkmux doctor` reports it.
/// It serializes back as the JSON value that was read (a string or object
/// verbatim; a number outside the integer range comes back in float form,
/// e.g. `1e+23`). Nothing writes `profiles.json` today, so this matters only
/// to `profile list --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum Lenient<T> {
    Known(T),
    Unrecognized(serde_json::Value),
}

impl<T> From<T> for Lenient<T> {
    fn from(v: T) -> Self {
        Lenient::Known(v)
    }
}

impl<T> Lenient<T> {
    /// The known value, or the raw one as a compact string for a message.
    pub fn known(&self) -> Result<&T, String> {
        match self {
            Lenient::Known(v) => Ok(v),
            Lenient::Unrecognized(raw) => Err(raw.to_string()),
        }
    }
}

/// How a profile model's endpoint was written. Runtime-only: set by the
/// deserializer and the registry loader, never serialized itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EndpointSource {
    /// An `endpoints` entry itself, or an inline object on a mission step's
    /// `config.endpoint`. Never a profile model's own endpoint.
    #[default]
    Inline,
    /// `"endpoint": "<id>"`, matched to the `endpoints` map's definition,
    /// whose fields this value now carries.
    Named(String),
    /// `"endpoint": "<id>"` that no `endpoints` entry defines (or a registry
    /// that was never passed through the loader's materialization). Carries
    /// no fields; every consumer refuses it loudly rather than guessing.
    Unresolved(String),
}

/// An endpoint a model is served from. Absent on a [`crate::ProfileModel`] ⇒
/// the managed LM Studio default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ModelEndpoint {
    /// Base URL of an UNMANAGED OpenAI-compatible server, up to (not
    /// including) `/chat/completions`, e.g. `https://api.openai.com/v1`.
    /// A managed endpoint has none: its address is `lmstudio_url`. An
    /// endpoint with a `url` is one darkmux only sends requests to; one with
    /// neither `url` nor `managed` is refused (there is no implicit kind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// API-version query parameter (Azure OpenAI requires one, e.g.
    /// `"2025-01-01-preview"`). Unmanaged endpoints only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    /// Where the credential lives (a Keychain item name or an env-var name,
    /// never the secret). Absent ⇒ no auth header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<EndpointAuth>,
    /// Reasoning effort requested (`"low"`/`"medium"`/`"high"`, sent verbatim
    /// as `reasoning_effort` in the `chat-completions` dialect). Absent ⇒ the
    /// parameter is omitted. Reasoning tokens bill inside
    /// `max_completion_tokens`, so setting this also raises the hosted
    /// single-shot cap default (4096 → 16384); an explicit cap still wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// What darkmux manages here: `"lmstudio"`, `"tensorfold"` or `"flint"`, or absent for none (see
    /// [`EndpointKind`]). An endpoint declares `managed` or a `url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed: Option<Lenient<ManagedBackend>>,
    /// The request shape, when it differs from the kind's default
    /// ([`EndpointKind::default_dialect`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<Lenient<Dialect>>,
    /// Usage limits and the budget policy (see [`UsageLimits`] for which
    /// are enforced).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Lenient<UsageLimits>>,
    /// (#3397) Which machine serves this endpoint (see [`Hardware`]): for a
    /// `url` endpoint whose host the built-in provider registry does not
    /// list. A lab run snapshots it when it starts. Read leniently: an
    /// unknown value is kept and refused by name at preflight (contract 9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<Lenient<Hardware>>,
    /// (#3833) What the endpoint does with a trailing assistant message, when
    /// it differs from the kind's default
    /// ([`EndpointKind::default_assistant_prefill`]). Read leniently: an
    /// unknown value is kept and refused by name at use (contract 9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_prefill: Option<Lenient<AssistantPrefill>>,
    /// (#3448, #3453) The loopback port darkmux serves a Tensorfold or Flint endpoint on.
    /// Required there and refused on every other endpoint: an LM Studio
    /// endpoint's address is `lmstudio_url`, an unmanaged one's its `url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// How this value was written. Runtime-only.
    #[serde(skip)]
    pub source: EndpointSource,
    /// Forward-compat overflow.
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// Why an endpoint cannot be used as written. Its `Display` is the whole
/// operator-facing message, fix included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointError(pub String);

impl std::fmt::Display for EndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EndpointError {}

impl ModelEndpoint {
    /// The managed LM Studio endpoint a model with no `endpoint` runs on.
    pub fn managed_lmstudio() -> Self {
        ModelEndpoint { managed: Some(ManagedBackend::Lmstudio.into()), ..Default::default() }
    }

    /// A reference to `endpoints.<id>` that has not been matched to a
    /// definition yet (what `"endpoint": "<id>"` deserializes to).
    pub fn reference(id: impl Into<String>) -> Self {
        ModelEndpoint { source: EndpointSource::Unresolved(id.into()), ..Default::default() }
    }

    /// The `endpoints` id this value names, when it was written by id.
    pub fn named_id(&self) -> Option<&str> {
        match &self.source {
            EndpointSource::Named(id) | EndpointSource::Unresolved(id) => Some(id),
            EndpointSource::Inline => None,
        }
    }

    /// (#3035) The key this endpoint's calls claim a seat under, wherever a seat is
    /// counted (the scheduler's batches, a fleet receiver's seat book): its
    /// `endpoints` id, else (an inline endpoint, which has none) its URL, else a
    /// placeholder. The one derivation; no consumer spells its own.
    pub fn seat_key(&self) -> String {
        self.named_id()
            .map(str::to_string)
            .or_else(|| self.url.clone())
            .unwrap_or_else(|| "(unnamed endpoint)".to_string())
    }

    /// THE classification: what darkmux does at this endpoint. An unresolved
    /// reference is an error, never a guess (a dangling id treated as the
    /// managed default would send the request to LM Studio unannounced).
    pub fn kind(&self) -> Result<EndpointKind, EndpointError> {
        if let EndpointSource::Unresolved(id) = &self.source {
            return Err(EndpointError(format!(
                "darkmux: endpoint `{id}` is named by id but the profile registry's `endpoints` map \
                 does not define it, or its entry failed to parse and was quarantined. Add or fix \
                 `\"endpoints\": {{ \"{id}\": {{ ... }} }}` in profiles.json (or fix the id); \
                 `darkmux doctor` names which. (#2902)"
            )));
        }
        let kind = match (&self.managed, &self.url) {
            (Some(Lenient::Known(backend)), _) => EndpointKind::Managed(*backend),
            (Some(Lenient::Unrecognized(raw)), _) => {
                return Err(EndpointError(format!(
                    "darkmux: endpoint `managed` is {raw}, which this darkmux does not know (it knows \
                     {}, or no `managed` for an endpoint darkmux only sends requests to). \
                     A newer darkmux may have written it; `darkmux doctor` names the entry. (#2902)",
                    quoted_tokens::<ManagedBackend>()
                )))
            }
            (None, None) => {
                return Err(EndpointError(
                    "darkmux: an endpoint declares what darkmux does at it: `\"managed\": \"lmstudio\"` for a \
                     server darkmux loads models into, or a `url` for one it only sends requests to. \
                     This one declares neither (5.0 has no implicit kind). (#2902)"
                        .to_string(),
                ))
            }
            (None, Some(_)) => EndpointKind::Unmanaged,
        };
        self.port_applies(kind)?;
        // (#2902 review M3, C5) A managed endpoint's address is the backend's
        // own (`lmstudio_url`, or a Tensorfold endpoint's `port`) and its
        // request shape is the backend's. Declaring either otherwise is
        // refused here, at use, rather than silently sent elsewhere. Only an
        // EXPLICIT `managed` refuses a `url`/`api_version` (without one, a
        // `url` means unmanaged).
        if let EndpointKind::Managed(backend) = kind {
            self.managed_fields_apply(backend)?;
        }
        Ok(kind)
    }

    /// (#2902 review M3, C5) The fields a managed endpoint may not declare:
    /// a `url` or `api_version` of its own (only with an EXPLICIT `managed`)
    /// and a dialect other than its backend's.
    fn managed_fields_apply(&self, backend: ManagedBackend) -> Result<(), EndpointError> {
        let explicit = self.managed.is_some();
        if explicit && self.url.is_some() {
            let moved = match backend {
                ManagedBackend::Lmstudio => " (and set `darkmux config set lmstudio_url <url>` if the server moved)",
                ManagedBackend::Tensorfold | ManagedBackend::Flint => {
                    " (its address is `http://127.0.0.1:<port>/v1`, set by `port`)"
                }
            };
            return Err(EndpointError(format!(
                "darkmux: a managed endpoint has no `url` of its own; {}. Drop `url`{moved}, \
                 or drop `managed` if darkmux should only send requests to {}. (#2902)",
                backend.address_rule(),
                self.url.as_deref().unwrap_or_default()
            )));
        }
        if explicit && self.api_version.is_some() {
            return Err(EndpointError(
                "darkmux: `api_version` belongs to an unmanaged endpoint's URL; a managed \
                 endpoint never sends it. Drop `api_version`, or drop `managed`. (#2902)"
                    .to_string(),
            ));
        }
        self.managed_dialect_applies(backend)
    }

    /// A managed endpoint speaks its backend's dialect; a declared other one
    /// would not be honored.
    fn managed_dialect_applies(&self, backend: ManagedBackend) -> Result<(), EndpointError> {
        let speaks = EndpointKind::Managed(backend).default_dialect();
        match &self.dialect {
            None => {}
            Some(Lenient::Known(d)) if *d == speaks => {}
            Some(d) => {
                let named = match d {
                    Lenient::Known(k) => format!("\"{}\"", k.as_str()),
                    Lenient::Unrecognized(raw) => raw.to_string(),
                };
                return Err(EndpointError(format!(
                    "darkmux: a managed ({}) endpoint speaks \"{}\"; its declared \
                     `dialect` {named} would not be honored. Drop `dialect`. (#2902)",
                    backend.display(),
                    speaks.as_str()
                )));
            }
        }
        Ok(())
    }

    /// (#3448, #3453) `port` is the address of an endpoint darkmux starts a
    /// server on (Tensorfold, Flint) and nothing else's: required there,
    /// refused elsewhere rather than silently ignored.
    fn port_applies(&self, kind: EndpointKind) -> Result<(), EndpointError> {
        let refuse = |why: String| Err(EndpointError(format!("darkmux: {why}. (#3448)")));
        let backend = match kind {
            EndpointKind::Managed(b) => Some(b),
            EndpointKind::Unmanaged => None,
        };
        match (backend.filter(|b| b.starts_servers()), self.port) {
            (Some(b), None) => refuse(format!(
                "a `{}` endpoint declares the `port` darkmux serves it on, e.g. `\"port\": 8091`",
                crate::config_enum::ConfigEnum::token(b)
            )),
            (Some(b), Some(0)) => refuse(format!(
                "`port` is 0; a `{}` endpoint needs a port from 1 to 65535",
                crate::config_enum::ConfigEnum::token(b)
            )),
            (Some(_), Some(_)) | (None, None) => Ok(()),
            (None, Some(_)) if kind.is_managed() => refuse(
                "`port` is for a `tensorfold` or `flint` endpoint; an LM Studio endpoint's address is the machine's \
                 `lmstudio_url`. Drop `port` (and set `darkmux config set lmstudio_url <url>` if LM Studio moved)"
                    .to_string(),
            ),
            (None, Some(_)) => refuse(
                "`port` is for a `tensorfold` or `flint` endpoint; an endpoint darkmux only sends requests to is \
                 addressed by its `url`, port included. Drop `port`"
                    .to_string(),
            ),
        }
    }

    /// The request shape: declared, else `messages` for an Anthropic host
    /// (#3173), else the kind's default.
    pub fn resolved_dialect(&self) -> Result<Dialect, EndpointError> {
        let kind = self.kind()?;
        match &self.dialect {
            None if self.speaks_messages_by_host() => Ok(Dialect::Messages),
            None => Ok(kind.default_dialect()),
            Some(Lenient::Known(d)) => Ok(*d),
            Some(Lenient::Unrecognized(raw)) => Err(EndpointError(format!(
                "darkmux: endpoint `dialect` is {raw}, which this darkmux does not know (it knows \
                 {}). (#2902)",
                quoted_tokens::<Dialect>()
            ))),
        }
    }

    /// (#3833) What the endpoint does with a trailing assistant message:
    /// declared, else the kind's default. A declaration on a `messages`
    /// endpoint is refused: that dialect never sends a trailing assistant
    /// message (Claude refuses one), so it carries a cut-off turn forward
    /// itself and the key would do nothing.
    pub fn resolved_assistant_prefill(&self) -> Result<AssistantPrefill, EndpointError> {
        let kind = self.kind()?;
        let declared = match &self.assistant_prefill {
            None => return Ok(kind.default_assistant_prefill()),
            Some(Lenient::Known(p)) => *p,
            Some(Lenient::Unrecognized(raw)) => {
                return Err(EndpointError(format!(
                    "darkmux: endpoint `assistant_prefill` is {raw}, which this darkmux does not know (it knows \
                     {}). (#3833)",
                    quoted_tokens::<AssistantPrefill>()
                )))
            }
        };
        if self.resolved_dialect()? == Dialect::Messages {
            return Err(EndpointError(
                "darkmux: `assistant_prefill` does nothing on a `messages` endpoint: that dialect never sends a \
                 trailing assistant message and carries a cut-off turn forward itself. Drop `assistant_prefill`. \
                 (#3833)"
                    .to_string(),
            ));
        }
        Ok(declared)
    }

    /// (#3833, contract 9) The first per-endpoint enum this endpoint
    /// declares with a value this darkmux does not know, among those read
    /// only where they are used (`hardware`, `assistant_prefill`), as
    /// `(key, why)`. A registry entry's are refused at preflight by
    /// `config_enum::bad_endpoint_*`; this is the same rule for an endpoint
    /// written inline, where no registry pass sees it (a mission step's
    /// `config.endpoint`).
    pub fn unregistered_declaration(&self) -> Option<(&'static str, String)> {
        fn unknown<T: crate::config_enum::ConfigEnum>(v: &Option<Lenient<T>>) -> Option<String> {
            let Some(Lenient::Unrecognized(raw)) = v else { return None };
            let raw = raw.as_str().map(str::to_string).unwrap_or_else(|| raw.to_string());
            Some(format!("is `{raw}`, which this darkmux does not know (it knows {})", quoted_tokens::<T>()))
        }
        unknown(&self.hardware)
            .map(|why| ("hardware", why))
            .or_else(|| unknown(&self.assistant_prefill).map(|why| ("assistant_prefill", why)))
    }

    /// (#3173) An unmanaged endpoint that declares no dialect, on a host
    /// whose provider defaults one (Anthropic's: the OpenAI-compatible layer
    /// there neither caches nor reports caching, so every agent-loop turn
    /// would pay full input price for the whole conversation again), speaks
    /// that provider's dialect. The host is matched through the one
    /// registry ([`crate::provider`]), never as a prefix. A declared dialect
    /// wins.
    fn speaks_messages_by_host(&self) -> bool {
        self.dialect.is_none() && self.provider().is_some_and(|p| p.default_dialect == Some(Dialect::Messages))
    }

    /// (#3397) The provider the built-in registry lists for this unmanaged
    /// endpoint's host, however the URL spells it (any case, an explicit
    /// port, a trailing dot); `None` for an unlisted host or a managed
    /// endpoint.
    pub fn provider(&self) -> Option<&'static crate::provider::Provider> {
        match self.kind() {
            Ok(EndpointKind::Unmanaged) => self.url.as_deref().and_then(|u| readable_host(u).ok()),
            _ => None,
        }
        .and_then(|h| crate::provider::provider_of_host(&h))
    }

    /// (#3399 review) Why darkmux cannot read this unmanaged endpoint's host
    /// unambiguously ([`readable_host`]); `None` when it can, and for a
    /// managed or unusable endpoint. Every dispatching preflight refuses an
    /// endpoint with one (`config_enum::invalid_endpoint_hosts`).
    pub fn host_problem(&self) -> Option<String> {
        match self.kind() {
            Ok(EndpointKind::Unmanaged) => readable_host(self.url.as_deref().unwrap_or_default()).err(),
            _ => None,
        }
    }

    /// (#3397) How darkmux knows which machine serves this endpoint.
    pub fn hardware_basis(&self) -> HardwareBasis {
        match self.kind() {
            Err(_) => HardwareBasis::Unusable,
            Ok(EndpointKind::Managed(_)) => HardwareBasis::Managed,
            Ok(EndpointKind::Unmanaged) if self.host_problem().is_some() => HardwareBasis::UnreadableHost,
            Ok(EndpointKind::Unmanaged) => match (self.provider(), &self.hardware) {
                (Some(p), _) => HardwareBasis::Provider(p),
                (None, Some(Lenient::Known(h))) => HardwareBasis::Declared(*h),
                (None, _) => HardwareBasis::Undeclared,
            },
        }
    }

    /// THE chat-completions URL builder. Managed: the configured LM Studio
    /// URL normalized to its `/v1` root (`config_access::lmstudio_url`).
    /// Unmanaged: `{url}/chat/completions`, plus `?api-version=` when set;
    /// `{url}/messages` in the `messages` dialect (#3162).
    pub fn chat_url(&self) -> Result<String, EndpointError> {
        match self.kind()? {
            EndpointKind::Managed(ManagedBackend::Lmstudio) => {
                Ok(lmstudio_chat_url(&crate::config_access::lmstudio_url()))
            }
            // `kind()` is Tensorfold or Flint only with a nonzero `port`.
            // Loopback by construction: darkmux starts the server bound
            // there (#3448, #3453).
            EndpointKind::Managed(ManagedBackend::Tensorfold | ManagedBackend::Flint) => {
                Ok(lmstudio_chat_url(&format!("http://127.0.0.1:{}", self.port.unwrap_or_default())))
            }
            EndpointKind::Unmanaged => {
                // `kind()` is Unmanaged only when a url is set.
                let base = self.url.as_deref().unwrap_or_default().trim_end_matches('/');
                if self.resolved_dialect()? == Dialect::Messages {
                    return Ok(format!("{base}/messages"));
                }
                Ok(match self.api_version.as_deref() {
                    Some(v) => format!("{base}/chat/completions?api-version={v}"),
                    None => format!("{base}/chat/completions"),
                })
            }
        }
    }

    /// The limits line for doctor: the summary, `(unreadable)` when the
    /// value did not parse, empty when none are set.
    pub fn limits_summary(&self) -> String {
        match &self.limits {
            None => String::new(),
            Some(Lenient::Known(l)) => l.summary(),
            Some(Lenient::Unrecognized(_)) => "(unreadable)".to_string(),
        }
    }

    /// (#2902 step 5) The endpoint's readable limits, `None` when absent or
    /// unreadable (an unreadable `limits` is `validate`'s finding).
    pub fn known_limits(&self) -> Option<&UsageLimits> {
        self.limits.as_ref().and_then(|l| l.known().ok())
    }

    /// The host (authority, userinfo stripped) of an unmanaged endpoint's
    /// URL, for labels and debug lines. `None` for a managed endpoint. Never
    /// the path (an Azure deployment URL embeds the deployment name) and
    /// never credentials (a `https://tok@proxy/v1` URL keeps its token out).
    pub fn host(&self) -> Option<String> {
        match self.kind() {
            Ok(EndpointKind::Unmanaged) => self.url.as_deref().and_then(url_host),
            _ => None,
        }
    }

    /// A declared field the resolved dialect never sends is refused beside it
    /// rather than silently dropped: `reasoning_effort` in a declared
    /// `chat-completions-max-tokens` or `messages`, `api_version` in
    /// `messages` (#3162).
    fn fields_the_dialect_sends(&self, dialect: Dialect) -> Result<(), String> {
        let effort_unsent = matches!(dialect, Dialect::ChatCompletionsMaxTokens | Dialect::Messages);
        // (#3173) An inferred `messages` has no declared dialect to drop: the
        // remedy names where it came from and how to keep the old shape.
        let remedy = if self.speaks_messages_by_host() {
            let host = self.host().unwrap_or_default();
            let host = crate::panel_audience::host_of(&host).trim_end_matches('.').to_ascii_lowercase();
            format!(
                "the endpoint declares no dialect, so on {host} it speaks `messages` (the only \
                 way its prompt caching applies); drop the field, or declare \"dialect\": \"chat-completions\" \
                 to keep the uncached OpenAI-compatible layer"
            )
        } else {
            "drop one of the two".to_string()
        };
        if self.reasoning_effort.is_some() && (self.dialect.is_some() || self.speaks_messages_by_host()) && effort_unsent {
            return Err(format!("`reasoning_effort` is never sent in the `{}` dialect; {remedy}", dialect.as_str()));
        }
        if dialect == Dialect::Messages && self.api_version.is_some() {
            return Err(format!("`api_version` is never sent in the `messages` dialect; {remedy}"));
        }
        Ok(())
    }

    /// Coherence of the endpoint AS WRITTEN (no I/O; the credential's
    /// presence is `darkmux doctor`'s live check). Returns the reason.
    pub fn validate(&self) -> Result<(), String> {
        let kind = self.kind().map_err(|e| e.0)?;
        let dialect = self.resolved_dialect().map_err(|e| e.0)?;
        if let Some(u) = &self.url {
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                return Err(format!("endpoint.url must start with http:// or https:// (got {u:?})"));
            }
        }
        if self.api_version.is_some() && kind.is_managed() {
            return Err("`api_version` applies to an unmanaged endpoint's URL; a managed endpoint never sends it".to_string());
        }
        self.fields_the_dialect_sends(dialect)?;
        if let Some(auth) = &self.auth {
            // (#1312) A credential SOURCE must be declared: the Keychain item
            // (`keychain`) or the env-var name (`key_env`). One is enough.
            if auth.auth_type.is_some()
                && auth.keychain.as_deref().unwrap_or("").is_empty()
                && auth.key_env.as_deref().unwrap_or("").is_empty()
            {
                return Err("endpoint.auth.type is set but no credential source is declared: set \
                     endpoint.auth.keychain (a macOS Keychain item name) or endpoint.auth.key_env \
                     (the NAME of an env var holding the key)"
                    .to_string());
            }
        }
        self.declarations_apply()
    }

    /// The endpoint's own declarations as written: `assistant_prefill`
    /// (#3833), `hardware` (#3397) and `limits`.
    fn declarations_apply(&self) -> Result<(), String> {
        self.resolved_assistant_prefill().map_err(|e| e.0)?;
        self.hardware_applies()?;
        self.validate_limits()
    }

    /// (#3397) `hardware` is declared only where darkmux cannot tell on its
    /// own: a managed endpoint is always the submitting machine, and a host
    /// the provider registry lists is always `unknown`.
    fn hardware_applies(&self) -> Result<(), String> {
        self.misplaced_hardware().map_or(Ok(()), Err)
    }

    /// (#3397) Why this endpoint's `hardware` is not the operator's to set,
    /// when it is not: a managed endpoint is always the submitting machine,
    /// and a host the provider registry lists is always `unknown`. Every
    /// dispatching preflight refuses it (`config_enum::misplaced_endpoint_hardware`).
    pub fn misplaced_hardware(&self) -> Option<String> {
        self.hardware.as_ref()?;
        self.hardware_misplaced_on(self.hardware_basis())
    }

    fn hardware_misplaced_on(&self, basis: HardwareBasis) -> Option<String> {
        match basis {
            HardwareBasis::Managed => Some("`hardware` is for an endpoint darkmux only sends requests to: a managed \
                 endpoint is always the submitting machine. Remove it"
                .to_string()),
            HardwareBasis::Provider(p) => Some(format!(
                "`hardware` is not yours to set on {}'s host: darkmux's provider registry lists it, so its \
                 hardware is always `unknown`. Remove it",
                p.name
            )),
            _ => None,
        }
    }

    /// THE rule (#3035) that `limits.concurrent_calls` is for an endpoint
    /// darkmux does not manage: `Err` with the operator's message when a
    /// managed endpoint declares it. Preflight, doctor and the runtime gate
    /// all ask here.
    pub fn concurrent_calls_allowed(&self) -> Result<(), String> {
        let declared = self.known_limits().is_some_and(|l| l.concurrent_calls.is_some());
        if declared && self.kind().is_ok_and(EndpointKind::is_managed) {
            return Err(CONCURRENT_CALLS_ON_MANAGED.to_string());
        }
        Ok(())
    }

    /// The endpoint's `limits` as written: readable, every shape rule, and no
    /// `concurrent_calls` on a managed endpoint (#3035).
    fn validate_limits(&self) -> Result<(), String> {
        match &self.limits {
            None => Ok(()),
            Some(Lenient::Known(limits)) => {
                limits.validate()?;
                self.concurrent_calls_allowed()
            }
            Some(Lenient::Unrecognized(raw)) => Err(format!(
                "`limits` could not be read ({raw}): expect `tokens_per_dispatch` and \
                 `concurrent_calls` as numbers and a `window` object"
            )),
        }
    }
}

/// The `/v1` root of an LM Studio base URL: a trailing `/` and a trailing
/// `/v1` are both tolerated, so `http://h:1234`, `http://h:1234/` and
/// `http://h:1234/v1` all yield `http://h:1234/v1`.
pub fn lmstudio_v1_base(base: &str) -> String {
    let base = base.trim_end_matches('/').trim_end_matches("/v1");
    format!("{base}/v1")
}

/// The chat-completions URL of an LM Studio server at `base` (any spelling
/// [`lmstudio_v1_base`] accepts). The managed arm of
/// [`ModelEndpoint::chat_url`], exposed for the callers that are handed an
/// explicit base (the mock-model harness).
pub fn lmstudio_chat_url(base: &str) -> String {
    format!("{}/chat/completions", lmstudio_v1_base(base))
}

/// The port `url` is dialed on: the one it names, else its scheme's.
pub fn url_port(url: &str) -> Option<u16> {
    let (scheme, _) = url.split_once("://")?;
    // A host `url_host` accepts closes any `[` it opens.
    let hostport = url_host(url)?;
    let after_host = match hostport.strip_prefix('[') {
        Some(v6) => v6.split_once(']').map_or("", |(_, tail)| tail),
        None => hostport.find(':').map_or("", |i| &hostport[i..]),
    };
    match after_host.strip_prefix(':').filter(|p| !p.is_empty()) {
        Some(port) => port.parse().ok(),
        None => scheme_port(scheme),
    }
}

/// The port a URL scheme dials when the URL names none.
fn scheme_port(scheme: &str) -> Option<u16> {
    match scheme.to_ascii_lowercase().as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// The authority of `url` with any userinfo stripped: `https://tok@h:1/p`
/// → `h:1`. `None` when `url` has no `scheme://`.
pub fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    // (#3079) The transport ends the authority at the first `/`, `?` or `#`;
    // userinfo is then everything before the authority's last `@`. Malformed
    // userinfo (a delimiter inside it) leaves a non-host remainder: `None`.
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    is_hostport(hostport).then(|| hostport.to_string())
}

/// (#3399 review) IDNA's full stops, which a WHATWG URL parser (the one
/// behind `ureq` and Node's `URL`) maps to `.`.
const IDN_FULL_STOPS: [char; 3] = ['\u{3002}', '\u{FF0E}', '\u{FF61}'];

/// (#3399 review) The host (and port) of an unmanaged endpoint's `url` as
/// every client would read it, or why darkmux cannot read it unambiguously.
/// Two spellings are normalized the way a WHATWG parser does: IDNA's full
/// stops become `.`, and an empty port (`host:`) is the scheme's default.
/// Anything a client might read differently from darkmux fails closed
/// (#3079, the same rule as [`url_names_this_machine`]): a backslash (WHATWG
/// reads it as `/`, curl does not), whitespace or a control character, a
/// percent-encoded host, any other non-ASCII host, or an authority that is
/// not a host and an optional numeric port. Userinfo is dropped and never
/// named in the reason.
pub fn readable_host(url: &str) -> Result<String, String> {
    if let Some(c) = url.chars().find(|c| *c == '\\' || c.is_whitespace() || c.is_control()) {
        let what = if c == '\\' { "a backslash".to_string() } else { format!("the character U+{:04X}", c as u32) };
        return Err(format!("its URL has {what} in it, which clients read differently"));
    }
    let Some((_, rest)) = url.split_once("://") else {
        return Err("its URL has no `scheme://`".to_string());
    };
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let hostport: String = authority.rsplit_once('@').map_or(authority, |(_, h)| h).chars()
        .map(|c| if IDN_FULL_STOPS.contains(&c) { '.' } else { c })
        .collect();
    if hostport.contains('%') {
        return Err("its host is percent-encoded, which clients decode differently".to_string());
    }
    if let Some(c) = hostport.chars().find(|c| !c.is_ascii()) {
        return Err(format!("its host has the non-ASCII character U+{:04X}, which an IDN-aware client reads differently", c as u32));
    }
    let hostport = hostport.strip_suffix(':').unwrap_or(hostport.as_str());
    if is_hostport(hostport) {
        Ok(hostport.to_string())
    } else {
        Err(format!("its host `{hostport}` is not a host name or address with an optional numeric port"))
    }
}

/// Whether `host` (no port; an IPv6 literal in brackets) names this machine:
/// `localhost` (any case), all of `127.0.0.0/8`, the unspecified `0.0.0.0`
/// and `[::]`, and IPv6 loopback in any spelling.
pub fn host_means_this_machine(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return v6.parse::<std::net::Ipv6Addr>().is_ok_and(|a| a.is_loopback() || a.is_unspecified());
    }
    host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_loopback() || a.is_unspecified())
}

/// (#316) Whether a request to `url` is answered on this machine, judged by
/// the host the transport actually dials ([`url_host`], #3079: the authority
/// ends at the first `/`, `?` or `#`). A URL whose host cannot be read is not.
/// Neither is one any client might read differently: a backslash (a WHATWG
/// parser, the runtime's `url` crate, reads it as `/`; curl does not), or any
/// character that is not printable ASCII. Fails closed.
pub fn url_names_this_machine(url: &str) -> bool {
    if url.chars().any(|c| c == '\\' || !c.is_ascii_graphic()) {
        return false;
    }
    let Some(hostport) = url_host(url) else { return false };
    let host = if hostport.starts_with('[') {
        hostport.split_inclusive(']').next().unwrap_or(&hostport)
    } else {
        hostport.rsplit_once(':').map_or(hostport.as_str(), |(h, _)| h)
    };
    host_means_this_machine(host)
}

/// (#316, operator decision 2026-10-17) THE data-boundary predicate: whether
/// a brain of `kind` at `endpoint` sends the conversation off this machine.
/// A managed model (LM Studio here) stays; so does an unmanaged endpoint
/// that is this machine's `default_engine` and is reached on loopback, "local
/// like LM Studio". Any other unmanaged endpoint leaves, including the
/// default engine on another host, and so does an unmanaged brain with no
/// endpoint to read (fails closed).
pub fn brain_leaves_this_machine(kind: EndpointKind, endpoint: Option<&ModelEndpoint>, default_engine: &str) -> bool {
    match kind {
        EndpointKind::Managed(_) => false,
        EndpointKind::Unmanaged => {
            let Some(ep) = endpoint else { return true };
            let is_default = ep.named_id().is_some_and(|id| id == default_engine.trim());
            let on_loopback = ep.url.as_deref().is_some_and(url_names_this_machine);
            !(is_default && on_loopback)
        }
    }
}

/// A valid host (a bracketed IPv6 literal, or `[A-Za-z0-9._-]+`) plus an
/// optional numeric port.
fn is_hostport(s: &str) -> bool {
    let (host_ok, port) = if let Some(v6) = s.strip_prefix('[') {
        let Some((inner, tail)) = v6.split_once(']') else { return false };
        let port = if tail.is_empty() { None } else { Some(tail.strip_prefix(':')) };
        (inner.contains(':') && inner.chars().all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.')), port)
    } else {
        let (host, port) = s.rsplit_once(':').map_or((s, None), |(h, p)| (h, Some(Some(p))));
        (!host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')), port)
    };
    host_ok && port.is_none_or(|p| p.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
}

/// (#3035) Why `limits.concurrent_calls` is refused on a managed endpoint.
const CONCURRENT_CALLS_ON_MANAGED: &str = "`limits.concurrent_calls` is for an endpoint darkmux does not \
     manage: on a managed endpoint darkmux's scheduler owns parallelism (residency and the backend's parallel \
     slots), so it is not yours to set. Remove it; the spend limits (`tokens_per_dispatch`, `window`, `policy`, \
     `warn_at`) do apply here";

/// Auth for an endpoint. The secret is **never** stored here — only where it
/// lives: a macOS Keychain item *name* and/or an environment variable's
/// *name*. The machine holding the item is the endpoint's keymaster.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EndpointAuth {
    /// Header mechanics: `api-key` or `bearer`. Absent ⇒ no auth header.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<EndpointAuthType>,
    /// macOS Keychain item name holding the secret. Read at runtime; never
    /// logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain: Option<String>,
    /// (#1312) NAME of an environment variable holding the key. When set AND
    /// present in the environment it is used verbatim and the Keychain is
    /// never read (the headless-runner escape hatch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// Forward-compat overflow.
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// The header mechanics for an endpoint's auth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EndpointAuthType {
    /// `api-key: <secret>`.
    ApiKey,
    /// `Authorization: Bearer <secret>`.
    Bearer,
}

impl EndpointAuthType {
    /// The header name this mechanic sends.
    pub fn header_name(self) -> &'static str {
        match self {
            EndpointAuthType::ApiKey => "api-key",
            EndpointAuthType::Bearer => "Authorization",
        }
    }
}

/// Where an endpoint's credential comes from, in THE precedence order (the
/// one place it is written): a declared env var that is present > the
/// declared Keychain item. Names only; the value is read by the caller that
/// sends the request, never here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource<'a> {
    /// No auth header is sent (no `auth`, or no `auth.type`).
    NoHeader,
    /// The declared env var, present and non-empty in this environment.
    Env(&'a str),
    /// The declared Keychain item.
    Keychain(&'a str),
    /// A header is required but nothing resolves: `key_env` (if declared)
    /// is not set here, and no Keychain item is declared.
    Missing { key_env: Option<&'a str> },
}

impl EndpointAuth {
    /// THE credential-source precedence (see [`CredentialSource`]). Reads the
    /// environment for the declared variable's PRESENCE only.
    pub fn credential_source(&self) -> CredentialSource<'_> {
        if self.auth_type.is_none() {
            return CredentialSource::NoHeader;
        }
        let key_env = self.key_env.as_deref().filter(|v| !v.is_empty());
        if let Some(var) = key_env {
            if std::env::var(var).is_ok_and(|v| !v.is_empty()) {
                return CredentialSource::Env(var);
            }
        }
        match self.keychain.as_deref().filter(|k| !k.is_empty()) {
            Some(item) => CredentialSource::Keychain(item),
            None => CredentialSource::Missing { key_env },
        }
    }
}

/// The schema of `ProfileModel.endpoint` (read through [`endpoint_field`]): an
/// id naming an `endpoints` entry. Used only as `#[schemars(with)]`.
pub struct EndpointFieldSchema;

impl schemars::JsonSchema for EndpointFieldSchema {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "EndpointField".into()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let _ = generator;
        schemars::json_schema!({"type": "string"})
    }
}

/// `serde(with)` for `ProfileModel.endpoint`: a string names an `endpoints`
/// entry by id, and nothing else reads (an inline object is refused, naming
/// the rewrite). A named endpoint serializes back as its id (a quarantined
/// `endpoints` entry is not in the loaded registry at all, like a
/// quarantined profile).
pub(crate) mod endpoint_field {
    use super::*;

    pub fn serialize<S: Serializer>(v: &Option<ModelEndpoint>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            None => s.serialize_none(),
            Some(ep) => match ep.named_id() {
                Some(id) => s.serialize_some(id),
                // Only an in-memory value built without an id has none; a
                // loaded registry's model endpoint always names one.
                None => s.serialize_some(ep),
            },
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ModelEndpoint>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<ModelEndpoint>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "an endpoint id: a string naming an `endpoints` entry (an inline endpoint object was \
                     removed in 5.0: declare it once under `endpoints` and name it by id)",
                )
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(V)
            }
            fn visit_str<E: de::Error>(self, id: &str) -> Result<Self::Value, E> {
                Ok(Some(ModelEndpoint::reference(id)))
            }
        }
        d.deserialize_option(V)
    }
}

#[cfg(test)]
mod tests {

    /// (#2947) `serde`'s spelling of each endpoint enum value and its
    /// `ConfigEnum` token are the same string, for every variant, so the
    /// help/doctor value list is exactly what the deserializer accepts.
    #[test]
    fn serde_spelling_matches_the_config_enum_token() {
        use crate::config_enum::ConfigEnum;
        fn check<T: ConfigEnum + serde::Serialize + serde::de::DeserializeOwned>() {
            for t in T::TOKENS {
                let v = T::from_token(t).unwrap();
                assert_eq!(serde_json::to_value(v).unwrap(), serde_json::json!(t));
                assert_eq!(serde_json::from_value::<T>(serde_json::json!(t)).unwrap(), v);
            }
        }
        check::<ManagedBackend>();
        check::<Dialect>();
        check::<Hardware>();
        check::<AssistantPrefill>();
    }

    use super::*;
    use crate::ProfileModel;

    /// (#3035) One width rule: absent is one at a time, `0` is unbounded.
    #[test]
    fn concurrent_width_is_one_unless_declared_and_zero_is_unbounded() {
        assert_eq!(concurrent_width(None), 1);
        assert_eq!(concurrent_width(Some(3)), 3);
        assert_eq!(concurrent_width(Some(0)), usize::MAX);
    }

    /// (#3035) One key rule: the id, else the URL, else a placeholder.
    #[test]
    fn seat_key_is_the_id_else_the_url() {
        assert_eq!(ModelEndpoint::reference("azure").seat_key(), "azure");
        let inline = ModelEndpoint { url: Some("https://x.test/v1".into()), ..Default::default() };
        assert_eq!(inline.seat_key(), "https://x.test/v1");
        assert_eq!(ModelEndpoint::default().seat_key(), "(unnamed endpoint)");
    }

    fn pm(json: &str) -> ProfileModel {
        serde_json::from_str(json).unwrap()
    }

    /// What darkmux does at an endpoint is declared, never inferred: `managed`
    /// or a `url`. A model with no endpoint is the managed default; an
    /// endpoint declaring neither is refused.
    #[test]
    fn kind_is_declared_and_never_implied() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[
                    {"id":"absent","n_ctx":1},
                    {"id":"hosted","endpoint":"hosted"},
                    {"id":"lms","n_ctx":1,"endpoint":"lms"},
                    {"id":"bare","n_ctx":1,"endpoint":"bare"}]}},
                "endpoints":{"hosted":{"url":"http://localhost:1234/v1"},
                             "lms":{"managed":"lmstudio"},
                             "bare":{"reasoning_effort":"high"}}}"#,
        );
        let models = &r.profiles["p"].models;
        let managed = EndpointKind::Managed(ManagedBackend::Lmstudio);
        assert_eq!(models[0].endpoint_kind().unwrap(), managed, "no endpoint: the managed default");
        assert_eq!(models[1].endpoint_kind().unwrap(), EndpointKind::Unmanaged, "a url: darkmux only sends");
        assert_eq!(models[2].endpoint_kind().unwrap(), managed);
        assert!(models[2].is_managed() && !models[1].is_managed());
        let err = models[3].endpoint_kind().unwrap_err().to_string();
        assert!(err.contains("neither") && err.contains("managed") && err.contains("url"), "{err}");
        assert!(!models[3].is_managed(), "an endpoint of no declared kind is never loaded on a guess");
    }

    #[test]
    fn an_id_reference_parses_serializes_back_as_the_id_and_is_refused_until_defined() {
        let m = pm(r#"{"id":"gpt-4o","endpoint":"azure-east"}"#);
        let ep = m.endpoint.as_ref().unwrap();
        assert_eq!(ep.source, EndpointSource::Unresolved("azure-east".into()));
        let err = m.endpoint_kind().unwrap_err().to_string();
        assert!(err.contains("azure-east") && err.contains("endpoints"), "names the id and the map: {err}");
        assert!(!m.is_managed(), "an undefined reference is never treated as the managed default");
        let out = serde_json::to_value(&m).unwrap();
        assert_eq!(out["endpoint"], "azure-east");
    }

    /// A profile model's inline endpoint object is refused at parse, naming
    /// the rewrite.
    #[test]
    fn an_inline_object_is_refused_naming_the_rewrite() {
        for object in [r#"{"url":"https://h/v1"}"#, r#"{"url":5}"#, "{}"] {
            let err = serde_json::from_str::<ProfileModel>(&format!(r#"{{"id":"m","endpoint":{object}}}"#))
                .unwrap_err()
                .to_string();
            assert!(err.contains("removed in 5.0") && err.contains("`endpoints`"), "{object}: {err}");
        }
    }

    #[test]
    fn dialect_defaults_by_kind_and_can_be_declared() {
        let managed = ModelEndpoint::managed_lmstudio();
        assert_eq!(managed.resolved_dialect().unwrap(), Dialect::ChatCompletionsMaxTokens);
        let hosted = ModelEndpoint { url: Some("https://h/v1".into()), ..Default::default() };
        assert_eq!(hosted.resolved_dialect().unwrap(), Dialect::ChatCompletions);
        let declared = ModelEndpoint {
            url: Some("https://h/v1".into()),
            dialect: Some(Dialect::ChatCompletionsMaxTokens.into()),
            ..Default::default()
        };
        assert_eq!(declared.resolved_dialect().unwrap(), Dialect::ChatCompletionsMaxTokens);
        assert_eq!(serde_json::to_value(Dialect::ChatCompletionsMaxTokens).unwrap(), "chat-completions-max-tokens");
    }

    #[test]
    #[serial_test::serial] // reads DARKMUX_LMSTUDIO_URL
    fn chat_url_is_built_one_way_per_kind() {
        let prev = std::env::var("DARKMUX_LMSTUDIO_URL").ok();
        unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:4321/v1/") };
        let managed = ModelEndpoint::managed_lmstudio().chat_url().unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
        assert_eq!(managed, "http://127.0.0.1:4321/v1/chat/completions");
        let azure = ModelEndpoint {
            url: Some("https://r.example/openai/deployments/d/".into()),
            api_version: Some("2025-01-01-preview".into()),
            ..Default::default()
        };
        assert_eq!(
            azure.chat_url().unwrap(),
            "https://r.example/openai/deployments/d/chat/completions?api-version=2025-01-01-preview"
        );
        assert!(ModelEndpoint::reference("nope").chat_url().is_err());
    }

    /// (#3173) An `api.anthropic.com` endpoint that declares no dialect is
    /// sent the Messages API, the only way its prompt caching applies. A
    /// declared dialect still wins, and other hosts keep the kind's default.
    #[test]
    fn an_anthropic_endpoint_with_no_dialect_speaks_messages() {
        let ep = |url: &str, dialect: Option<Dialect>| ModelEndpoint { url: Some(url.into()), dialect: dialect.map(Into::into), ..Default::default() };
        let claude = ep("https://api.anthropic.com/v1", None);
        assert_eq!(claude.resolved_dialect().unwrap(), Dialect::Messages);
        assert_eq!(claude.chat_url().unwrap(), "https://api.anthropic.com/v1/messages");
        let declared = ep("https://api.anthropic.com/v1", Some(Dialect::ChatCompletions));
        assert_eq!(declared.resolved_dialect().unwrap(), Dialect::ChatCompletions, "a declared dialect wins");
        let other = ep("https://api.x.ai/v1", None);
        assert_eq!(other.resolved_dialect().unwrap(), Dialect::ChatCompletions);
        for spelling in ["https://api.anthropic.com:443/v1", "https://API.Anthropic.com/v1", "https://api.anthropic.com./v1"] {
            assert_eq!(ep(spelling, None).resolved_dialect().unwrap(), Dialect::Messages, "{spelling}: the same host");
            assert_eq!(ep(spelling, None).provider().map(|p| p.name), Some("Anthropic API"), "{spelling}");
        }
        let lookalike = ep("https://api.anthropic.com.evil.example/v1", None);
        assert_eq!(lookalike.resolved_dialect().unwrap(), Dialect::ChatCompletions, "the host, not a prefix");
        let effort = ModelEndpoint { reasoning_effort: Some("high".into()), ..ep("https://api.anthropic.com/v1", None) };
        let refusal = effort.validate().expect_err("an inferred `messages` refuses a field it never sends, as a declared one does");
        assert!(
            refusal.contains("api.anthropic.com") && refusal.contains(r#""dialect": "chat-completions""#),
            "says the dialect was inferred and how to keep the old one: {refusal}"
        );
    }

    /// (#3162) The `messages` dialect's URL is `{url}/messages`, and the two
    /// fields it never sends are refused beside it rather than dropped.
    #[test]
    fn a_messages_endpoint_posts_to_messages_and_refuses_fields_it_cannot_send() {
        let claude = ModelEndpoint {
            url: Some("https://api.anthropic.com/v1/".into()),
            dialect: Some(Dialect::Messages.into()),
            ..Default::default()
        };
        assert_eq!(claude.chat_url().unwrap(), "https://api.anthropic.com/v1/messages");
        assert_eq!(Dialect::Messages.cap_field(), "max_tokens");
        assert_eq!(serde_json::to_value(Dialect::Messages).unwrap(), "messages");
        assert!(claude.validate().is_ok());
        let effort = ModelEndpoint { reasoning_effort: Some("high".into()), ..claude.clone() };
        assert!(effort.validate().unwrap_err().contains("`messages`"));
        let versioned = ModelEndpoint { api_version: Some("1".into()), ..claude };
        assert!(versioned.validate().unwrap_err().contains("api_version"));
    }

    #[test]
    fn host_is_the_authority_without_userinfo_and_none_when_managed() {
        let ep = ModelEndpoint { url: Some("https://tok@proxy.example:8443/v1/x".into()), ..Default::default() };
        assert_eq!(ep.host().as_deref(), Some("proxy.example:8443"));
        assert_eq!(ModelEndpoint::managed_lmstudio().host(), None);
        assert_eq!(url_host("no-scheme.example/v1"), None);
    }

    /// (#3079) The transport ends the authority at the FIRST `/`, `?` or `#`,
    /// so an `@` in the path is path, and userinfo holding a delimiter is a
    /// malformed authority that fails closed (labeled "remote"), not a host
    /// found past the delimiter.
    #[test]
    fn a_url_names_this_machine_only_by_the_host_the_transport_dials() {
        for url in ["http://127.0.0.1:8080/v1", "http://localhost:8080/v1", "http://LOCALHOST/v1", "http://[::1]:8080/v1", "http://127.9.9.9/v1"] {
            assert!(url_names_this_machine(url), "{url}");
        }
        // (#316 review) The authority ends at `?` and `#` as well as `/`: these
        // dial example.invalid, whatever follows the `@`.
        for url in [
            "http://example.invalid?@127.0.0.1:9/v1",
            "http://example.invalid#@127.0.0.1:9/v1",
            "http://127.0.0.1@evil.example/v1",
            "http://localhost.evil.example/v1",
            "http://evil.example/127.0.0.1/v1",
            // (#316 re-review) The runtime's `url` crate reads `\` as `/`.
            "http://example.invalid\\@127.0.0.1:9/v1",
            "http://mlx.evil.example\\@localhost:8080/v1",
            "http://127.0.0.1:8080/v1 ",
            "not a url",
        ] {
            assert!(!url_names_this_machine(url), "{url}");
        }
    }

    #[test]
    fn only_lm_studio_and_the_loopback_default_engine_stay_on_this_machine() {
        let ep = |id: &str, url: &str| ModelEndpoint {
            url: Some(url.into()),
            source: EndpointSource::Named(id.into()),
            ..Default::default()
        };
        let leaves = |e: &ModelEndpoint, default_engine| brain_leaves_this_machine(EndpointKind::Unmanaged, Some(e), default_engine);
        assert!(!brain_leaves_this_machine(EndpointKind::Managed(ManagedBackend::Lmstudio), None, "lmstudio"));
        assert!(!leaves(&ep("mlx", "http://127.0.0.1:8080/v1"), "mlx"));
        assert!(!leaves(&ep("mlx", "http://127.0.0.1:8080/v1"), " mlx "), "default_engine is trimmed, as it resolves");
        assert!(leaves(&ep("mlx", "http://studio.tailnet:8080/v1"), "mlx"), "the default engine on another host");
        assert!(leaves(&ep("mlx", "http://example.invalid?@127.0.0.1:9/v1"), "mlx"), "a URL that dials elsewhere");
        assert!(leaves(&ep("mlx", "http://127.0.0.1:8080/v1"), "lmstudio"), "loopback, not the default engine");
        assert!(brain_leaves_this_machine(EndpointKind::Unmanaged, None, "mlx"), "nothing to read fails closed");
    }

    #[test]
    fn url_host_ends_the_authority_at_the_first_delimiter_like_the_transport() {
        assert_eq!(url_host("http://127.0.0.1:1234/gw/models@latest/v1").as_deref(), Some("127.0.0.1:1234"));
        assert_eq!(url_host("http://u:p@h:1/x").as_deref(), Some("h:1"));
        assert_eq!(url_host("http://u@h@h2:9/x").as_deref(), Some("h2:9"));
        assert_eq!(url_host("http://[::1]:8080/v1").as_deref(), Some("[::1]:8080"));
        for malformed in ["http://tok:pa/ss@h/", "https://tok:pa?ss@proxy.example/v1", "http://tok:pa#ss@h/", "http://h:notaport/x", "http:///x"] {
            assert_eq!(url_host(malformed), None, "{malformed}");
        }
    }

    /// (#3079) A bracketed host is an IPv6 literal only when it has a colon AND
    /// holds nothing but hex digits, colons and dots; anything else fails closed.
    #[test]
    fn url_host_accepts_a_bracketed_host_only_when_it_is_an_ipv6_literal() {
        assert_eq!(url_host("http://[fe80::1]/v1").as_deref(), Some("[fe80::1]"));
        assert_eq!(url_host("http://[::ffff:127.0.0.1]:80/v1").as_deref(), Some("[::ffff:127.0.0.1]:80"));
        for malformed in ["http://[beef]:80/v1", "http://[proxy:example]/v1", "http://[::1]x/v1", "http://[::1/v1"] {
            assert_eq!(url_host(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn validate_refuses_what_cannot_work_and_names_it() {
        let bad = ModelEndpoint { url: Some("example.azure.com".into()), ..Default::default() };
        assert!(bad.validate().unwrap_err().contains("http://"));
        let managed_with_url = ModelEndpoint {
            url: Some("http://localhost:1234".into()),
            managed: Some(ManagedBackend::Lmstudio.into()),
            ..Default::default()
        };
        assert!(managed_with_url.validate().unwrap_err().contains("lmstudio_url"));
        let effort_ignored = ModelEndpoint {
            url: Some("https://h/v1".into()),
            dialect: Some(Dialect::ChatCompletionsMaxTokens.into()),
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        assert!(effort_ignored.validate().unwrap_err().contains("reasoning_effort"));
        let no_source = ModelEndpoint {
            url: Some("https://h/v1".into()),
            auth: Some(EndpointAuth { auth_type: Some(EndpointAuthType::Bearer), ..Default::default() }),
            ..Default::default()
        };
        assert!(no_source.validate().is_err());
        let bad_limits = ModelEndpoint {
            url: Some("https://h/v1".into()),
            limits: Some(
                UsageLimits {
                    window: Some(UsageWindow { period: Some("weekly".into()), tokens: Some(1), ..Default::default() }),
                    ..Default::default()
                }
                .into(),
            ),
            ..Default::default()
        };
        assert!(bad_limits.validate().unwrap_err().contains("period"));
        assert!(ModelEndpoint::reference("x").validate().unwrap_err().contains("endpoints"));
        let ok = ModelEndpoint {
            url: Some("https://h/v1".into()),
            auth: Some(EndpointAuth {
                auth_type: Some(EndpointAuthType::Bearer),
                keychain: Some("item".into()),
                ..Default::default()
            }),
            limits: Some(UsageLimits { tokens_per_dispatch: Some(5), ..Default::default() }.into()),
            ..Default::default()
        };
        assert_eq!(ok.validate(), Ok(()));
    }

    /// (#2902 step 5, zero doctrine) A window of 0 tokens or 0 calls is not
    /// a budget: refused, naming the field and the way to turn a budget
    /// off. Unset stays fine, and so does `policy: off` with a real number.
    #[test]
    fn a_zero_window_is_refused_and_names_policy_off() {
        let with_policy = |policy: Option<BudgetPolicy>, tokens: Option<u64>, calls: Option<u64>| ModelEndpoint {
            url: Some("https://h/v1".into()),
            limits: Some(
                UsageLimits {
                    policy: policy.map(Lenient::Known),
                    window: Some(UsageWindow { period: Some("1d".into()), tokens, calls, ..Default::default() }),
                    ..Default::default()
                }
                .into(),
            ),
            ..Default::default()
        };
        let with = |tokens: Option<u64>, calls: Option<u64>| with_policy(None, tokens, calls);
        let t = with(Some(0), None).validate().unwrap_err();
        assert!(t.contains("limits.window.tokens is 0") && t.contains("set policy off"), "{t}");
        let c = with(None, Some(0)).validate().unwrap_err();
        assert!(c.contains("limits.window.calls is 0") && c.contains("set policy off"), "{c}");
        assert_eq!(with(Some(1), Some(1)).validate(), Ok(()));
        // (5th review MF2) Under `off` the number is inert: the operator did
        // what the refusal asks, so it is not refused. `warn` and `wait` are.
        assert_eq!(with_policy(Some(BudgetPolicy::Off), Some(0), Some(0)).validate(), Ok(()), "off + 0 is fine");
        for p in [BudgetPolicy::Warn, BudgetPolicy::Wait] {
            assert!(with_policy(Some(p), Some(0), None).validate().unwrap_err().contains("is 0"), "{p:?} + 0");
        }
    }

    #[test]
    #[serial_test::serial] // sets and clears a test-only env var
    fn credential_source_prefers_a_present_env_var_then_the_keychain() {
        let var = "DMX_2902_CRED_SOURCE_TEST";
        let auth = EndpointAuth {
            auth_type: Some(EndpointAuthType::ApiKey),
            keychain: Some("item".into()),
            key_env: Some(var.into()),
            ..Default::default()
        };
        unsafe { std::env::remove_var(var) };
        assert_eq!(auth.credential_source(), CredentialSource::Keychain("item"));
        unsafe { std::env::set_var(var, "x") };
        assert_eq!(auth.credential_source(), CredentialSource::Env(var));
        unsafe { std::env::set_var(var, "") };
        assert_eq!(auth.credential_source(), CredentialSource::Keychain("item"), "an empty var is absent");
        unsafe { std::env::remove_var(var) };
        let env_only = EndpointAuth { keychain: None, ..auth.clone() };
        assert_eq!(env_only.credential_source(), CredentialSource::Missing { key_env: Some(var) });
        let untyped = EndpointAuth { auth_type: None, ..auth };
        assert_eq!(untyped.credential_source(), CredentialSource::NoHeader);
    }

    fn registry(json: &str) -> crate::ProfileRegistry {
        let mut r: crate::ProfileRegistry = serde_json::from_str(json).unwrap();
        r.materialize_endpoints();
        r
    }

    #[test]
    fn a_named_endpoint_materializes_to_its_definition_and_round_trips_as_the_id() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[{"id":"gpt-4o","endpoint":"azure"}]}},
                "endpoints":{"azure":{"url":"https://h.example/v1","api_version":"v1",
                    "auth":{"type":"api-key","keychain":"item"},"limits":{"tokens_per_dispatch":5}}}}"#,
        );
        let ep = r.profiles["p"].models[0].endpoint.as_ref().unwrap();
        assert_eq!(ep.source, EndpointSource::Named("azure".into()));
        assert_eq!(ep.url.as_deref(), Some("https://h.example/v1"));
        assert_eq!(ep.kind().unwrap(), EndpointKind::Unmanaged);
        assert_eq!(ep.limits.as_ref().unwrap().known().unwrap().tokens_per_dispatch, Some(5));
        let out = serde_json::to_value(&r).unwrap();
        assert_eq!(out["profiles"]["p"]["models"][0]["endpoint"], "azure", "written back as the id");
        assert_eq!(out["endpoints"]["azure"]["url"], "https://h.example/v1");
        assert!(r.validate().is_empty(), "{:?}", r.validate());
    }

    #[test]
    fn registry_validation_is_one_pass_over_every_rule() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[
                    {"id":"a","endpoint":"missing"},
                    {"id":"c"},
                    {"id":"d","n_ctx":1,"endpoint":"bad"}]}},
                "endpoints":{"bad":{"url":"ftp://nope"}}}"#,
        );
        let issues = r.validate();
        let errors: Vec<&str> = issues.iter().map(String::as_str).collect();
        assert!(errors.iter().any(|m| m.contains("\"missing\"") && m.contains("does not define")), "{errors:?}");
        assert!(errors.iter().any(|m| m.contains("endpoint \"bad\"") && m.contains("http://")), "{errors:?}");
        assert!(errors.iter().any(|m| m.contains("model \"c\"") && m.contains("n_ctx")), "{errors:?}");
        assert!(!errors.iter().any(|m| m.contains("model \"a\"") && m.contains("n_ctx")), "an unresolved endpoint is not a managed model missing n_ctx");
        assert_eq!(errors.len(), 3, "{errors:?}");
    }

    /// (#2902 review M1) The three new fields read leniently: a value this
    /// binary does not know (a NEWER darkmux's `"managed": "machine"`, a
    /// typo'd dialect, a limit written as a string) never fails the parse,
    /// serializes back as the value read, and is refused where it matters: at use for
    /// `managed`/`dialect` (they decide routing), in `validate` for all three.
    #[test]
    fn unknown_values_in_the_new_fields_read_leniently_and_are_refused_at_use() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[
                    {"id":"dialect","endpoint":"dialect"},
                    {"id":"managed","n_ctx":1,"endpoint":"managed"},
                    {"id":"limits","endpoint":"limits"}]}},
                "endpoints":{
                    "dialect":{"url":"https://h/v1","dialect":"responses"},
                    "managed":{"managed":"machine"},
                    "limits":{"url":"https://h/v1","limits":{"tokens_per_dispatch":"500k"}}}}"#,
        );
        let models = &r.profiles["p"].models;
        let dialect = &models[0];
        let ep = dialect.endpoint.as_ref().unwrap();
        assert_eq!(ep.kind().unwrap(), EndpointKind::Unmanaged);
        assert!(ep.resolved_dialect().unwrap_err().to_string().contains("responses"));
        assert!(ep.validate().unwrap_err().contains("responses"));
        assert_eq!(serde_json::to_value(&r).unwrap()["endpoints"]["dialect"]["dialect"], "responses", "written back as read");

        let err = models[1].endpoint_kind().unwrap_err().to_string();
        assert!(err.contains("machine") && err.contains("lmstudio"), "{err}");
        assert!(!models[1].is_managed(), "an unknown kind is never loaded on a guess");

        let ep = models[2].endpoint.as_ref().unwrap();
        assert_eq!(ep.kind().unwrap(), EndpointKind::Unmanaged, "unreadable limits never decide routing");
        assert!(ep.validate().unwrap_err().contains("limits"), "{:?}", ep.validate());
        assert_eq!(ep.limits_summary(), "(unreadable)");
    }

    /// (#2902 review M3, C5) A managed endpoint's address is `lmstudio_url`
    /// and its request shape is LM Studio's: an explicit `managed` that also
    /// declares a `url`, an `api_version` or another dialect is refused at
    /// use (never silently sent to the local LM Studio). An endpoint that
    /// declares neither `managed` nor `url` is refused too.
    #[test]
    fn a_managed_endpoint_that_declares_an_address_or_dialect_is_refused_at_use() {
        for (json, needle) in [
            (r#"{"managed":"lmstudio","url":"http://h:1234"}"#, "lmstudio_url"),
            (r#"{"managed":"lmstudio","api_version":"v1"}"#, "api_version"),
            (r#"{"managed":"lmstudio","dialect":"chat-completions"}"#, "dialect"),
            (r#"{"dialect":"chat-completions"}"#, "neither"),
            (r#"{"api_version":"v1"}"#, "neither"),
        ] {
            let ep: ModelEndpoint = serde_json::from_str(json).unwrap();
            let err = ep.kind().unwrap_err().to_string();
            assert!(err.contains(needle), "{json}: {err}");
            assert!(ep.chat_url().is_err(), "{json}");
        }
        let ok: ModelEndpoint = serde_json::from_str(r#"{"managed":"lmstudio","dialect":"chat-completions-max-tokens"}"#).unwrap();
        assert_eq!(ok.kind().unwrap(), EndpointKind::Managed(ManagedBackend::Lmstudio));
    }

    /// (#2902 review C6) Each distinct inline endpoint gets a UNIQUE
    /// suggested id: two deployments on one host are told apart by the
    /// deployment, the same definition shared by two models gets one id, and
    /// an id `endpoints` already defines is never suggested again.
    #[test]
    fn inline_rewrites_suggest_a_unique_id_per_distinct_endpoint() {
        let doc: serde_json::Value = serde_json::from_str(
            r#"{"profiles":{"p":{"models":[
                    {"id":"a","endpoint":{"url":"https://r.example/openai/deployments/gpt-4o","api_version":"v1"}},
                    {"id":"b","endpoint":{"url":"https://r.example/openai/deployments/gpt-5","api_version":"v1"}},
                    {"id":"c","endpoint":{"url":"https://r.example/openai/deployments/gpt-5","api_version":"v1"}},
                    {"id":"d","endpoint":{"url":"https://api.x.ai/v1"}},
                    {"id":"e","endpoint":"named"}]}},
                "endpoints":{"api.x.ai":{"url":"https://other.example/v1"}}}"#,
        )
        .unwrap();
        let rewrites = crate::ProfileRegistry::inline_endpoint_rewrites(&doc);
        let suggested: Vec<(&str, &str)> = rewrites.iter().map(|r| (r.path.as_str(), r.suggested_id.as_str())).collect();
        assert_eq!(
            suggested,
            [
                ("profiles.p.models[0].endpoint", "r.example-gpt-4o"),
                ("profiles.p.models[1].endpoint", "r.example-gpt-5"),
                ("profiles.p.models[2].endpoint", "r.example-gpt-5"),
                ("profiles.p.models[3].endpoint", "api.x.ai-2"),
            ],
            "one definition, one id; never an id `endpoints` already defines; a named endpoint is not inline"
        );
        let line = rewrites[3].line();
        assert!(line.contains("endpoints.\"api.x.ai-2\"") && line.contains("\"endpoint\": \"api.x.ai-2\""), "{line}");
    }

    fn ep(json: &str) -> ModelEndpoint {
        serde_json::from_str(json).unwrap()
    }

    /// (#3035) `concurrent_calls` is a limit on an endpoint darkmux does NOT
    /// manage. On a managed one the scheduler owns parallelism (residency and
    /// the backend's parallel slots), so declaring it is refused by
    /// `validate`, naming the scheduler; the spend limits stay legal there.
    /// The decision is `is_managed()`, never "is LM Studio".
    #[test]
    fn concurrent_calls_on_a_managed_endpoint_is_refused_naming_the_scheduler() {
        let managed = ep(r#"{"managed":"lmstudio","limits":{"concurrent_calls":2}}"#);
        let err = managed.validate().unwrap_err();
        assert!(err.contains("concurrent_calls") && err.contains("scheduler"), "{err}");
        let spend = ep(
            r#"{"managed":"lmstudio","limits":{"tokens_per_dispatch":9000,"policy":"warn","warn_at":0.8,
                "window":{"period":"1d","tokens":100000}}}"#,
        );
        assert!(spend.validate().is_ok(), "spend limits apply to a managed endpoint: {:?}", spend.validate());
        let unmanaged = ep(r#"{"url":"https://h/v1","limits":{"concurrent_calls":2}}"#);
        assert!(unmanaged.validate().is_ok(), "{:?}", unmanaged.validate());
    }

    /// (#3035) The per-dispatch cap is a budget in its own right: with only
    /// `tokens_per_dispatch` set the policy defaults to `warn`; `wait` needs a
    /// rolling `window` (a dispatch's own spend never expires, so nothing
    /// would free room); a policy with no budget at all still refuses.
    #[test]
    fn the_per_dispatch_cap_counts_by_default_and_wait_needs_a_window() {
        let cap_only: UsageLimits = serde_json::from_str(r#"{"tokens_per_dispatch":9000}"#).unwrap();
        assert_eq!(cap_only.resolved_policy(), Ok(BudgetPolicy::Warn));
        assert!(cap_only.validate().is_ok());
        let off: UsageLimits = serde_json::from_str(r#"{"tokens_per_dispatch":9000,"policy":"off"}"#).unwrap();
        assert_eq!(off.resolved_policy(), Ok(BudgetPolicy::Off));
        let wait_no_window: UsageLimits = serde_json::from_str(r#"{"tokens_per_dispatch":9000,"policy":"wait"}"#).unwrap();
        let err = wait_no_window.validate().unwrap_err();
        assert!(err.contains("wait") && err.contains("window"), "{err}");
        let nothing: UsageLimits = serde_json::from_str(r#"{"policy":"warn"}"#).unwrap();
        assert!(nothing.validate().is_err(), "a policy with no budget governs nothing");
        assert_eq!(UsageLimits::default().resolved_policy(), Ok(BudgetPolicy::Off), "no budget, nothing counted");
    }

    #[test]
    fn limits_summary_names_each_set_limit() {
        let l = UsageLimits {
            tokens_per_dispatch: Some(500000),
            concurrent_calls: Some(2),
            window: Some(UsageWindow {
                period: Some("1d".into()),
                tokens: Some(2000000),
                calls: Some(400),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(l.summary(), "500000 tokens/dispatch · 2 concurrent calls · 2000000 tokens, 400 calls per 1d");
        assert_eq!(UsageLimits::default().summary(), "");
    }

    /// (#3160) `max_wait` bounds how long a `wait` may hold a call: a period
    /// like the window's, meaningful only under `wait`, `0` is no bound.
    #[test]
    fn max_wait_is_a_period_that_applies_only_under_wait() {
        let window = || Some(UsageWindow { period: Some("30d".into()), tokens: Some(100), ..Default::default() });
        let wait = Some(Lenient::Known(BudgetPolicy::Wait));
        let ok = UsageLimits { window: window(), policy: wait.clone(), max_wait: Some("30m".into()), ..Default::default() };
        assert_eq!(ok.validate(), Ok(()));
        assert_eq!(ok.max_wait_secs(), Some(1_800));
        assert_eq!(ok.summary(), "100 tokens per 30d · waits at most 30m");
        let zero = UsageLimits { max_wait: Some("0m".into()), ..ok.clone() };
        assert_eq!((zero.validate(), zero.max_wait_secs()), (Ok(()), None));
        let bad = UsageLimits { max_wait: Some("an hour".into()), ..ok.clone() };
        assert!(bad.validate().unwrap_err().contains("limits.max_wait"));
        let warn = UsageLimits { policy: None, ..ok };
        let why = warn.validate().unwrap_err();
        assert!(why.contains("max_wait") && why.contains("`wait`"), "{why}");
    }

    /// (#3397) Caching reads the same registry as served-on: only the
    /// provider whose row defaults `messages` (Anthropic) is sent it; every
    /// other listed provider keeps the unmanaged default, and so does a
    /// lookalike host.
    #[test]
    fn only_the_registry_row_that_defaults_messages_is_sent_it() {
        let ep = |url: &str| ModelEndpoint { url: Some(url.into()), ..Default::default() };
        for url in [
            "https://api.openai.com/v1",
            "https://res.openai.azure.com/openai/deployments/d",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1",
            "https://openrouter.ai/api/v1",
            "https://evil-openai.azure.com.attacker.net/v1",
        ] {
            assert_eq!(ep(url).resolved_dialect().unwrap(), Dialect::ChatCompletions, "{url}");
        }
        assert_eq!(ep("https://openrouter.ai/api/v1").provider().map(|p| p.name), Some("OpenRouter"));
        assert_eq!(ep("https://evil-openai.azure.com.attacker.net/v1").provider(), None);
        assert_eq!(ModelEndpoint::managed_lmstudio().provider(), None, "a managed endpoint has no host");
    }

    /// (#3397) Which machine served an endpoint: managed is the submitting
    /// machine, a listed host is its provider's (`unknown`), any other `url`
    /// endpoint says so itself, and one that does not is undeclared.
    #[test]
    fn hardware_is_fixed_for_managed_and_listed_hosts_and_declared_otherwise() {
        let ep = |json: &str| -> ModelEndpoint { serde_json::from_str(json).unwrap() };
        assert_eq!(ModelEndpoint::managed_lmstudio().hardware_basis(), HardwareBasis::Managed);
        let claude = ep(r#"{"url":"https://api.anthropic.com/v1"}"#).hardware_basis();
        assert!(matches!(claude, HardwareBasis::Provider(p) if p.name == "Anthropic API"), "{claude:?}");
        assert_eq!(claude.hardware(), Some(Hardware::Unknown));
        let flint = ep(r#"{"url":"http://studio.local:8080/v1","hardware":"unknown"}"#);
        assert_eq!(flint.hardware_basis(), HardwareBasis::Declared(Hardware::Unknown));
        let here = ep(r#"{"url":"http://127.0.0.1:8080/v1","hardware":"submitting-machine"}"#);
        assert_eq!(here.hardware_basis().hardware(), Some(Hardware::SubmittingMachine));
        let bare = ep(r#"{"url":"http://127.0.0.1:8080/v1"}"#);
        assert_eq!(bare.hardware_basis(), HardwareBasis::Undeclared, "the address is never read as the answer");
        let typo = ep(r#"{"url":"http://h:8080/v1","hardware":"this-machine"}"#);
        assert_eq!(typo.hardware_basis(), HardwareBasis::Undeclared, "an unknown value is never guessed");
        assert_eq!(ModelEndpoint::reference("gone").hardware_basis(), HardwareBasis::Unusable);
    }

    /// (#3833) Whether an endpoint continues a trailing assistant message:
    /// LM Studio does; every other kind is assumed to restart it (a prefill
    /// sent to one silently starts the turn over, while the note works
    /// everywhere). A declaration wins, in either direction.
    #[test]
    fn assistant_prefill_defaults_by_kind_and_can_be_declared() {
        let ep = |json: &str| -> ModelEndpoint { serde_json::from_str(json).unwrap() };
        let resolved = |json: &str| ep(json).resolved_assistant_prefill().unwrap();
        assert_eq!(ModelEndpoint::managed_lmstudio().resolved_assistant_prefill().unwrap(), AssistantPrefill::Continues);
        assert_eq!(resolved(r#"{"url":"http://127.0.0.1:8080/v1"}"#), AssistantPrefill::Restarts);
        assert_eq!(resolved(r#"{"managed":"tensorfold","port":8091}"#), AssistantPrefill::Restarts);
        assert_eq!(resolved(r#"{"managed":"flint","port":8092}"#), AssistantPrefill::Restarts);
        assert_eq!(resolved(r#"{"url":"http://lan:1234/v1","assistant_prefill":"continues"}"#), AssistantPrefill::Continues);
        assert_eq!(resolved(r#"{"managed":"lmstudio","assistant_prefill":"restarts"}"#), AssistantPrefill::Restarts);
        assert_eq!(serde_json::to_value(AssistantPrefill::Restarts).unwrap(), "restarts");
        assert_eq!(AssistantPrefill::Continues.as_str(), "continues");
    }

    /// (#3833, contract 9) An unknown value reads leniently, is written back
    /// as read, and is refused at use naming the valid values, never read as
    /// either one. On a `messages` endpoint a declaration is refused: that
    /// dialect never sends a trailing assistant message (Claude refuses one),
    /// so it carries a cut-off turn forward itself and the key does nothing.
    #[test]
    fn assistant_prefill_refuses_an_unknown_value_and_a_messages_endpoint() {
        let ep = |json: &str| -> ModelEndpoint { serde_json::from_str(json).unwrap() };
        let typo = ep(r#"{"url":"http://h:8080/v1","assistant_prefill":"resumes"}"#);
        let err = typo.resolved_assistant_prefill().unwrap_err().to_string();
        assert!(err.contains("resumes") && err.contains(r#""continues" and "restarts""#), "{err}");
        assert!(typo.validate().unwrap_err().contains("resumes"));
        assert_eq!(serde_json::to_value(&typo).unwrap()["assistant_prefill"], "resumes", "written back as read");
        for json in [
            r#"{"url":"https://api.anthropic.com/v1","assistant_prefill":"continues"}"#,
            r#"{"url":"https://h/v1","dialect":"messages","assistant_prefill":"restarts"}"#,
        ] {
            let err = ep(json).resolved_assistant_prefill().unwrap_err().to_string();
            assert!(err.contains("messages") && err.contains("assistant_prefill"), "{err}");
            assert!(ep(json).validate().is_err(), "{json}");
        }
        assert_eq!(
            ep(r#"{"url":"https://api.anthropic.com/v1"}"#).resolved_assistant_prefill().unwrap(),
            AssistantPrefill::Restarts,
            "undeclared, a messages endpoint reads as what it does"
        );
    }

    /// (#3397) `hardware` where darkmux already knows the answer is refused
    /// beside it rather than silently ignored.
    #[test]
    fn hardware_on_a_managed_endpoint_or_a_listed_host_is_refused() {
        let ep = |json: &str| -> ModelEndpoint { serde_json::from_str(json).unwrap() };
        let managed = ep(r#"{"managed":"lmstudio","hardware":"unknown"}"#).validate().unwrap_err();
        assert!(managed.contains("managed") && managed.contains("hardware"), "{managed}");
        let listed = ep(r#"{"url":"https://api.openai.com/v1","hardware":"submitting-machine"}"#).validate().unwrap_err();
        assert!(listed.contains("OpenAI API") && listed.contains("unknown"), "{listed}");
        assert_eq!(ep(r#"{"url":"http://studio.local:8080/v1","hardware":"unknown"}"#).validate(), Ok(()));
    }

    /// (#3399 review) False NEGATIVES: a provider's host spelled the way a
    /// WHATWG parser (`ureq`, Node's `URL`) or curl still reaches it is never
    /// taken as `submitting-machine`. An empty port and IDNA's full stops are
    /// read as the provider, so the registry's answer and its dialect hold;
    /// a spelling darkmux cannot read unambiguously fixes no answer at all
    /// and names why, without echoing the URL's credentials.
    #[test]
    fn a_provider_host_however_a_client_spells_it_is_never_the_submitting_machine() {
        let ep = |url: &str| -> ModelEndpoint {
            serde_json::from_value(serde_json::json!({"url": url, "hardware": "submitting-machine"})).unwrap()
        };
        for (url, provider) in [
            ("https://api.anthropic.com:/v1", "Anthropic API"),
            ("https://u:p@api.anthropic.com:/v1", "Anthropic API"),
            ("https://api\u{3002}anthropic\u{3002}com/v1", "Anthropic API"),
            ("https://api\u{FF0E}openai\u{FF61}com/v1", "OpenAI API"),
            ("https://api.openai.com:/v1", "OpenAI API"),
        ] {
            let e = ep(url);
            assert!(matches!(e.hardware_basis(), HardwareBasis::Provider(p) if p.name == provider), "{url}: {:?}", e.hardware_basis());
            assert_eq!(e.host_problem(), None, "{url}");
        }
        assert_eq!(ep("https://api.anthropic.com:/v1").resolved_dialect().unwrap(), Dialect::Messages, "and its caching");
        for url in [
            "https://api%2eanthropic.com/v1",
            "https://api.anthropic.com\\v1",
            "https://api.anth\tropic.com/v1",
            "https://api.anthropic.com /v1",
            "https://api.anthr\u{00F6}pic.com/v1",
            "https://tok@api.anthropic.com:x/v1",
        ] {
            let e = ep(url);
            assert_eq!(e.hardware_basis(), HardwareBasis::UnreadableHost, "{url}");
            assert_eq!(e.hardware_basis().hardware(), None, "{url}: never the declared submitting-machine");
            let why = e.host_problem().unwrap_or_else(|| panic!("{url}: a reason"));
            assert!(!why.contains("tok"), "{url}: the reason never names credentials: {why}");
        }
        // Each reason names what darkmux could not read.
        for (url, says) in [
            ("https://api.anthropic.com\\v1", "backslash"),
            ("https://api.anth\tropic.com/v1", "U+0009"),
            ("https://api.anthropic.com/v1 x", "U+0020"),
            ("https://api%2eanthropic.com/v1", "percent-encoded"),
            ("https://api.anthr\u{00F6}pic.com/v1", "U+00F6"),
        ] {
            let why = readable_host(url).unwrap_err();
            assert!(why.contains(says), "{url}: {why}");
        }
        assert_eq!(readable_host("https://tok@[::1]:/v1").as_deref(), Ok("[::1]"));
        assert_eq!(readable_host("http://studio.local:8080/v1").as_deref(), Ok("studio.local:8080"));
        assert_eq!(ModelEndpoint::managed_lmstudio().host_problem(), None);
    }

    /// (#3448) A Tensorfold endpoint is managed (darkmux starts the server and
    /// chooses its model) and is served on this machine at its own `port`:
    /// no `url`, no provider, the submitting machine's hardware, and the
    /// dialect proven against `tensorfold-native serve` on this machine.
    #[test]
    fn a_tensorfold_endpoint_is_managed_and_served_on_its_port() {
        let tf = ep(r#"{"managed":"tensorfold","port":8091}"#);
        assert_eq!(tf.kind().unwrap(), EndpointKind::Managed(ManagedBackend::Tensorfold));
        assert!(tf.kind().unwrap().is_managed());
        assert_eq!(tf.chat_url().unwrap(), "http://127.0.0.1:8091/v1/chat/completions");
        assert_eq!(tf.resolved_dialect().unwrap(), Dialect::ChatCompletions);
        assert_eq!(tf.host(), None);
        assert_eq!(tf.provider(), None);
        assert_eq!(tf.hardware_basis(), HardwareBasis::Managed);
        assert!(tf.validate().is_ok(), "{:?}", tf.validate());
        assert_eq!(serde_json::to_value(&tf).unwrap(), serde_json::json!({"managed": "tensorfold", "port": 8091}));
    }

    /// (#3448) `port` is where darkmux serves a Tensorfold endpoint, and only
    /// that: a Tensorfold endpoint without one, or with a `url`, `api_version`
    /// or another dialect, is refused at use; a `port` anywhere else is
    /// refused rather than silently ignored (an LM Studio endpoint's address
    /// is `lmstudio_url`, an unmanaged one's is its `url`).
    #[test]
    fn port_belongs_to_a_tensorfold_endpoint_and_nothing_else() {
        for (json, needles) in [
            (r#"{"managed":"tensorfold"}"#, &["`port`", "tensorfold"][..]),
            (r#"{"managed":"tensorfold","port":0}"#, &["`port`", "1"][..]),
            (r#"{"managed":"tensorfold","port":8091,"url":"http://127.0.0.1:8091/v1"}"#, &["`url`", "`port`"][..]),
            (r#"{"managed":"tensorfold","port":8091,"api_version":"v1"}"#, &["api_version"][..]),
            (r#"{"managed":"tensorfold","port":8091,"dialect":"chat-completions-max-tokens"}"#, &["dialect", "chat-completions"][..]),
            (r#"{"managed":"lmstudio","port":1234}"#, &["`port`", "lmstudio_url"][..]),
            (r#"{"url":"http://127.0.0.1:8090/v1","port":8090}"#, &["`port`", "`url`"][..]),
        ] {
            let e = ep(json);
            let err = e.kind().unwrap_err().to_string();
            for n in needles {
                assert!(err.contains(n), "{json}: expected {n:?} in: {err}");
            }
            assert!(e.chat_url().is_err(), "{json}");
            assert!(e.validate().is_err(), "{json}");
        }
        let lms_dialect_msg = ep(r#"{"managed":"lmstudio","dialect":"chat-completions"}"#).kind().unwrap_err().to_string();
        assert!(lms_dialect_msg.contains("LM Studio"), "the LM Studio refusal still names LM Studio: {lms_dialect_msg}");
    }

    /// (#3448) `engine_args` are extra flags for the server darkmux starts,
    /// so they belong only to a model on a Tensorfold endpoint, and never
    /// name a flag darkmux sets itself or a secret. Refused at every
    /// dispatching preflight, naming the model's path.
    #[test]
    fn engine_args_belong_to_a_tensorfold_model_and_never_set_what_darkmux_sets() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[
                    {"id":"ok","n_ctx":8192,"endpoint":"tf","engine_args":["--drafter","z/d","--keep-warm"]},
                    {"id":"lms","n_ctx":8192,"engine_args":["--drafter","z/d"]},
                    {"id":"hosted","endpoint":"hosted","engine_args":["--x"]},
                    {"id":"port","n_ctx":8192,"endpoint":"tf","engine_args":["--port","9000"]},
                    {"id":"eq","n_ctx":8192,"endpoint":"tf","engine_args":["--context=4096"]},
                    {"id":"key","n_ctx":8192,"endpoint":"tf","engine_args":["--api-key","s3cret"]},
                    {"id":"blank","n_ctx":8192,"endpoint":"tf","engine_args":[""]},
                    {"id":"host","n_ctx":8192,"endpoint":"tf","engine_args":["--host","0.0.0.0"]},
                    {"id":"name","n_ctx":8192,"endpoint":"tf","engine_args":["--name=x"]},
                    {"id":"short","n_ctx":8192,"endpoint":"tf","engine_args":["-p","9000"]},
                    {"id":"negative","n_ctx":8192,"endpoint":"tf","engine_args":["--seed","-1"]},
                    {"id":"dashdash","n_ctx":8192,"endpoint":"tf","engine_args":["--"]}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":8091},
                             "hosted":{"url":"https://h.example/v1"}}}"#,
        );
        let models = &r.profiles["p"].models;
        assert_eq!(models[0].engine_args, ["--drafter", "z/d", "--keep-warm"]);
        assert_eq!(models[0].engine_args_problem(), None);
        for (i, needles) in [
            (1, &["engine_args", "tensorfold", "`lmstudio`"][..]),
            (2, &["engine_args", "tensorfold"][..]),
            (3, &["--port", "darkmux sets"][..]),
            (4, &["--context", "n_ctx"][..]),
            (5, &["--api-key", "secret"][..]),
            (6, &["empty"][..]),
            (7, &["--host", "loopback"][..]),
            (8, &["--name", "darkmux:"][..]),
            (9, &["short flag", "`-p`", "long"][..]),
            (11, &["`--`", "darkmux's own flags"][..]),
        ] {
            let why = models[i].engine_args_problem().unwrap_or_else(|| panic!("model {i}: refused"));
            for n in needles {
                assert!(why.contains(n), "model {i}: expected {n:?} in: {why}");
            }
            assert!(!why.contains("s3cret"), "a refusal never echoes a flag's value");
        }
        let invalid = crate::config_enum::invalid_engine_args(&r);
        let paths: Vec<String> = invalid.iter().map(|v| v.set_in.to_string()).collect();
        assert_eq!(models[10].engine_args_problem(), None, "a negative value is not a short flag");
        assert_eq!(paths.len(), 10, "{paths:?}");
        assert!(paths.iter().all(|p| p.contains("engine_args")), "{paths:?}");
        assert!(paths[0].contains("models[1]"), "{paths:?}");
        assert!(invalid.iter().all(|v| !v.to_string().contains("s3cret")));
        assert_eq!(serde_json::to_value(&models[1]).unwrap()["engine_args"], serde_json::json!(["--drafter", "z/d"]));
        assert!(serde_json::to_value(pm(r#"{"id":"m"}"#)).unwrap().get("engine_args").is_none(), "absent stays absent");
    }

    /// (#3448) A profile model on a Tensorfold endpoint is dispatchable (the
    /// dispatch starts its server); the utility binding on one is refused,
    /// naming the binding, since utility jobs do not start servers.
    #[test]
    fn only_the_utility_binding_on_a_tensorfold_endpoint_is_refused() {
        let with_utility = |utility: &str| {
            registry(&format!(
                r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":8192,"endpoint":"tf"}}]}}}},
                    "endpoints":{{"tf":{{"managed":"tensorfold","port":8091}},
                                 "hosted":{{"url":"http://127.0.0.1:8090/v1"}}}},
                    "internal":{{"utility":{utility}}}}}"#
            ))
        };
        assert!(crate::config_enum::utility_on_engine_server(&with_utility(r#"{"id":"u","n_ctx":8}"#)).is_empty());
        assert!(crate::config_enum::utility_on_engine_server(&with_utility(r#"{"id":"u","n_ctx":8,"endpoint":"hosted"}"#)).is_empty());
        let refused = crate::config_enum::utility_on_engine_server(&with_utility(r#"{"id":"u","n_ctx":8,"endpoint":"tf"}"#));
        assert_eq!(refused.len(), 1);
        let line = refused[0].to_string();
        assert!(line.contains("internal.utility.endpoint") && line.contains("#3448"), "{line}");
    }

    /// (#3453) A Flint endpoint is managed (darkmux starts rec's own server
    /// for the profile's model) and is served on this machine at its own
    /// `port`, exactly as a Tensorfold one: no `url`, no provider, the
    /// submitting machine's hardware.
    #[test]
    fn a_flint_endpoint_is_managed_and_served_on_its_port() {
        let fl = ep(r#"{"managed":"flint","port":8092}"#);
        assert_eq!(fl.kind().unwrap(), EndpointKind::Managed(ManagedBackend::Flint));
        assert_eq!(fl.chat_url().unwrap(), "http://127.0.0.1:8092/v1/chat/completions");
        assert_eq!(fl.resolved_dialect().unwrap(), Dialect::ChatCompletions);
        assert_eq!((fl.host(), fl.provider()), (None, None));
        assert_eq!(fl.hardware_basis(), HardwareBasis::Managed);
        assert!(fl.validate().is_ok(), "{:?}", fl.validate());
        assert_eq!(serde_json::to_value(&fl).unwrap(), serde_json::json!({"managed": "flint", "port": 8092}));
        for (json, needles) in [
            (r#"{"managed":"flint"}"#, &["`port`", "flint"][..]),
            (r#"{"managed":"flint","port":0}"#, &["`port`", "1"][..]),
            (r#"{"managed":"flint","port":8092,"url":"http://127.0.0.1:8092/v1"}"#, &["`url`", "`port`"][..]),
            (r#"{"managed":"flint","port":8092,"dialect":"chat-completions-max-tokens"}"#, &["dialect", "Flint"][..]),
        ] {
            let err = ep(json).kind().unwrap_err().to_string();
            for n in needles {
                assert!(err.contains(n), "{json}: expected {n:?} in: {err}");
            }
        }
        assert!(EndpointKind::Managed(ManagedBackend::Flint).starts_servers());
        assert!(EndpointKind::Managed(ManagedBackend::Tensorfold).starts_servers());
        assert!(!EndpointKind::Managed(ManagedBackend::Lmstudio).starts_servers());
        assert!(!EndpointKind::Unmanaged.starts_servers());
    }

    /// (#3453) A Flint model's `engine_args` are `rec-mlx serve flint` flags
    /// from the fixed set rec 0.1.0 accepts, checked at load (rec has no
    /// `capabilities` command to ask): an unknown flag, a value outside a
    /// listed set, a missing or non-numeric value, a value on a switch, and
    /// the flags darkmux sets itself are refused, never echoing a value.
    #[test]
    fn flint_engine_args_are_the_flags_rec_accepts_and_never_what_darkmux_sets() {
        let model = |args: &[&str]| {
            let r = registry(&format!(
                r#"{{"profiles":{{"p":{{"models":[{{"id":"flint-int4","n_ctx":8192,"endpoint":"fl","engine_args":{}}}]}}}},
                    "endpoints":{{"fl":{{"managed":"flint","port":8092}}}}}}"#,
                serde_json::to_string(args).unwrap()
            ));
            r.profiles["p"].models[0].clone()
        };
        for ok in [
            &["--grammar", "flint", "--enforce-tool-schemas", "--metrics", "/tmp/flint-metrics.jsonl"][..],
            &["--metrics=/tmp/m.jsonl", "--fast-sync"][..],
            &["--temperature", "0.6", "--top-p=0.95", "--top-k", "20", "--max-tokens", "4096"][..],
            &["--fast-sync"][..],
            &["--no-fast-sync", "--grammar=none"][..],
        ] {
            assert_eq!(model(ok).engine_args_problem(), None, "{ok:?}");
        }
        for (args, needles) in [
            (&["--turbo"][..], &["`--turbo`", "rec-mlx serve flint"][..]),
            (&["--grammar", "s3cret"][..], &["`--grammar`", "none, flint"][..]),
            (&["--grammar"][..], &["`--grammar`", "value"][..]),
            (&["--temperature", "warm"][..], &["`--temperature`", "number"][..]),
            (&["--top-k", "2.5"][..], &["`--top-k`", "whole number"][..]),
            (&["--metrics"][..], &["`--metrics`", "takes a value"][..]),
            (&["--metrics", "--fast-sync"][..], &["`--metrics`", "takes a value"][..]),
            (&["--fast-sync", "yes"][..], &["`--fast-sync`", "takes no value"][..]),
            (&["--enforce-tool-schemas=yes"][..], &["`--enforce-tool-schemas`", "takes no value"][..]),
            (&["--model-dir", "/x"][..], &["`--model-dir`", "darkmux sets"][..]),
            (&["--manifest=/x.json"][..], &["`--manifest`", "darkmux sets"][..]),
            (&["--context-limit", "9"][..], &["`--context-limit`", "n_ctx"][..]),
            (&["--port", "9"][..], &["`--port`", "darkmux sets"][..]),
            (&["--api-key-file", "/k"][..], &["`--api-key-file`", "loopback"][..]),
            (&["-p", "9"][..], &["short flag"][..]),
        ] {
            let why = model(args).engine_args_problem().unwrap_or_else(|| panic!("{args:?}: refused"));
            for n in needles {
                assert!(why.contains(n), "{args:?}: expected {n:?} in: {why}");
            }
            assert!(!why.contains("s3cret") && !why.contains("warm"), "never echoes a value: {why}");
        }
        let lms = pm(r#"{"id":"m","n_ctx":8,"engine_args":["--fast-sync"]}"#);
        let why = lms.engine_args_problem().unwrap();
        assert!(why.contains("tensorfold") && why.contains("flint"), "names both engines that take them: {why}");
    }

    /// A Tensorfold model's `engine_args` never reach a flag darkmux sets by
    /// another spelling the engine could read as it (an abbreviation such as
    /// `--ho`, `--por=9`), nor `--api-key-file` (a secret's path) or `--alias`
    /// (another name the server would answer to beside its `darkmux:` one).
    /// A longer flag that merely starts with a reserved one is the engine's.
    #[test]
    fn tensorfold_engine_args_refuse_abbreviations_the_key_file_and_alias() {
        let model = |args: &[&str]| {
            let r = registry(&format!(
                r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":8192,"endpoint":"tf","engine_args":{}}}]}}}},
                    "endpoints":{{"tf":{{"managed":"tensorfold","port":8091}}}}}}"#,
                serde_json::to_string(args).unwrap()
            ));
            r.profiles["p"].models[0].clone()
        };
        for (args, needles) in [
            (&["--ho", "0.0.0.0"][..], &["`--ho`", "`--host`"][..]),
            (&["--por=9"][..], &["`--por`", "`--port`"][..]),
            (&["--cont", "4"][..], &["`--cont`", "`--context`"][..]),
            (&["--na", "x"][..], &["`--na`", "`--name`"][..]),
            (&["--api-key-f", "/k"][..], &["`--api-key-f`", "`--api-key-file`"][..]),
            (&["--api-key-file", "/k"][..], &["`--api-key-file`", "secret"][..]),
            (&["--alias", "x"][..], &["`--alias`", "darkmux:"][..]),
        ] {
            let why = model(args).engine_args_problem().unwrap_or_else(|| panic!("{args:?}: refused"));
            for n in needles {
                assert!(why.contains(n), "{args:?}: expected {n:?} in: {why}");
            }
        }
        for ok in [&["--name-priority", "x"][..], &["--allowed-host", "h"][..], &["--no-update-check"][..]] {
            assert_eq!(model(ok).engine_args_problem(), None, "{ok:?}");
        }
    }

    /// (#3453) rec holds a single-instance lock, so a machine runs one Flint
    /// server: a second `"managed": "flint"` endpoint is refused by every
    /// dispatching preflight (contract 7 style: the key path and why),
    /// naming the one already declared. One is fine.
    #[test]
    fn a_second_flint_endpoint_is_refused_naming_the_first() {
        let one = registry(
            r#"{"profiles":{"p":{"models":[{"id":"flint-int4","n_ctx":8,"endpoint":"fl"}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092},"tf":{"managed":"tensorfold","port":8091}}}"#,
        );
        assert!(crate::config_enum::extra_flint_endpoints(&one).is_empty());
        let two = registry(
            r#"{"profiles":{"p":{"models":[{"id":"flint-int4","n_ctx":8,"endpoint":"fl"}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092},"fl2":{"managed":"flint","port":8093},
                             "fl3":{"managed":"flint","port":8094}}}"#,
        );
        let refused = crate::config_enum::extra_flint_endpoints(&two);
        let lines: Vec<String> = refused.iter().map(ToString::to_string).collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("profiles.json key `endpoints.fl2.managed`") && lines[0].contains("`endpoints.fl`"), "{lines:?}");
        assert!(lines[1].contains("`endpoints.fl3.managed`") && lines[0].contains("single-instance"), "{lines:?}");
    }

    /// (#3453) A utility binding on a Flint endpoint is refused like one on
    /// Tensorfold, naming the backend it is bound to; and nothing on a Flint
    /// endpoint needs LM Studio.
    #[test]
    fn the_utility_binding_on_a_flint_endpoint_is_refused_and_flint_needs_no_lm_studio() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[{"id":"flint-int4","n_ctx":8192,"endpoint":"fl"}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092}},
                "internal":{"utility":{"id":"u","n_ctx":8,"endpoint":"fl"}}}"#,
        );
        let refused = crate::config_enum::utility_on_engine_server(&r);
        assert_eq!(refused.len(), 1);
        assert!(refused[0].to_string().contains("`flint` endpoint"), "{}", refused[0]);
        assert!(!r.needs_lmstudio(), "a Flint model and binding need no LM Studio");
    }

    /// LM Studio names a load made without an identifier (its app, a bare
    /// `lms load`) by the model key, so an opt-out `identifier` equal to that
    /// key collides with the operator's own load of the model. Refused at
    /// preflight naming the key and the fix; a namespaced or distinct
    /// identifier, or none, passes.
    #[test]
    fn an_identifier_equal_to_the_bare_model_key_is_refused() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[
                {"id":"qwen/qwen3.8-27b","n_ctx":8192,"identifier":"qwen/qwen3.8-27b"},
                {"id":"qwen/qwen3.8-27b@4bit","n_ctx":8192,"identifier":"qwen/qwen3.8-27b"},
                {"id":"qwen/qwen3.8-27b@8bit","n_ctx":8192,"identifier":"qwen/qwen3.8-27b@8bit"},
                {"id":"darkmux:phi-4","n_ctx":8192,"identifier":"phi-4"},
                {"id":"qwen/qwen3.8-27b","n_ctx":8192,"identifier":"darkmux:qwen/qwen3.8-27b"},
                {"id":"qwen/qwen3.8-27b","n_ctx":8192,"identifier":"my-qwen"},
                {"id":"qwen/qwen3.8-27b","n_ctx":8192},
                {"id":"hosted","endpoint":"hosted","identifier":"hosted"}]}},
                "endpoints":{"hosted":{"url":"https://h.example/v1"}}}"#,
        );
        let models = &r.profiles["p"].models;
        for (i, key) in [(0, "qwen/qwen3.8-27b"), (1, "qwen/qwen3.8-27b"), (2, "qwen/qwen3.8-27b@8bit"), (3, "phi-4")] {
            let why = models[i].identifier_problem().unwrap_or_else(|| panic!("model {i}: refused"));
            for n in [&format!("`{key}`")[..], "LM Studio", "darkmux:"] {
                assert!(why.contains(n), "model {i}: expected {n:?} in: {why}");
            }
        }
        for (i, m) in models.iter().enumerate().skip(4) {
            assert_eq!(m.identifier_problem(), None, "model {i}");
        }
        let invalid = crate::config_enum::colliding_identifiers(&r);
        let paths: Vec<String> = invalid.iter().map(|v| v.set_in.to_string()).collect();
        assert_eq!(paths, (0..4).map(|i| format!("profiles.json key `profiles.p.models[{i}].identifier`")).collect::<Vec<_>>());
        assert!(invalid.iter().all(|v| v.valid.contains("darkmux:")), "the fix names a namespaced identifier");
    }

    /// Two models with different ids under one `darkmux:` identifier (an
    /// explicit one, or one equal to another model's default) would let one
    /// model's dispatch reuse the other's load. Refused at preflight naming
    /// both; the same id in two profiles shares its identifier by design.
    #[test]
    fn two_models_sharing_one_darkmux_identifier_are_refused() {
        let r = registry(
            r#"{"profiles":{
                "a":{"models":[{"id":"qwen3.6-27b","n_ctx":8192,"identifier":"darkmux:coder"},{"id":"y","n_ctx":8192}]},
                "b":{"models":[{"id":"qwen/qwen3.8-27b","n_ctx":8192,"identifier":"darkmux:coder"},
                               {"id":"x","n_ctx":8192,"identifier":"darkmux:y"},
                               {"id":"qwen3.6-27b","n_ctx":4096,"identifier":"darkmux:coder"},
                               {"id":"darkmux:y","n_ctx":4096}]},
                "c":{"models":[{"id":"p","n_ctx":8192,"identifier":"my-coder"},{"id":"q","n_ctx":8192,"identifier":"my-coder"},
                               {"id":"h1","endpoint":"hosted","identifier":"darkmux:h"},
                               {"id":"h2","endpoint":"hosted","identifier":"darkmux:h"}]}},
                "endpoints":{"hosted":{"url":"https://h.example/v1"}}}"#,
        );
        // An opt-out identifier outside the namespace is matched with its key
        // (never reused across ids), and a hosted model loads nothing, so
        // neither pair is refused.
        let invalid = crate::config_enum::shared_darkmux_identifiers(&r);
        let found: Vec<(String, &str)> = invalid.iter().map(|v| (v.set_in.to_string(), v.problem.as_str())).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].0.contains("profiles.b.models[0].identifier"), "{found:?}");
        assert!(found[0].1.contains("`darkmux:coder`") && found[0].1.contains("profiles.a.models[0]"), "{found:?}");
        assert!(found[1].0.contains("profiles.b.models[1].identifier"), "{found:?}");
        assert!(found[1].1.contains("`darkmux:y`") && found[1].1.contains("profiles.a.models[1]"), "{found:?}");
    }

    /// An explicit `identifier` on a variant id cannot tell this variant's
    /// load from another quantization's when LM Studio lists both under the
    /// base key, so it is refused at preflight with the remedy: drop it, the
    /// default `darkmux:<id>` names the variant exactly. The default, and an
    /// explicit identifier on a non-variant id, pass.
    #[test]
    fn an_explicit_identifier_on_a_variant_id_is_refused() {
        let r = registry(
            r#"{"profiles":{"p":{"models":[
                {"id":"q@4bit","n_ctx":8192,"identifier":"darkmux:coder"},
                {"id":"darkmux:q@8bit","n_ctx":8192,"identifier":"my-coder"},
                {"id":"q@4bit","n_ctx":8192},
                {"id":"q","n_ctx":8192,"identifier":"darkmux:coder"}]}}}"#,
        );
        let models = &r.profiles["p"].models;
        for (i, id) in [(0, "q@4bit"), (1, "q@8bit")] {
            let why = models[i].identifier_problem().unwrap_or_else(|| panic!("model {i}: refused"));
            for n in [&format!("`{id}`")[..], "variant", "Drop the identifier", &format!("`darkmux:{id}`")[..]] {
                assert!(why.contains(n), "model {i}: expected {n:?} in: {why}");
            }
        }
        assert_eq!(models[2].identifier_problem(), None);
        assert_eq!(models[3].identifier_problem(), None);
        let paths: Vec<String> = crate::config_enum::colliding_identifiers(&r).iter().map(|v| v.set_in.to_string()).collect();
        assert_eq!(paths, (0..2).map(|i| format!("profiles.json key `profiles.p.models[{i}].identifier`")).collect::<Vec<_>>());
    }
}
