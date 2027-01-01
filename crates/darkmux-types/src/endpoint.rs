//! Endpoints: where a model's requests go, and what darkmux does there. Everything that decides a URL,
//! dialect, host or credential source reads a `ModelEndpoint` through the methods here. Why: #2902.

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};

/// What darkmux does at an endpoint, never its location, owner or cost. Why: #2902.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// darkmux loads and unloads models with the backend's own tool, at the machine's configured backend
    /// address, never a per-endpoint `url`. Why: #2240.
    Managed(ManagedBackend),
    /// darkmux only sends requests; it knows the model it asked for and what the response reports.
    Unmanaged,
}

impl EndpointKind {
    pub fn is_managed(self) -> bool {
        matches!(self, EndpointKind::Managed(_))
    }

    /// Why: #3453.
    pub fn starts_servers(self) -> bool {
        match self {
            EndpointKind::Managed(backend) => backend.starts_servers(),
            EndpointKind::Unmanaged => false,
        }
    }

    pub fn default_dialect(self) -> Dialect {
        match self {
            EndpointKind::Managed(ManagedBackend::Lmstudio) => Dialect::ChatCompletionsMaxTokens,
            // Why: #3448.
            EndpointKind::Managed(ManagedBackend::Tensorfold) => Dialect::ChatCompletions,
            // Why: #3453.
            EndpointKind::Managed(ManagedBackend::Flint) => Dialect::ChatCompletions,
            EndpointKind::Unmanaged => Dialect::ChatCompletions,
        }
    }

    /// Only LM Studio is known to continue a trailing assistant message; elsewhere a prefill could restart
    /// the cut-off turn, so the note is sent instead. Why: #3833.
    pub fn default_assistant_prefill(self) -> AssistantPrefill {
        match self {
            EndpointKind::Managed(ManagedBackend::Lmstudio) => AssistantPrefill::Continues,
            EndpointKind::Managed(ManagedBackend::Tensorfold | ManagedBackend::Flint) | EndpointKind::Unmanaged => {
                AssistantPrefill::Restarts
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ManagedBackend {
    Lmstudio,
    /// Why: #3448: one model per `tensorfold-native serve` process, on the endpoint's `port`.
    Tensorfold,
    /// Why: #3453: one model per `rec-mlx serve flint` process, on the endpoint's `port`.
    Flint,
}

impl ManagedBackend {
    /// Whether darkmux loads a model by starting a server of its own; every `Managed(_)` decision that differs
    /// for such an engine asks this. Why: #3453.
    pub fn starts_servers(self) -> bool {
        match self {
            ManagedBackend::Lmstudio => false,
            ManagedBackend::Tensorfold | ManagedBackend::Flint => true,
        }
    }

    fn address_rule(self) -> &'static str {
        match self {
            ManagedBackend::Lmstudio => "darkmux sends to the machine's LM Studio at `lmstudio_url`",
            ManagedBackend::Tensorfold | ManagedBackend::Flint => "darkmux serves it on this machine at its `port`",
        }
    }

    pub(crate) fn display(self) -> &'static str {
        match self {
            ManagedBackend::Lmstudio => "LM Studio",
            ManagedBackend::Tensorfold => "Tensorfold",
            ManagedBackend::Flint => "Flint",
        }
    }
}

/// The request shape: both are OpenAI-compatible chat completions, assembled identically (contract 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Dialect {
    /// `max_completion_tokens`, optional `reasoning_effort`, no `temperature` (hosted reasoning models).
    /// The unmanaged default.
    ChatCompletions,
    /// `max_tokens` and `temperature`; never `reasoning_effort`. The managed (LM Studio) default.
    ChatCompletionsMaxTokens,
    /// Anthropic's native Messages API at `{url}/messages`, the one dialect with prompt caching. Why: #3162.
    Messages,
}

impl Dialect {
    pub fn cap_field(self) -> &'static str {
        match self {
            Dialect::ChatCompletions => "max_completion_tokens",
            Dialect::ChatCompletionsMaxTokens | Dialect::Messages => "max_tokens",
        }
    }

    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

/// Why: #2947.
fn quoted_tokens<T: crate::config_enum::ConfigEnum>() -> String {
    let q: Vec<String> = T::TOKENS.iter().map(|t| format!("\"{t}\"")).collect();
    match q.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

// Why: #2947: these stay `Lenient<T>`; `serde_spelling_matches_the_config_enum_token` pins the spellings.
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

/// Which machine served an unmanaged endpoint's runs, as far as darkmux can vouch. Declared, never inferred
/// from the address (one Mac can serve itself and another machine). Why: #3397.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Hardware {
    SubmittingMachine,
    Unknown,
}

crate::config_enum!(Hardware, "endpoint hardware", [
    SubmittingMachine = "submitting-machine" =>
        "this machine serves the endpoint, so a run's hardware figures are its own",
    Unknown = "unknown" =>
        "another machine serves it (a provider, or another Mac), so its hardware is not known",
]);

impl Hardware {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

/// What an endpoint does with a conversation that ends on an assistant message. Read leniently (contract 9).
/// Why: #3833.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AssistantPrefill {
    Continues,
    /// darkmux then sends the cut-off turn as a note.
    Restarts,
}

crate::config_enum!(AssistantPrefill, "endpoint assistant prefill", [
    Continues = "continues" =>
        "the endpoint continues a trailing assistant message, so a cut-off turn is handed back as one (LM Studio default)",
    Restarts = "restarts" =>
        "the endpoint opens a new turn after one, so a cut-off turn is sent as a `[darkmux-runtime]` note (default elsewhere)",
]);

impl AssistantPrefill {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

/// THE classification of which machine served an endpoint's runs. Why: #3397.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareBasis {
    Managed,
    Provider(&'static crate::provider::Provider),
    Declared(Hardware),
    Undeclared,
    Unusable,
    /// A host darkmux cannot read unambiguously: the declaration is never taken and preflight refuses it.
    /// Why: #3399.
    UnreadableHost,
}

impl HardwareBasis {
    pub fn hardware(self) -> Option<Hardware> {
        match self {
            HardwareBasis::Managed => Some(Hardware::SubmittingMachine),
            HardwareBasis::Provider(_) => Some(Hardware::Unknown),
            HardwareBasis::Declared(h) => Some(h),
            HardwareBasis::Undeclared | HardwareBasis::Unusable | HardwareBasis::UnreadableHost => None,
        }
    }
}

/// What a breach does; an unregistered value is refused at preflight. No action stops a run: that is
/// `darkmux mission abort`. Why: #2902.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BudgetPolicy {
    Off,
    Warn,
    /// Calls pause until the budget has room again, then resume; no work is lost.
    Wait,
}

crate::config_enum!(BudgetPolicy, "budget policy", [
    Off = "off" => "nothing is counted",
    Warn = "warn" => "a breach is surfaced and the work keeps going (the default once a budget is set)",
    Wait = "wait" => "calls pause until the budget has room again, then resume; the run is never stopped",
]);

impl BudgetPolicy {
    pub fn counts(self) -> bool {
        !matches!(self, BudgetPolicy::Off)
    }
}

/// Usage limits for one endpoint, managed or not. `concurrent_calls` is refused on a managed endpoint,
/// whose parallelism the scheduler owns. Why: #3035.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UsageLimits {
    /// Tokens one dispatch may spend here; `0` is no cap. Why: #3035.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_dispatch: Option<u64>,
    /// Calls in flight at once within one darkmux process; absent is one, `0` is unbounded. Why: #3035.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrent_calls: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<UsageWindow>,
    /// Absent: `warn` once a budget is set. `wait` needs a `window`. Why: #2902.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Lenient<BudgetPolicy>>,
    /// Unset: only the at-limit warning fires; darkmux never picks a threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_at: Option<f64>,
    /// The longest a `wait` may hold one call (`"30m"`); a later window fails at once. `0` is no bound.
    /// Why: #3160.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// A usage budget over a rolling period (no calendar reset), in tokens, calls, or both.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UsageWindow {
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

/// The one width rule: declared `concurrent_calls` (`0` is unbounded), else one. Why: #3035.
pub fn concurrent_width(declared: Option<u32>) -> usize {
    declared.map_or(1, |n| crate::config_access::jobs_at_once(n as usize))
}

impl UsageWindow {
    /// A window with neither `tokens` nor `calls` is no budget.
    pub fn is_set(&self) -> bool {
        self.tokens.is_some() || self.calls.is_some()
    }

    pub fn period_secs(&self) -> Option<u64> {
        self.period.as_deref().and_then(period_secs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBudget {
    pub period_secs: u64,
    pub tokens: Option<u64>,
    pub calls: Option<u64>,
}

impl UsageLimits {
    /// One `darkmux doctor` line; empty when no limit is set.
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

    pub fn has_budget(&self) -> bool {
        self.window.as_ref().is_some_and(UsageWindow::is_set) || self.dispatch_cap().is_some()
    }

    pub fn dispatch_cap(&self) -> Option<u64> {
        self.tokens_per_dispatch.filter(|n| *n > 0)
    }

    /// Why: #3160.
    pub fn max_wait_secs(&self) -> Option<u64> {
        self.max_wait.as_deref().and_then(period_secs).filter(|s| *s > 0)
    }

    fn validate_warn_at(&self) -> Result<(), String> {
        match self.warn_at {
            Some(f) if !(f.is_finite() && f > 0.0 && f < 1.0) => {
                Err(format!("limits.warn_at must be a fraction between 0 and 1 (e.g. 0.8), got {f}"))
            }
            _ => Ok(()),
        }
    }

    fn validate_max_wait(&self) -> Result<(), String> {
        let Some(m) = self.max_wait.as_deref() else { return Ok(()) };
        // `0` in any unit is no bound, never "instantly".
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

    pub fn window_budget(&self) -> Option<WindowBudget> {
        let w = self.window.as_ref().filter(|w| w.is_set())?;
        Some(WindowBudget { period_secs: w.period_secs()?, tokens: w.tokens, calls: w.calls })
    }

    /// Absent: `warn` when a budget is set, `off` otherwise. An unregistered value is an error naming it.
    pub fn resolved_policy(&self) -> Result<BudgetPolicy, String> {
        match &self.policy {
            Some(Lenient::Known(p)) => Ok(*p),
            Some(Lenient::Unrecognized(raw)) => Err(raw.as_str().map(str::to_string).unwrap_or_else(|| raw.to_string())),
            None if self.has_budget() => Ok(BudgetPolicy::Warn),
            None => Ok(BudgetPolicy::Off),
        }
    }

    /// `wait` needs a rolling window: a dispatch's own spend never expires.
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

    pub fn validate(&self) -> Result<(), String> {
        if let Some(Lenient::Known(p)) = &self.policy {
            self.validate_policy_has_a_budget(*p)?;
        }
        if let Some(w) = &self.window {
            // A zero budget would be an eternal wait, so it is refused; under `off` the number is inert.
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

fn is_period(p: &str) -> bool {
    period_secs(p).is_some()
}

/// A value read leniently: the known shape, or what was written. Consumers refuse an unknown value by
/// name (contract 7). Why: #2902.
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
    pub fn known(&self) -> Result<&T, String> {
        match self {
            Lenient::Known(v) => Ok(v),
            Lenient::Unrecognized(raw) => Err(raw.to_string()),
        }
    }
}

/// How a profile model's endpoint was written. Runtime-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EndpointSource {
    #[default]
    Inline,
    Named(String),
    /// No `endpoints` entry defines it: every consumer refuses it rather than guessing.
    Unresolved(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ModelEndpoint {
    /// Base URL of an unmanaged server, up to `/chat/completions`. An endpoint declares `url` or `managed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    /// Where the credential lives (a Keychain item or env-var name, never the secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<EndpointAuth>,
    /// Sent verbatim as `reasoning_effort` (chat-completions); raises the hosted single-shot cap default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed: Option<Lenient<ManagedBackend>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<Lenient<Dialect>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Lenient<UsageLimits>>,
    /// Why: #3397 (read leniently, contract 9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<Lenient<Hardware>>,
    /// Why: #3833 (read leniently, contract 9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_prefill: Option<Lenient<AssistantPrefill>>,
    /// Required on a Tensorfold or Flint endpoint, refused elsewhere. Why: #3448, #3453.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip)]
    pub source: EndpointSource,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointError(pub String);

impl std::fmt::Display for EndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EndpointError {}

impl ModelEndpoint {
    pub fn managed_lmstudio() -> Self {
        ModelEndpoint { managed: Some(ManagedBackend::Lmstudio.into()), ..Default::default() }
    }

    pub fn reference(id: impl Into<String>) -> Self {
        ModelEndpoint { source: EndpointSource::Unresolved(id.into()), ..Default::default() }
    }

    pub fn named_id(&self) -> Option<&str> {
        match &self.source {
            EndpointSource::Named(id) | EndpointSource::Unresolved(id) => Some(id),
            EndpointSource::Inline => None,
        }
    }

    /// This endpoint as a command prints it: no credential from its URL, nor the value of a key darkmux does
    /// not know. Never written back. Why: #3726.
    pub fn shown(&self) -> Self {
        fn hidden(extras: &serde_json::Map<String, serde_json::Value>) -> serde_json::Map<String, serde_json::Value> {
            extras.keys().map(|k| (k.clone(), crate::url_authority::REDACTED.into())).collect()
        }
        ModelEndpoint {
            url: self.shown_url(),
            auth: self.auth.as_ref().map(|a| EndpointAuth { extras: hidden(&a.extras), ..a.clone() }),
            extras: hidden(&self.extras),
            ..self.clone()
        }
    }

    fn shown_url(&self) -> Option<String> {
        self.url.as_deref().map(crate::url_authority::redact_url)
    }

    /// The key this endpoint's calls claim a seat under: its id, else its URL. The one derivation. Why: #3035.
    pub fn seat_key(&self) -> String {
        self.named_id()
            .map(str::to_string)
            .or_else(|| self.shown_url())
            .unwrap_or_else(|| "(unnamed endpoint)".to_string())
    }

    /// The `<your-...>` slot a shipped sample's `url` still holds: refused at use, never at preflight. Why: #4010.
    pub fn unfilled_slot(&self) -> Option<&str> {
        let url = self.url.as_deref().filter(|_| self.managed.is_none())?;
        let rest = url.split_once("://")?.1;
        let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        authority.split(['.', ':', '@']).find(|part| is_slot(part)).or_else(|| slot_in(path))
    }

    /// Whether darkmux only sends requests here, answered for an unfilled sample too. Why: #4010.
    pub fn is_served_elsewhere(&self) -> bool {
        self.unfilled_slot().is_some() || self.kind() == Ok(EndpointKind::Unmanaged)
    }

    /// THE classification. An unresolved reference is an error: a dangling id read as managed would send
    /// the request to LM Studio unannounced.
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
        if let Some(slot) = self.unfilled_slot() {
            return Err(EndpointError(format!(
                "darkmux: this endpoint's `url` still has the sample's `{slot}` in it. Fill it in, or delete the \
                 endpoint and the profiles that name it, in profiles.json. (#4010)"
            )));
        }
        self.port_applies(kind)?;
        // A managed endpoint's address and request shape are the backend's; declaring others is refused.
        // Why: #2902.
        if let EndpointKind::Managed(backend) = kind {
            self.managed_fields_apply(backend)?;
        }
        Ok(kind)
    }

    /// Why: #2902.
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
                self.shown_url().unwrap_or_default()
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

    /// Why: #3448, #3453.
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

    /// Declared, else `messages` for an Anthropic host (#3173), else the kind's default.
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

    /// Declared, else the kind's default. Refused on a `messages` endpoint, which never sends a trailing
    /// assistant message. Why: #3833.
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

    /// The same unregistered-value rule as the registry preflight, for an endpoint written inline (a mission
    /// step's `config.endpoint`). Why: #3833, contract 9.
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

    /// An undeclared dialect on a provider host that defaults `messages` (Anthropic: only it caches) speaks it;
    /// the host is matched through `crate::provider`. Why: #3173.
    fn speaks_messages_by_host(&self) -> bool {
        self.dialect.is_none() && self.provider().is_some_and(|p| p.default_dialect == Some(Dialect::Messages))
    }

    /// Why: #3397.
    pub fn provider(&self) -> Option<&'static crate::provider::Provider> {
        match self.kind() {
            Ok(EndpointKind::Unmanaged) => self.url.as_deref().and_then(|u| readable_host(u).ok()),
            _ => None,
        }
        .and_then(|h| crate::provider::provider_of_host(&h))
    }

    /// Why: #3399.
    pub fn host_problem(&self) -> Option<String> {
        match self.kind() {
            Ok(EndpointKind::Unmanaged) => readable_host(self.url.as_deref().unwrap_or_default()).err(),
            _ => None,
        }
    }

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

    /// The `Authorization` value for the user name and password in this endpoint's URL, which [`Self::chat_url`]
    /// leaves out: a URL goes on a command line and in errors. Why: #3793.
    pub fn url_basic_auth(&self) -> Option<String> {
        let url = self.url.as_deref().filter(|_| self.kind() == Ok(EndpointKind::Unmanaged))?;
        basic_auth_apart(url).1
    }

    /// THE chat-completions URL builder. Why: #3162.
    pub fn chat_url(&self) -> Result<String, EndpointError> {
        match self.kind()? {
            EndpointKind::Managed(ManagedBackend::Lmstudio) => {
                Ok(lmstudio_chat_url(&crate::config_access::lmstudio_url()))
            }
            // Why: #3448, #3453: `kind()` guarantees a nonzero `port`, and darkmux binds the server to loopback.
            EndpointKind::Managed(ManagedBackend::Tensorfold | ManagedBackend::Flint) => {
                Ok(lmstudio_chat_url(&format!("http://127.0.0.1:{}", self.port.unwrap_or_default())))
            }
            EndpointKind::Unmanaged => {
                let url = without_userinfo(self.url.as_deref().unwrap_or_default());
                let base = url.trim_end_matches('/');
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

    pub fn limits_summary(&self) -> String {
        match &self.limits {
            None => String::new(),
            Some(Lenient::Known(l)) => l.summary(),
            Some(Lenient::Unrecognized(_)) => "(unreadable)".to_string(),
        }
    }

    /// Why: #2902.
    pub fn known_limits(&self) -> Option<&UsageLimits> {
        self.limits.as_ref().and_then(|l| l.known().ok())
    }

    /// The host of an unmanaged URL, never the path (an Azure deployment name) or credentials.
    pub fn host(&self) -> Option<String> {
        match self.kind() {
            Ok(EndpointKind::Unmanaged) => self.url.as_deref().and_then(url_host),
            _ => None,
        }
    }

    /// A declared field the resolved dialect never sends is refused, not dropped. Why: #3162.
    fn fields_the_dialect_sends(&self, dialect: Dialect) -> Result<(), String> {
        let effort_unsent = matches!(dialect, Dialect::ChatCompletionsMaxTokens | Dialect::Messages);
        // Why: #3173.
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

    /// Coherence as written, with no I/O (credential presence is doctor's live check).
    pub fn validate(&self) -> Result<(), String> {
        if self.unfilled_slot().is_some() {
            return Ok(());
        }
        self.validate_filled()
    }

    fn validate_filled(&self) -> Result<(), String> {
        let kind = self.kind().map_err(|e| e.0)?;
        let dialect = self.resolved_dialect().map_err(|e| e.0)?;
        if let Some(u) = &self.url {
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                return Err(format!("endpoint.url must start with http:// or https:// (got {:?})", crate::url_authority::redact_url(u)));
            }
        }
        if self.api_version.is_some() && kind.is_managed() {
            return Err("`api_version` applies to an unmanaged endpoint's URL; a managed endpoint never sends it".to_string());
        }
        self.fields_the_dialect_sends(dialect)?;
        self.auth_names_a_credential()?;
        self.declarations_apply()
    }

    /// Why: #1312.
    fn auth_names_a_credential(&self) -> Result<(), String> {
        let blank = |s: &Option<String>| s.as_deref().unwrap_or("").is_empty();
        match &self.auth {
            Some(auth) if auth.auth_type.is_some() && blank(&auth.keychain) && blank(&auth.key_env) => {
                Err("endpoint.auth.type is set but no credential source is declared: set \
                     endpoint.auth.keychain (a macOS Keychain item name) or endpoint.auth.key_env \
                     (the NAME of an env var holding the key)"
                    .to_string())
            }
            _ => Ok(()),
        }
    }

    fn declarations_apply(&self) -> Result<(), String> {
        self.resolved_assistant_prefill().map_err(|e| e.0)?;
        self.hardware_applies()?;
        self.validate_limits()
    }

    /// Why: #3397.
    fn hardware_applies(&self) -> Result<(), String> {
        self.misplaced_hardware().map_or(Ok(()), Err)
    }

    /// Why: #3397.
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

    /// THE rule that `limits.concurrent_calls` is for an unmanaged endpoint; preflight, doctor and the runtime
    /// gate all ask here. Why: #3035.
    pub fn concurrent_calls_allowed(&self) -> Result<(), String> {
        let declared = self.known_limits().is_some_and(|l| l.concurrent_calls.is_some());
        if declared && self.kind().is_ok_and(EndpointKind::is_managed) {
            return Err(CONCURRENT_CALLS_ON_MANAGED.to_string());
        }
        Ok(())
    }

    /// Why: #3035.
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

/// The `/v1` root of an LM Studio base URL; a trailing `/` and `/v1` are both tolerated.
pub fn lmstudio_v1_base(base: &str) -> String {
    let base = base.trim_end_matches('/').trim_end_matches("/v1");
    format!("{base}/v1")
}

/// The managed arm of `ModelEndpoint::chat_url`, for callers handed an explicit base.
pub fn lmstudio_chat_url(base: &str) -> String {
    format!("{}/chat/completions", lmstudio_v1_base(base))
}

pub fn url_port(url: &str) -> Option<u16> {
    let (scheme, _) = url.split_once("://")?;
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

fn scheme_port(scheme: &str) -> Option<u16> {
    match scheme.to_ascii_lowercase().as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// Stores the copied key whole and on no command line: the prompt of `security … -w` keeps 128 characters, and
/// some API keys are longer. Why: #3793.
pub fn store_key_command(item: &str) -> String {
    format!(r#"printf 'add-generic-password -U -a "%s" -s {item} -w "%s"\n' "$USER" "$(pbpaste)" | security -i"#)
}

/// `scheme://`, the user name and password, and what follows their `@`; `None` for a URL without them.
fn split_userinfo(url: &str) -> Option<(&str, &str, &str)> {
    let start = url.find("://")? + 3;
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |at| start + at);
    let at = start + url[start..end].rfind('@')?;
    Some((&url[..start], &url[start..at], &url[at + 1..]))
}

/// The URL to send to, and the `Authorization` value its user name and password make.
pub fn basic_auth_apart(url: &str) -> (String, Option<String>) {
    let value = split_userinfo(url).map(|(_, userinfo, _)| darkmux_trajectory::auth_key::basic_auth(userinfo));
    (without_userinfo(url), value)
}

fn without_userinfo(url: &str) -> String {
    split_userinfo(url).map_or_else(|| url.to_string(), |(scheme, _, rest)| format!("{scheme}{rest}"))
}

/// The authority of `url` without userinfo (`https://tok@h:1/p` gives `h:1`).
pub fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    // Why: #3079: the authority ends at the first `/`, `?` or `#`; userinfo is before its last `@`.
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    is_hostport(hostport).then(|| hostport.to_string())
}

fn slot_in(path: &str) -> Option<&str> {
    path.match_indices('<').find_map(|(at, _)| {
        let end = at + path[at..].find('>')? + 1;
        Some(&path[at..end]).filter(|part| is_slot(part))
    })
}

fn is_slot(part: &str) -> bool {
    part.strip_prefix('<')
        .and_then(|p| p.strip_suffix('>'))
        .is_some_and(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

/// Why: #3399.
const IDN_FULL_STOPS: [char; 3] = ['\u{3002}', '\u{FF0E}', '\u{FF61}'];

/// The host of an unmanaged `url` as every client reads it, or why it is ambiguous (fails closed, never
/// naming userinfo). Why: #3399, #3079.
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

/// `localhost`, `127.0.0.0/8`, `0.0.0.0`, `[::]` and IPv6 loopback in any spelling.
pub fn host_means_this_machine(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return v6.parse::<std::net::Ipv6Addr>().is_ok_and(|a| a.is_loopback() || a.is_unspecified());
    }
    host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_loopback() || a.is_unspecified())
}

/// Judged by the host the transport dials; anything a client might read differently fails closed.
/// Why: #316, #3079.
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

/// THE data-boundary predicate: only a managed model, or the loopback `default_engine`, stays on this
/// machine; everything else fails closed. Why: #316.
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

/// Why: #3035.
const CONCURRENT_CALLS_ON_MANAGED: &str = "`limits.concurrent_calls` is for an endpoint darkmux does not \
     manage: on a managed endpoint darkmux's scheduler owns parallelism (residency and the backend's parallel \
     slots), so it is not yours to set. Remove it; the spend limits (`tokens_per_dispatch`, `window`, `policy`, \
     `warn_at`) do apply here";

/// Where an endpoint's secret lives (a Keychain item name or env-var name); never the secret itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EndpointAuth {
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<EndpointAuthType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain: Option<String>,
    /// Why: #1312: when set and present, used verbatim and the Keychain is never read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EndpointAuthType {
    ApiKey,
    Bearer,
}

impl EndpointAuthType {
    pub fn header_name(self) -> &'static str {
        match self {
            EndpointAuthType::ApiKey => "api-key",
            EndpointAuthType::Bearer => "Authorization",
        }
    }
}

/// THE credential precedence: a present declared env var, then the Keychain item. Names only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource<'a> {
    NoHeader,
    Env(&'a str),
    Keychain(&'a str),
    Missing { key_env: Option<&'a str> },
}

impl EndpointAuth {
    /// Reads the declared variable's presence only.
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

/// Why: #2902.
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

/// A string names an `endpoints` entry by id; an inline object is refused, naming the rewrite. Why: #2902.
pub(crate) mod endpoint_field {
    use super::*;

    pub fn serialize<S: Serializer>(v: &Option<ModelEndpoint>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            None => s.serialize_none(),
            Some(ep) => match ep.named_id() {
                Some(id) => s.serialize_some(id),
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

    /// Why: #3726.
    #[test]
    fn what_is_shown_of_an_endpoint_holds_no_credential() {
        let ep: ModelEndpoint = serde_json::from_value(serde_json::json!({
            "url": "https://kain:s3cret@h/v1?key=s3cret", "api_version": "2024-10-21", "api_key": "s3cret",
            "auth": {"type": "bearer", "key_env": "MY_KEY", "value": "s3cret"}
        }))
        .unwrap();
        let shown = serde_json::to_string(&ep.shown()).unwrap();
        assert!(!shown.contains("s3cret"), "{shown}");
        for kept in ["@h/v1?key=", "2024-10-21", "api_key", "MY_KEY", "bearer"] {
            assert!(shown.contains(kept), "{kept}: {shown}");
        }
        assert!(!ep.seat_key().contains("s3cret"));

        let bad = ModelEndpoint { url: Some("ftp://kain:s3cret@h/v1".into()), ..Default::default() };
        assert!(!bad.validate().unwrap_err().contains("s3cret"));
        let both = ModelEndpoint { url: Some("http://kain:s3cret@h/v1".into()), ..ModelEndpoint::managed_lmstudio() };
        let err = both.validate().unwrap_err();
        assert!(!err.contains("s3cret") && err.contains("@h/v1"), "{err}");
    }

    /// Why: #2947.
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

    /// Why: #3035.
    #[test]
    fn concurrent_width_is_one_unless_declared_and_zero_is_unbounded() {
        assert_eq!(concurrent_width(None), 1);
        assert_eq!(concurrent_width(Some(3)), 3);
        assert_eq!(concurrent_width(Some(0)), usize::MAX);
    }

    /// Why: #3035.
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

    /// Why: #2902.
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

    /// Why: #2902.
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

    /// Why: #3173.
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

    /// Why: #3162.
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

    /// Why: #3793.
    #[test]
    fn a_urls_user_name_and_password_leave_it_for_the_auth_header() {
        let ep = |url: &str| ModelEndpoint { url: Some(url.into()), ..Default::default() };
        for (url, chat, basic) in [
            ("http://kain:p%21@127.0.0.1:8080/v1/", "http://127.0.0.1:8080/v1/chat/completions", Some("Basic a2FpbjpwIQ==")),
            ("https://tok@h.example", "https://h.example/chat/completions", Some("Basic dG9rOg==")),
            ("https://a@b:p@h.example/v1", "https://h.example/v1/chat/completions", Some("Basic YUBiOnA=")),
            ("https://h.example/m@latest/v1", "https://h.example/m@latest/v1/chat/completions", None),
            ("https://h.example/v1", "https://h.example/v1/chat/completions", None),
        ] {
            assert_eq!(ep(url).validate(), Ok(()), "{url}");
            assert_eq!((ep(url).chat_url().unwrap().as_str(), ep(url).url_basic_auth().as_deref()), (chat, basic), "{url}");
        }
        let managed = ModelEndpoint { url: Some("http://kain:pw@h/v1".into()), ..ModelEndpoint::managed_lmstudio() };
        assert_eq!(managed.url_basic_auth(), None, "a managed endpoint's `url` is never sent to");
    }

    #[test]
    fn host_is_the_authority_without_userinfo_and_none_when_managed() {
        let ep = ModelEndpoint { url: Some("https://tok@proxy.example:8443/v1/x".into()), ..Default::default() };
        assert_eq!(ep.host().as_deref(), Some("proxy.example:8443"));
        assert_eq!(ModelEndpoint::managed_lmstudio().host(), None);
        assert_eq!(url_host("no-scheme.example/v1"), None);
    }

    /// Why: #3079.
    #[test]
    fn a_url_names_this_machine_only_by_the_host_the_transport_dials() {
        for url in ["http://127.0.0.1:8080/v1", "http://localhost:8080/v1", "http://LOCALHOST/v1", "http://[::1]:8080/v1", "http://127.9.9.9/v1"] {
            assert!(url_names_this_machine(url), "{url}");
        }
        // Why: #316.
        for url in [
            "http://example.invalid?@127.0.0.1:9/v1",
            "http://example.invalid#@127.0.0.1:9/v1",
            "http://127.0.0.1@evil.example/v1",
            "http://localhost.evil.example/v1",
            "http://evil.example/127.0.0.1/v1",
            // The runtime's `url` crate reads `\` as `/`.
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

    /// Why: #3079.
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

    /// Why: #2902.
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
        // Under `off` the number is inert, so it is not refused.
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

    /// Why: #2902.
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

    /// Why: #2902.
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

    /// Why: #2902.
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

    #[test]
    fn a_suggested_id_counts_past_every_id_in_use() {
        let doc = serde_json::json!({
            "profiles": {"p": {"models": [{"id": "a", "endpoint": {"url": "https://api.x.ai/v1"}}]}},
            "endpoints": {"api.x.ai": {}, "api.x.ai-2": {}, "api.x.ai-3": {}}
        });
        assert_eq!(crate::ProfileRegistry::inline_endpoint_rewrites(&doc)[0].suggested_id, "api.x.ai-4");
    }

    fn ep(json: &str) -> ModelEndpoint {
        serde_json::from_str(json).unwrap()
    }

    /// Why: #3035.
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

    /// Why: #3035.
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

    /// Why: #3160.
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

    /// Why: #3397.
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

    /// Why: #3397.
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

    /// Why: #3833.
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

    /// Why: #3833.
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

    /// Why: #3397.
    #[test]
    fn hardware_on_a_managed_endpoint_or_a_listed_host_is_refused() {
        let ep = |json: &str| -> ModelEndpoint { serde_json::from_str(json).unwrap() };
        let managed = ep(r#"{"managed":"lmstudio","hardware":"unknown"}"#).validate().unwrap_err();
        assert!(managed.contains("managed") && managed.contains("hardware"), "{managed}");
        let listed = ep(r#"{"url":"https://api.openai.com/v1","hardware":"submitting-machine"}"#).validate().unwrap_err();
        assert!(listed.contains("OpenAI API") && listed.contains("unknown"), "{listed}");
        assert_eq!(ep(r#"{"url":"http://studio.local:8080/v1","hardware":"unknown"}"#).validate(), Ok(()));
    }

    /// Why: #3399.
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

    /// Why: #4010.
    #[test]
    fn an_unfilled_sample_url_refuses_only_the_work_that_uses_it() {
        let ep = |url: &str| ModelEndpoint { url: Some(url.into()), ..Default::default() };
        for url in [
            "https://<your-resource>.cognitiveservices.azure.com/openai/deployments/<your-deployment>",
            "https://real.cognitiveservices.azure.com/openai/deployments/<your-deployment>",
            "https://real.cognitiveservices.azure.com/openai/deployments/prod-<your-deployment>-2",
        ] {
            let sample = ep(url);
            assert_eq!(sample.host_problem(), None, "{url}: no preflight refusal");
            assert_eq!(sample.validate(), Ok(()), "{url}: no warning on every load");
            assert_eq!(sample.hardware_basis(), HardwareBasis::Unusable, "{url}: vouches for no machine");
            for err in [sample.kind().unwrap_err(), sample.chat_url().unwrap_err()] {
                assert!(err.0.contains("`<your-") && err.0.contains("Fill it in"), "{url}: {err}");
            }
        }
        for url in ["https://a>b<c.example/v1", "https://<.example/v1", "https://tok<x@api%2eanthropic.com/v1"] {
            assert!(ep(url).host_problem().is_some(), "{url}: not a placeholder, so still refused outright");
        }
        assert!(ep("https://studio.local/v1").kind().is_ok());
    }

    /// Why: #3448.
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

    /// Why: #3448.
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

    /// Why: #3448.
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

    /// Why: #3448.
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

    /// Why: #3453.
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

    /// Why: #3453.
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

    /// Why: #3448.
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

    /// Why: #3453: rec holds a single-instance lock.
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

    /// Why: #3453.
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

    /// Why: #3652.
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

    /// Why: #3652.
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
        // An opt-out identifier outside the namespace is matched with its key, and a hosted model loads nothing.
        let invalid = crate::config_enum::shared_darkmux_identifiers(&r);
        let found: Vec<(String, &str)> = invalid.iter().map(|v| (v.set_in.to_string(), v.problem.as_str())).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].0.contains("profiles.b.models[0].identifier"), "{found:?}");
        assert!(found[0].1.contains("`darkmux:coder`") && found[0].1.contains("profiles.a.models[0]"), "{found:?}");
        assert!(found[1].0.contains("profiles.b.models[1].identifier"), "{found:?}");
        assert!(found[1].1.contains("`darkmux:y`") && found[1].1.contains("profiles.a.models[1]"), "{found:?}");
    }

    /// Why: #3652.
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
