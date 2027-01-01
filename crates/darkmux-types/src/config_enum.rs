//! Enum-typed settings: one declaration ([`config_enum!`]), one registry ([`ENUM_SETTINGS`]), and an unregistered
//! value refused by every entry point that could consume it, never resolved to a fallback. Why: #2947.

use crate::config::DarkmuxConfig;
use crate::config_access::Source;

/// An enum whose values are tokens in a setting. Implement it with [`config_enum!`], never by hand.
pub trait ConfigEnum: Copy + Eq + std::fmt::Debug + 'static {
    /// The Rust type name, so the unregistered-enum test can match a
    /// declaration in the schema source to its registry entry.
    const RUST_NAME: &'static str;
    const KIND: &'static str;
    const TABLE: &'static [(&'static str, &'static str)];
    const TOKENS: &'static [&'static str];
    /// Retired spellings, `(old token, new token)`: still refused, but the refusal names the new word.
    const RETIRED: &'static [(&'static str, &'static str)];

    fn token(self) -> &'static str;
    fn from_token(canonical: &str) -> Option<Self>;

    /// The operator-facing parse: trimmed and case-insensitive; `None` for anything not in [`Self::TABLE`].
    fn parse(raw: &str) -> Option<Self> {
        Self::from_token(&raw.trim().to_ascii_lowercase())
    }

    fn meaning(self) -> &'static str {
        let t = self.token();
        Self::TABLE.iter().find(|(k, _)| *k == t).map(|(_, m)| *m).unwrap_or("")
    }
}

/// Implement [`ConfigEnum`] for an existing fieldless enum. The generated `token` is an exhaustive `match`,
/// so a variant with no row, or a row naming no variant, is a compile error.
#[macro_export]
macro_rules! config_enum {
    ($ty:ident, $kind:literal, [ $( $variant:ident = $token:literal => $meaning:literal ),+ $(,)? ]) => {
        $crate::config_enum!($ty, $kind, [ $( $variant = $token => $meaning ),+ ], retired: []);
    };
    (
        $ty:ident, $kind:literal,
        [ $( $variant:ident = $token:literal => $meaning:literal ),+ $(,)? ],
        retired: [ $( $old:literal => $new:ident ),* $(,)? ]
    ) => {
        impl $ty {
            #[doc(hidden)]
            const fn __config_enum_token(self) -> &'static str {
                match self { $( $ty::$variant => $token ),+ }
            }
        }
        impl $crate::config_enum::ConfigEnum for $ty {
            const RUST_NAME: &'static str = stringify!($ty);
            const KIND: &'static str = $kind;
            const TABLE: &'static [(&'static str, &'static str)] = &[ $( ($token, $meaning) ),+ ];
            const TOKENS: &'static [&'static str] = &[ $( $token ),+ ];
            // A retired spelling names the variant it became, so a rename cannot point at a word that is not a value.
            const RETIRED: &'static [(&'static str, &'static str)] =
                &[ $( ($old, $ty::$new.__config_enum_token()) ),* ];
            fn token(self) -> &'static str {
                self.__config_enum_token()
            }
            fn from_token(canonical: &str) -> Option<Self> {
                match canonical { $( $token => Some($ty::$variant), )+ _ => None }
            }
        }
    };
}

/// An entry point that calls [`preflight`] with its own scope before minting a run, a session or a mission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Every dispatch, and the dispatch primitives radio, acp, missions, crawl, lab and the fleet runner route through.
    Dispatch,
    /// `darkmux mission launch` (and ACP panel launches, which call it).
    MissionLaunch,
    /// `darkmux lab run` and the lab verbs built on `lab::run::lab_run`
    /// (`loop`, `characterize`, `tune`).
    LabRun,
    /// Fleet work submission: the daemon's work-submission listener and the
    /// sending side, both of which build the identity provider.
    FleetSubmission,
    /// `darkmux serve`: refuses a config that fails the schema before it binds anything.
    Serve,
    /// `darkmux client serve`: refuses a config that fails the schema before it listens.
    ClientServe,
}

impl Scope {
    pub const ALL: [Scope; 6] = [
        Scope::Dispatch,
        Scope::MissionLaunch,
        Scope::LabRun,
        Scope::FleetSubmission,
        Scope::Serve,
        Scope::ClientServe,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Scope::Dispatch => "dispatch",
            Scope::MissionLaunch => "mission launch",
            Scope::LabRun => "lab run",
            Scope::FleetSubmission => "fleet work submission",
            Scope::Serve => "serve",
            Scope::ClientServe => "client serve",
        }
    }
}

/// How a registered setting's raw value(s) are read from the config.
#[derive(Clone, Copy)]
pub enum Read {
    /// One value: a scalar key, with the env tier above it when the entry
    /// has an env var.
    One(fn(&DarkmuxConfig) -> Option<&str>),
    /// One value per list item, as `(concrete path, raw value)`; absent means the item does not constrain it.
    Each(fn(&DarkmuxConfig) -> Vec<(String, String)>),
}

/// What an absent setting resolves to.
#[derive(Clone, Copy)]
enum Shipped {
    /// A per-item setting: absent means "no constraint".
    None,
    /// The same token on every machine.
    Fixed(&'static str),
    /// (#3112) This machine's answer (`runtime.sandbox`: the platform's default sandbox).
    Host(fn() -> &'static str),
}

/// One enum-typed setting. Built only through [`EnumSetting::of`] / [`EnumSetting::each`].
#[derive(Clone, Copy)]
pub struct EnumSetting {
    /// The dotted `config.json` key (for a per-item setting, the pattern,
    /// e.g. `hooks.rules[].match.level`).
    pub key: &'static str,
    pub env: Option<&'static str>,
    pub rust_name: &'static str,
    pub kind: &'static str,
    pub values: &'static [(&'static str, &'static str)],
    pub retired: &'static [(&'static str, &'static str)],
    /// The value an absent setting resolves to; read it through [`EnumSetting::shipped`].
    shipped: Shipped,
    /// The entry points that could consume this setting, and so refuse a bad value even for a run that would not read it.
    /// Empty only with a `no_scope_reason`.
    pub scopes: &'static [Scope],
    /// Why no entry point preflights this setting, when `scopes` is empty.
    pub no_scope_reason: Option<&'static str>,
    pub read: Read,
}

impl EnumSetting {
    pub const fn of<T: ConfigEnum>(
        key: &'static str,
        env: Option<&'static str>,
        shipped: &'static str,
        scopes: &'static [Scope],
        read: fn(&DarkmuxConfig) -> Option<&str>,
    ) -> Self {
        EnumSetting {
            key,
            env,
            rust_name: T::RUST_NAME,
            kind: T::KIND,
            values: T::TABLE,
            retired: T::RETIRED,
            shipped: Shipped::Fixed(shipped),
            scopes,
            no_scope_reason: None,
            read: Read::One(read),
        }
    }

    pub const fn each<T: ConfigEnum>(
        key: &'static str,
        scopes: &'static [Scope],
        read: fn(&DarkmuxConfig) -> Vec<(String, String)>,
    ) -> Self {
        EnumSetting {
            key,
            env: None,
            rust_name: T::RUST_NAME,
            kind: T::KIND,
            values: T::TABLE,
            retired: T::RETIRED,
            shipped: Shipped::None,
            scopes,
            no_scope_reason: None,
            read: Read::Each(read),
        }
    }

    /// (#3112) A scalar setting whose absent value is this machine's answer rather than one fixed token.
    pub const fn of_host<T: ConfigEnum>(
        key: &'static str,
        env: Option<&'static str>,
        host_default: fn() -> &'static str,
        scopes: &'static [Scope],
        read: fn(&DarkmuxConfig) -> Option<&str>,
    ) -> Self {
        let mut setting = Self::of::<T>(key, env, "", scopes, read);
        setting.shipped = Shipped::Host(host_default);
        setting
    }

    pub fn shipped(&self) -> Option<&'static str> {
        match self.shipped {
            Shipped::None => None,
            Shipped::Fixed(t) => Some(t),
            Shipped::Host(f) => Some(f()),
        }
    }

    pub fn shipped_by_host(&self) -> bool {
        matches!(self.shipped, Shipped::Host(_))
    }

    pub const fn with_no_scope_reason(mut self, reason: &'static str) -> Self {
        self.no_scope_reason = Some(reason);
        self
    }

    pub fn is_per_item(&self) -> bool {
        matches!(self.read, Read::Each(_))
    }

    /// The canonical token for `raw` (trimmed, case-insensitive), as `darkmux config set` stores it; `None` for a retired spelling.
    pub fn canonical(&self, raw: &str) -> Option<&'static str> {
        let lower = raw.trim().to_ascii_lowercase();
        self.values.iter().map(|(t, _)| *t).find(|t| *t == lower)
    }

    pub fn renamed(&self, raw: &str) -> Option<&'static str> {
        let lower = raw.trim().to_ascii_lowercase();
        self.retired.iter().find(|(old, _)| *old == lower).map(|(_, new)| *new)
    }

    pub fn tokens_joined(&self) -> String {
        self.values.iter().map(|(t, _)| *t).collect::<Vec<_>>().join(", ")
    }

    /// One line per value: `  <token>  <meaning>`, the shipped one marked,
    /// then one line per retired spelling.
    pub fn values_help(&self, indent: &str) -> String {
        let width = self.values.iter().map(|(t, _)| t.len()).max().unwrap_or(0);
        let shipped = self.shipped();
        let default = if self.shipped_by_host() { " (default on this machine)" } else { " (default)" };
        let mut lines: Vec<String> = self
            .values
            .iter()
            .map(|(t, m)| {
                let mark = if Some(*t) == shipped { default } else { "" };
                format!("{indent}{t:<width$}  {m}{mark}")
            })
            .collect();
        for (old, new) in self.retired {
            lines.push(format!("{indent}(`{old}` was renamed to `{new}` in 5.0 and is refused)"));
        }
        lines.join("\n")
    }

    /// The `docs/ENVIRONMENT.md` phrase its row must carry, exactly:
    /// ``Valid values: `a`, `b`, `c`.`` (the drift test).
    pub fn docs_phrase(&self) -> String {
        let list = self.values.iter().map(|(t, _)| format!("`{t}`")).collect::<Vec<_>>().join(", ");
        format!("Valid values: {list}.")
    }

    fn bad(&self, raw: &str, set_in: SetIn) -> BadEnumValue {
        BadEnumValue {
            key: self.key,
            kind: self.kind,
            raw: raw.to_string(),
            renamed_to: self.renamed(raw),
            set_in,
            values: self.values,
        }
    }
}

/// Where a bad value was set. Always one of the two operator-written
/// tiers: the built-in tier is a registered token by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetIn {
    Env(&'static str),
    /// The concrete `config.json` path (for a per-item setting, with its
    /// index: `hooks.rules[2].match.level`).
    Config(String),
    /// (#2902 step 5) A path in the profile registry (`profiles.json`),
    /// e.g. `endpoints.azure.limits.policy`: a per-endpoint enum.
    Profiles(String),
}

impl std::fmt::Display for SetIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetIn::Env(var) => write!(f, "env var {var}"),
            SetIn::Config(key) => write!(f, "config.json key `{key}`"),
            SetIn::Profiles(path) => write!(f, "profiles.json key `{path}`"),
        }
    }
}

/// An unregistered value in an enum-typed setting; its `Display` is the whole operator message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadEnumValue {
    pub key: &'static str,
    pub kind: &'static str,
    pub raw: String,
    pub renamed_to: Option<&'static str>,
    pub set_in: SetIn,
    pub values: &'static [(&'static str, &'static str)],
}

impl BadEnumValue {
    /// The one-line summary (no value list), for a doctor row's message.
    pub fn summary(&self) -> String {
        let base = format!("`{}` (from {}) is not a valid {} for `{}`", self.raw, self.set_in, self.kind, self.key);
        match self.renamed_to {
            Some(new) => format!("{base}: `{}` was renamed to `{new}` in 5.0", self.raw.trim().to_ascii_lowercase()),
            None => base,
        }
    }

    pub fn fix(&self) -> String {
        let tokens = match self.renamed_to {
            Some(new) => new.to_string(),
            None => format!("<{}>", self.values.iter().map(|(t, _)| *t).collect::<Vec<_>>().join("|")),
        };
        match &self.set_in {
            SetIn::Env(var) => format!("export {var}={tokens}, or unset {var} to use config.json"),
            // A per-item path (`hooks.rules[2]...`) has no `config set` form:
            // hook rules are set as a whole.
            SetIn::Config(path) if path.contains('[') => {
                format!("edit `{path}` in ~/.darkmux/config.json to {tokens}")
            }
            SetIn::Config(key) => format!("darkmux config set {key} {tokens}"),
            SetIn::Profiles(path) => format!("edit `{path}` in profiles.json to {tokens}"),
        }
    }

    pub fn valid_line(&self) -> String {
        let list = self.values.iter().map(|(t, m)| format!("{t} ({m})")).collect::<Vec<_>>().join("; ");
        format!("valid: {list}")
    }
}

impl std::fmt::Display for BadEnumValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}. {}. Fix: {}", self.summary(), self.valid_line(), self.fix())
    }
}

impl std::error::Error for BadEnumValue {}

/// Resolve one scalar setting: `env > config.json > shipped`; a blank value at either tier is unset.
/// Panics on a per-item setting: validate those with [`bad_in`].
pub fn resolve_in(
    setting: &EnumSetting,
    cfg: &DarkmuxConfig,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(&'static str, Source), BadEnumValue> {
    let Read::One(read) = setting.read else {
        panic!("`{}` is a per-item enum setting; resolve_in is for scalar settings (#2947)", setting.key)
    };
    if let Some(var) = setting.env {
        if let Some(raw) = env(var).filter(|s| !s.trim().is_empty()) {
            return setting.canonical(&raw).map(|t| (t, Source::Env)).ok_or_else(|| setting.bad(&raw, SetIn::Env(var)));
        }
    }
    if let Some(raw) = read(cfg).filter(|s| !s.trim().is_empty()) {
        return setting
            .canonical(raw)
            .map(|t| (t, Source::Config))
            .ok_or_else(|| setting.bad(raw, SetIn::Config(setting.key.to_string())));
    }
    Ok((setting.shipped().expect("a scalar setting has a shipped value"), Source::BuiltIn))
}

/// Every bad value of one setting, scalar or per-item. The general
/// validator: [`preflight`], [`bad_values`] and `darkmux doctor` use it.
pub fn bad_in(setting: &EnumSetting, cfg: &DarkmuxConfig, env: impl Fn(&str) -> Option<String>) -> Vec<BadEnumValue> {
    match setting.read {
        Read::One(_) => resolve_in(setting, cfg, env).err().into_iter().collect(),
        Read::Each(read) => read(cfg)
            .into_iter()
            .filter(|(_, raw)| !raw.trim().is_empty() && setting.canonical(raw).is_none())
            .map(|(path, raw)| setting.bad(&raw, SetIn::Config(path)))
            .collect(),
    }
}

/// The bad `match.level` / `match.category` values in hook rules, which `HookSink::new` refuses. Why: #2947.
pub fn bad_hook_rule_values(rules: &[crate::config::HookRule]) -> Vec<BadEnumValue> {
    let cfg = DarkmuxConfig {
        hooks: Some(crate::config::HooksConfig { rules: Some(rules.to_vec()), ..Default::default() }),
        ..Default::default()
    };
    ENUM_SETTINGS
        .iter()
        .filter(|s| s.key.starts_with("hooks.rules[]."))
        .flat_map(|s| bad_in(s, &cfg, |_| None))
        .collect()
}

/// Every unregistered budget `policy` in a profile registry (`endpoints.<id>.limits.policy`). Why: #2902.
pub fn bad_endpoint_budget_policies(reg: &crate::ProfileRegistry) -> Vec<BadEnumValue> {
    use crate::endpoint::{BudgetPolicy, Lenient};
    fn raw_of(ep: &crate::ModelEndpoint) -> Option<String> {
        match ep.limits.as_ref()?.known().ok()?.policy.as_ref()? {
            Lenient::Known(_) => None,
            Lenient::Unrecognized(v) => Some(v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())),
        }
    }
    let bad = |raw: String, path: String| BadEnumValue {
        key: "endpoints.<id>.limits.policy",
        kind: BudgetPolicy::KIND,
        raw,
        renamed_to: None,
        set_in: SetIn::Profiles(path),
        values: BudgetPolicy::TABLE,
    };
    let mut out = Vec::new();
    for (id, ep) in &reg.endpoints {
        if let Some(raw) = raw_of(ep) {
            out.push(bad(raw, format!("endpoints.{id}.limits.policy")));
        }
    }
    out
}

/// Every unregistered `hardware` in a profile registry (`endpoints.<id>.hardware`). Why: #3397.
pub fn bad_endpoint_hardware(reg: &crate::ProfileRegistry) -> Vec<BadEnumValue> {
    use crate::endpoint::{Hardware, Lenient};
    let mut out = Vec::new();
    for (id, ep) in &reg.endpoints {
        if let Some(Lenient::Unrecognized(v)) = &ep.hardware {
            out.push(BadEnumValue {
                key: "endpoints.<id>.hardware",
                kind: Hardware::KIND,
                raw: v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()),
                renamed_to: None,
                set_in: SetIn::Profiles(format!("endpoints.{id}.hardware")),
                values: Hardware::TABLE,
            });
        }
    }
    out
}

/// Every unregistered `assistant_prefill` in a profile registry. Why: #3833.
pub fn bad_endpoint_assistant_prefill(reg: &crate::ProfileRegistry) -> Vec<BadEnumValue> {
    use crate::endpoint::{AssistantPrefill, Lenient};
    let mut out = Vec::new();
    for (id, ep) in &reg.endpoints {
        if let Some(Lenient::Unrecognized(v)) = &ep.assistant_prefill {
            out.push(BadEnumValue {
                key: "endpoints.<id>.assistant_prefill",
                kind: AssistantPrefill::KIND,
                raw: v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()),
                renamed_to: None,
                set_in: SetIn::Profiles(format!("endpoints.{id}.assistant_prefill")),
                values: AssistantPrefill::TABLE,
            });
        }
    }
    out
}

/// Every unmanaged endpoint whose host darkmux cannot read unambiguously, named by path, never by URL
/// (it may carry credentials). Why: #3399.
pub fn invalid_endpoint_hosts(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    reg.endpoints
        .iter()
        .filter_map(|(id, ep)| {
            ep.host_problem().map(|why| InvalidSetting {
                set_in: SetIn::Profiles(format!("endpoints.{id}.url")),
                problem: format!("darkmux cannot read its host unambiguously: {why}"),
                valid: "`https://<host>[:<port>]/<path>`, the host plain ASCII letters, digits, dots and hyphens (or \
                        an IP address), with no percent-encoding, backslash or whitespace"
                    .to_string(),
            })
        })
        .collect()
}

/// Every endpoint whose URL carries a credential, named by path, never by URL. Why: #3793.
pub fn credentials_in_endpoint_urls(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    reg.endpoints
        .iter()
        .filter_map(|(id, ep)| {
            ep.credential_in_url().map(|why| InvalidSetting {
                set_in: SetIn::Profiles(format!("endpoints.{id}.url")),
                problem: why.to_string(),
                valid: "the URL without it, and the key named in the endpoint's `\"auth\": {\"type\": \"bearer\", \
                        \"keychain\": \"<item>\"}` (or type `api-key`), stored with `security add-generic-password -U \
                        -a \"$USER\" -s <item> -w`"
                    .to_string(),
            })
        })
        .collect()
}

/// Every `hardware` declared where darkmux already knows the answer. Why: #3397.
pub fn misplaced_endpoint_hardware(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    reg.endpoints
        .iter()
        .filter_map(|(id, ep)| {
            ep.misplaced_hardware().map(|why| InvalidSetting {
                set_in: SetIn::Profiles(format!("endpoints.{id}.hardware")),
                problem: why,
                valid: "`hardware` only on a `url` endpoint whose host the provider registry does not list".to_string(),
            })
        })
        .collect()
}

/// Every profile model whose `engine_args` cannot be used as written. Why: #3448.
pub fn invalid_engine_args(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    let mut out = Vec::new();
    for (pname, profile) in &reg.profiles {
        for (i, m) in profile.models.iter().enumerate() {
            if let Some(why) = m.engine_args_problem() {
                out.push(InvalidSetting {
                    set_in: SetIn::Profiles(format!("profiles.{pname}.models[{i}].engine_args")),
                    problem: why,
                    valid: "flags of `tensorfold-native serve` other than `--port`, `--host`, `--context`, `--name`, \
                            `--alias`, `--api-key` and `--api-key-file` (or an abbreviation of one), on a model whose \
                            endpoint is `\"managed\": \"tensorfold\"`; or flags of \
                            rec's `rec-mlx serve flint` other than `--model-dir`, `--manifest`, `--context-limit`, \
                            `--port` and `--api-key-file`, on a model whose endpoint is `\"managed\": \"flint\"`"
                        .to_string(),
                });
            }
        }
    }
    out
}

/// Every explicit `identifier` that collides with LM Studio's own name for a load, or is set on a variant id.
pub fn colliding_identifiers(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    let mut out = Vec::new();
    for (pname, profile) in &reg.profiles {
        for (i, m) in profile.models.iter().enumerate() {
            if let Some(why) = m.identifier_problem() {
                out.push(InvalidSetting {
                    set_in: SetIn::Profiles(format!("profiles.{pname}.models[{i}].identifier")),
                    problem: why,
                    valid: "no `identifier` on a variant id; elsewhere a `darkmux:`-prefixed identifier, one \
                            distinct from the model key, or no `identifier`"
                        .to_string(),
                });
            }
        }
    }
    out
}

/// Every `darkmux:` identifier a model with a different id already loads under (the #1135 ghost).
pub fn shared_darkmux_identifiers(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    let mut first: std::collections::BTreeMap<String, (String, &str)> = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for (pname, profile) in &reg.profiles {
        for (i, m) in profile.models.iter().enumerate() {
            let Some((identifier, key)) = m.darkmux_load_name() else { continue };
            let at = format!("profiles.{pname}.models[{i}]");
            match first.get(&identifier) {
                Some((other_at, other_key)) if *other_key != key => {
                    out.push(shared_identifier(&at, &identifier, other_at, other_key));
                }
                Some(_) => {}
                None => {
                    first.insert(identifier, (at, key));
                }
            }
        }
    }
    out
}

fn shared_identifier(at: &str, identifier: &str, other_at: &str, other_key: &str) -> InvalidSetting {
    InvalidSetting {
        set_in: SetIn::Profiles(format!("{at}.identifier")),
        problem: format!(
            "this model loads under `{identifier}`, which `{other_at}` (model `{other_key}`) also loads under, so \
             each would read the other's load as its own and a dispatch could be answered by the wrong model"
        ),
        valid: "one `darkmux:` identifier per model id: give this model its own `identifier`, or none (darkmux then \
                loads under `darkmux:<id>`)"
            .to_string(),
    }
}

/// The utility binding on a server darkmux starts: utility jobs do not start servers. Why: #3448, #3453.
pub fn utility_on_engine_server(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    use crate::endpoint::EndpointKind;
    let Some(Ok(EndpointKind::Managed(backend))) = reg.utility_endpoint().map(|ep| ep.kind()) else { return Vec::new() };
    if !backend.starts_servers() {
        return Vec::new();
    }
    vec![InvalidSetting {
        set_in: SetIn::Profiles("internal.utility.endpoint".to_string()),
        problem: format!(
            "the utility model is bound to a `{}` endpoint, and darkmux's utility jobs do not start engine servers (#3448)",
            backend.token()
        ),
        valid: "a utility model on LM Studio (no `endpoint`) or on an endpoint darkmux only sends to (a `url`)".to_string(),
    }]
}

/// Every `"managed": "flint"` endpoint after the first: rec holds a single-instance lock. Why: #3453.
pub fn extra_flint_endpoints(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    use crate::endpoint::{EndpointKind, ManagedBackend};
    // `endpoints` is a BTreeMap, so "the first" is the same on every read.
    let mut flint = reg.endpoints.iter().filter(|(_, ep)| ep.kind() == Ok(EndpointKind::Managed(ManagedBackend::Flint)));
    let Some((first, _)) = flint.next() else { return Vec::new() };
    flint
        .map(|(id, _)| InvalidSetting {
            set_in: SetIn::Profiles(format!("endpoints.{id}.managed")),
            problem: format!(
                "a second `flint` endpoint: `endpoints.{first}` already declares one, and rec runs one Flint server per \
                 machine (it holds a single-instance lock) (#3453)"
            ),
            valid: "one `\"managed\": \"flint\"` endpoint per profiles.json; every profile that runs Flint names it".to_string(),
        })
        .collect()
}

/// A port something other than darkmux's engine servers listens on here, and whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortOwner {
    pub port: u16,
    pub owner: String,
}

/// The ports LM Studio and darkmux's own daemon listen on here, as resolved now.
pub fn machine_port_owners() -> Vec<PortOwner> {
    let mut owners = Vec::new();
    let lms = crate::config_access::lmstudio_url();
    if crate::endpoint::url_names_this_machine(&lms) {
        if let Some(port) = crate::endpoint::url_port(&lms) {
            owners.push(PortOwner { port, owner: "LM Studio's (`lmstudio_url`)".to_string() });
        }
    }
    let serve = crate::config_access::serve_port();
    owners.push(PortOwner { port: serve, owner: "darkmux's daemon's (`serve.port`)".to_string() });
    if let Some(rec) = crate::daemon_record::live().filter(|r| r.port != serve) {
        owners.push(PortOwner { port: rec.port, owner: format!("the running darkmux daemon's (pid {})", rec.pid) });
    }
    owners
}

/// Every port darkmux's own services and LM Studio listen on here, sorted, once each: what a sandbox on the host
/// is refused even before they listen.
pub fn darkmux_service_ports() -> Vec<u16> {
    let owned = machine_port_owners().into_iter().map(|o| o.port);
    let started = [crate::config_access::fleet_listener_port(), crate::config_access::CLIENT_SERVE_PORT];
    let mut ports: Vec<u16> = owned.chain(started).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Every engine endpoint whose `port` something else already uses: two servers cannot share a port.
pub fn engine_port_collisions(reg: &crate::ProfileRegistry, owners: &[PortOwner]) -> Vec<InvalidSetting> {
    use crate::endpoint::EndpointKind;
    let mut seen: Vec<(u16, &str)> = Vec::new();
    let mut out = Vec::new();
    for (id, ep) in &reg.endpoints {
        let Ok(EndpointKind::Managed(backend)) = ep.kind() else { continue };
        let Some(port) = ep.port.filter(|_| backend.starts_servers()) else { continue };
        let other = seen
            .iter()
            .find(|(p, _)| *p == port)
            .map(|(_, first)| format!("`endpoints.{first}`'s"))
            .or_else(|| owners.iter().find(|o| o.port == port).map(|o| o.owner.clone()));
        if let Some(other) = other {
            out.push(InvalidSetting {
                set_in: SetIn::Profiles(format!("endpoints.{id}.port")),
                problem: format!("port {port} is already {other}, and two servers cannot listen on one port"),
                valid: "a `port` no other engine endpoint, LM Studio or darkmux's daemon on this machine uses".to_string(),
            });
        }
        seen.push((port, id));
    }
    out
}

/// (#2902 step 5) The valid shape of an endpoint's `limits`, for a refusal.
pub const LIMITS_SHAPE: &str = "`limits`: {\"window\": {\"period\": \"<n>m|<n>h|<n>d\", \"tokens\": <integer>, \
     \"calls\": <integer>}, \"policy\": \"off\"|\"warn\"|\"wait\", \"warn_at\": <a fraction between 0 and 1>, \
     \"max_wait\": \"<n>m|<n>h|<n>d\", \"tokens_per_dispatch\": <integer>, \"concurrent_calls\": <integer>}";

/// Every endpoint `limits` that cannot be used as written; an unreadable budget must never silently count nothing.
/// Why: #2902.
pub fn invalid_endpoint_limits(reg: &crate::ProfileRegistry) -> Vec<InvalidSetting> {
    use crate::endpoint::Lenient;
    fn problem(ep: &crate::ModelEndpoint) -> Option<String> {
        match ep.limits.as_ref()? {
            Lenient::Unrecognized(raw) => Some(match serde_json::from_value::<crate::UsageLimits>(raw.clone()) {
                Err(e) => format!("`limits` could not be read ({e})"),
                Ok(_) => "`limits` could not be read".to_string(),
            }),
            Lenient::Known(l) => {
                if l.resolved_policy().is_err() {
                    return None; // bad_endpoint_budget_policies names it
                }
                l.validate().err().or_else(|| ep.concurrent_calls_allowed().err())
            }
        }
    }
    let mut out = Vec::new();
    let mut push = |path: String, p: String| {
        out.push(InvalidSetting { set_in: SetIn::Profiles(path), problem: p, valid: LIMITS_SHAPE.to_string() })
    };
    for (id, ep) in &reg.endpoints {
        if let Some(p) = problem(ep) {
            push(format!("endpoints.{id}.limits"), p);
        }
    }
    out
}

/// Every bad value in the registry right now, through the live tiers, for doctor.
pub fn bad_values() -> Vec<BadEnumValue> {
    ENUM_SETTINGS.iter().flat_map(crate::config_access::enum_bad_values).collect()
}

/// Every bad value the scope consumes, all at once, so one run reports the whole problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightRefusal {
    pub scope: Scope,
    pub bad: Vec<BadEnumValue>,
    /// Settings that are not a bad enum value but cannot be used as written. Why: #2902.
    pub invalid: Vec<InvalidSetting>,
    /// User files the scope consumes that carry a key their schema does not
    /// know, or are not JSON (`crate::user_files`).
    pub files: Vec<crate::user_files::FileProblem>,
    /// `config.json` was fixed after this process read it: what to restart. Why: #3770.
    pub restart: Option<&'static str>,
}

impl PreflightRefusal {
    pub fn none(scope: Scope) -> Self {
        PreflightRefusal { scope, bad: Vec::new(), invalid: Vec::new(), files: Vec::new(), restart: None }
    }

    pub fn is_empty(&self) -> bool {
        self.bad.is_empty() && self.invalid.is_empty() && self.files.is_empty() && self.restart.is_none()
    }

    pub fn into_result(self) -> Result<(), PreflightRefusal> {
        if self.is_empty() { Ok(()) } else { Err(self) }
    }
}

/// A setting that cannot be used as written; its `Display` is the operator line. Why: #2902.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSetting {
    pub set_in: SetIn,
    /// What is wrong, e.g. the parser's own message.
    pub problem: String,
    /// The valid shape.
    pub valid: String,
}

impl std::fmt::Display for InvalidSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}. valid: {}", self.set_in, self.problem, self.valid)
    }
}

impl std::fmt::Display for PreflightRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}: refusing to start: bad config (#2947)", self.scope.label())?;
        let mut lines: Vec<String> = self
            .bad
            .iter()
            .map(|b| format!("  {}\n    {}\n    fix: {}", b.summary(), b.valid_line(), b.fix()))
            .collect();
        lines.extend(self.invalid.iter().map(|v| format!("  {}: {}\n    valid: {}", v.set_in, v.problem, v.valid)));
        lines.extend(self.files.iter().map(|p| format!("  {p}")));
        lines.extend(self.restart.map(|what| {
            format!("  config.json was not valid when this process started, and is now: restart {what} to use the fixed file (#3770)")
        }));
        write!(f, "{}", lines.join("\n"))
    }
}

impl std::error::Error for PreflightRefusal {}

static RESTART_WHAT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// A long-lived process names itself, so a refusal can say what to restart. Why: #3770.
pub fn name_this_process(what: &'static str) {
    let _ = RESTART_WHAT.set(what);
}

/// Only a file fixed since this process read it asks for a restart, never one merely changed. Why: #3770.
fn needs_restart(usable_at_load: bool, usable_now: bool) -> bool {
    !usable_at_load && usable_now
}

fn in_file(set_in: &SetIn) -> bool {
    matches!(set_in, SetIn::Config(_))
}

/// What `scope` refuses in the settings' values.
#[derive(Debug, Default, PartialEq, Eq)]
struct BadValues {
    bad: Vec<BadEnumValue>,
    invalid: Vec<InvalidSetting>,
}

impl BadValues {
    fn of(scope: Scope, cfg: &DarkmuxConfig) -> Self {
        let settings = ENUM_SETTINGS.iter().filter(|s| s.scopes.contains(&scope));
        let bad = settings.flat_map(|s| bad_in(s, cfg, crate::config_access::env_str)).collect();
        let memory = crate::config_access::sandbox_memory_problem_in(cfg);
        Self { bad, invalid: memory.into_iter().chain(crate::config_access::lmstudio_url_problem_in(cfg)).collect() }
    }

    /// Those set in the environment, which a restart alone does not change.
    fn outside_the_file(self) -> Self {
        Self {
            bad: self.bad.into_iter().filter(|b| !in_file(&b.set_in)).collect(),
            invalid: self.invalid.into_iter().filter(|i| !in_file(&i.set_in)).collect(),
        }
    }

    fn any_in_the_file(&self) -> bool {
        self.bad.iter().any(|b| in_file(&b.set_in)) || self.invalid.iter().any(|i| in_file(&i.set_in))
    }
}

/// The values `scope` refuses, and what to restart when the file they came from is fixed by `now`;
/// `still_refused` is the key and type gate's answer on that file.
fn value_refusals(
    scope: Scope,
    (cfg, passed): (&DarkmuxConfig, bool),
    still_refused: bool,
    now: impl FnOnce() -> (DarkmuxConfig, bool),
) -> (BadValues, Option<&'static str>) {
    let at_load = BadValues::of(scope, cfg);
    let usable_at_load = passed && !at_load.any_in_the_file();
    let usable_now = !still_refused
        && (usable_at_load || {
            let (cfg, passed) = now();
            passed && !BadValues::of(scope, &cfg).any_in_the_file()
        });
    if !needs_restart(usable_at_load, usable_now) {
        return (at_load, None);
    }
    (at_load.outside_the_file(), Some(RESTART_WHAT.get().copied().unwrap_or("this darkmux process")))
}

/// The preflight pass for one entry point. Not skippable by `--skip-preflight`: that flag skips a probe,
/// and bad config cannot be stale.
pub fn preflight(scope: Scope) -> Result<(), PreflightRefusal> {
    let files = crate::user_files::config_json_problems();
    let at_load = crate::config_access::config_json_at_load();
    let (BadValues { bad, mut invalid }, restart) =
        value_refusals(scope, at_load, !files.is_empty(), crate::config_access::config_json_now);
    invalid.extend(crate::numeric_env::bad_values());
    PreflightRefusal { scope, bad, invalid, files, restart }.into_result()
}

pub fn setting(key: &str) -> Option<&'static EnumSetting> {
    ENUM_SETTINGS.iter().find(|s| s.key == key)
}

/// The help block every help surface prints.
pub fn help_block() -> String {
    let mut out = String::from("Enum-valued settings (any other value is refused):\n");
    for s in ENUM_SETTINGS {
        let env = s.env.map(|e| format!(" (env {e})")).unwrap_or_default();
        let per_item = if s.is_per_item() { " (per item; absent = no constraint)" } else { "" };
        out.push_str(&format!("  {}{env}{per_item}\n{}\n", s.key, s.values_help("      ")));
    }
    out
}

fn read_detection_degeneracy_policy(c: &DarkmuxConfig) -> Option<&str> {
    c.runtime.as_ref()?.detection.as_ref()?.degeneracy.as_ref()?.policy.as_deref()
}
fn read_thermal_pause_at(c: &DarkmuxConfig) -> Option<&str> {
    c.runtime.as_ref()?.thermal.as_ref()?.pause_at.as_deref()
}
fn read_thermal_resume_at(c: &DarkmuxConfig) -> Option<&str> {
    c.runtime.as_ref()?.thermal.as_ref()?.resume_at.as_deref()
}
fn read_memory_pressure_gate(c: &DarkmuxConfig) -> Option<&str> {
    c.runtime.as_ref()?.memory.as_ref()?.pressure_gate.as_deref()
}
fn read_sandbox(c: &DarkmuxConfig) -> Option<&str> {
    c.runtime.as_ref()?.sandbox.as_deref()
}
fn read_clients_remote(c: &DarkmuxConfig) -> Option<&str> {
    c.clients.as_ref()?.remote.as_deref()
}
fn read_fleet_mode(c: &DarkmuxConfig) -> Option<&str> {
    c.fleet.as_ref()?.mode.as_deref()
}
fn read_fleet_identity_provider(c: &DarkmuxConfig) -> Option<&str> {
    c.fleet.as_ref()?.identity.as_ref()?.provider.as_deref()
}
fn read_fleet_busy_policy(c: &DarkmuxConfig) -> Option<&str> {
    c.fleet.as_ref()?.busy_policy.as_deref()
}
fn hook_match_values(c: &DarkmuxConfig, field: &str, get: fn(&crate::config::HookMatch) -> Option<&str>) -> Vec<(String, String)> {
    let rules = c.hooks.as_ref().and_then(|h| h.rules.as_ref());
    rules
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, r)| {
            let raw = r.r#match.as_ref().and_then(get)?;
            Some((format!("hooks.rules[{i}].match.{field}"), raw.to_string()))
        })
        .collect()
}
fn read_hook_match_levels(c: &DarkmuxConfig) -> Vec<(String, String)> {
    hook_match_values(c, "level", |m| m.level.as_deref())
}
fn read_hook_match_categories(c: &DarkmuxConfig) -> Vec<(String, String)> {
    hook_match_values(c, "category", |m| m.category.as_deref())
}

/// Why the hook-rule enums preflight no entry point: the hooks sink is
/// built by every process that writes flow records, and refuses there.
const HOOK_RULE_NO_SCOPE: &str = "it is checked where the hooks sink is built (every process that \
     writes flow records): a bad value refuses the WHOLE hooks sink, loudly, and the run continues \
     without it, the established rule for any bad hook rule (#2093)";

/// The thermal governor and the degeneracy detector ride every dispatch.
const DISPATCHING: &[Scope] = &[Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun];

/// The registry of enum-typed settings, in the order help and doctor print.
pub static ENUM_SETTINGS: &[EnumSetting] = &[
    EnumSetting::of::<crate::config::DetectionPolicy>(
        "runtime.detection.degeneracy.policy",
        Some("DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY"),
        "conclude",
        DISPATCHING,
        read_detection_degeneracy_policy,
    ),
    EnumSetting::of::<crate::config::ThermalState>(
        "runtime.thermal.pause_at",
        Some("DARKMUX_THERMAL_PAUSE_AT"),
        "serious",
        DISPATCHING,
        read_thermal_pause_at,
    ),
    EnumSetting::of::<crate::config::ThermalState>(
        "runtime.thermal.resume_at",
        Some("DARKMUX_THERMAL_RESUME_AT"),
        "fair",
        DISPATCHING,
        read_thermal_resume_at,
    ),
    // Read by every engine server start and LM Studio load a dispatch makes.
    EnumSetting::of::<crate::config::PressureGate>(
        "runtime.memory.pressure_gate",
        Some("DARKMUX_MEMORY_PRESSURE_GATE"),
        "warning",
        DISPATCHING,
        read_memory_pressure_gate,
    ),
    // Every entry point can start a sandbox. Why: #3112.
    EnumSetting::of_host::<crate::config::SandboxKind>(
        "runtime.sandbox",
        Some("DARKMUX_SANDBOX"),
        crate::config_access::sandbox_default,
        &Scope::ALL,
        read_sandbox,
    ),
    EnumSetting::of::<crate::config::FleetMode>(
        "fleet.mode",
        Some("DARKMUX_FLEET_MODE"),
        "standalone",
        &[],
        read_fleet_mode,
    )
    .with_no_scope_reason(
        "no entry point that starts work reads it: its only consumers are `darkmux doctor` and \
         the viewer-link rendering in `mission status`/`doctor` (`viewer_link_base`), which \
         prints the bad value and uses a direct link",
    ),
    EnumSetting::of::<crate::config::IdentityProvider>(
        "fleet.identity.provider",
        None,
        "tailscale",
        &[Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun, Scope::FleetSubmission, Scope::Serve],
        read_fleet_identity_provider,
    ),
    // Read by the fleet listener (which serve starts), and by every busy dispatch. Why: #2916, #3504.
    EnumSetting::of::<crate::config::BusyPolicy>(
        "fleet.busy_policy",
        Some("DARKMUX_FLEET_BUSY_POLICY"),
        "refuse",
        &[Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun, Scope::FleetSubmission, Scope::Serve],
        read_fleet_busy_policy,
    ),
    // Read by `client serve` at its start. Why: #3560.
    EnumSetting::of::<crate::config::ClientsRemote>(
        "clients.remote",
        Some("DARKMUX_CLIENTS_REMOTE"),
        "off",
        &[Scope::ClientServe],
        read_clients_remote,
    ),
    // Why: #2947.
    EnumSetting::each::<crate::config::HookLevel>("hooks.rules[].match.level", &[], read_hook_match_levels)
        .with_no_scope_reason(HOOK_RULE_NO_SCOPE),
    EnumSetting::each::<crate::config::HookCategory>("hooks.rules[].match.category", &[], read_hook_match_categories)
        .with_no_scope_reason(HOOK_RULE_NO_SCOPE),
];

/// A config carrying `raw` at `setting`'s location, built through JSON so it takes the lenient read.
/// For conformance tests in any crate that iterate [`ENUM_SETTINGS`].
#[cfg(any(test, feature = "test-support"))]
pub fn config_with_value(setting: &EnumSetting, raw: &str) -> DarkmuxConfig {
    fn nest(path: &str, leaf: serde_json::Value) -> serde_json::Value {
        path.rsplit('.').fold(leaf, |acc, seg| serde_json::json!({ (seg): acc }))
    }
    let root = match setting.key.split_once("[].") {
        Some((list, item)) => nest(list, serde_json::json!([nest(item, serde_json::json!(raw))])),
        None => nest(setting.key, serde_json::json!(raw)),
    };
    serde_json::from_value(root).expect("a string at an enum key always deserializes (lenient read)")
}

#[cfg(any(test, feature = "test-support"))]
pub fn config_path_of(setting: &EnumSetting) -> String {
    setting.key.replace("[].", "[0].")
}

#[cfg(test)]
mod tests {
    /// darkmux's own service ports, once each, sorted.
    #[test]
    fn darkmux_service_ports_name_every_listener_darkmux_starts() {
        let ports = super::darkmux_service_ports();
        for want in [crate::config_access::serve_port(), crate::config_access::fleet_listener_port(), crate::config_access::CLIENT_SERVE_PORT] {
            assert!(ports.contains(&want), "{want} missing from {ports:?}");
        }
        let lms = crate::config_access::lmstudio_url();
        if crate::endpoint::url_names_this_machine(&lms) {
            assert!(ports.contains(&crate::endpoint::url_port(&lms).unwrap()), "{ports:?}");
        }
        let mut sorted = ports.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ports, sorted);
    }


    /// Why: #3504.
    #[test]
    fn every_dispatching_entry_point_refuses_a_bad_value_a_submission_reads() {
        // A dispatch addressed to a peer submits work from any of them. Why: #3771.
        for key in ["fleet.busy_policy", "fleet.identity.provider"] {
            let setting = setting(key).unwrap();
            for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun, Scope::FleetSubmission, Scope::Serve] {
                assert!(setting.scopes.contains(&scope), "{key}: {scope:?}");
            }
        }
    }
    fn with_env_var(var: &str, value: &str, body: impl FnOnce()) {
        let prev = std::env::var(var).ok();
        unsafe { std::env::set_var(var, value) };
        body();
        match prev {
            Some(p) => unsafe { std::env::set_var(var, p) },
            None => unsafe { std::env::remove_var(var) },
        }
    }

    /// A set but unreadable numeric env var is refused by every preflight, never quoting the value. Why: #3655.
    #[test]
    #[serial_test::serial]
    fn a_set_but_unreadable_numeric_env_var_is_refused_by_every_preflight() {
        with_env_var("DARKMUX_RUNTIME_MAX_TOKENS", "50k", || {
            for scope in Scope::ALL {
                let refusal = preflight(scope).expect_err("an unreadable number is refused").to_string();
                assert!(refusal.contains("env var DARKMUX_RUNTIME_MAX_TOKENS"), "{scope:?}: {refusal}");
                assert!(refusal.contains("set to text"), "names what the value is: {refusal}");
                assert!(refusal.contains("an integer from 0 to 4294967295"), "names the accepted form: {refusal}");
                assert!(!refusal.contains("50k"), "never echoes the value: {refusal}");
            }
        });
        with_env_var("DARKMUX_SERVE_PORT", "70000", || {
            let refusal = preflight(Scope::Serve).expect_err("a port out of range is refused").to_string();
            assert!(refusal.contains("env var DARKMUX_SERVE_PORT: set to a number that is not an integer from 0 to 65535"), "{refusal}");
            assert!(!refusal.contains("70000"), "{refusal}");
        });
        with_env_var("DARKMUX_RUNTIME_MAX_TOKENS", " 50000 ", || {
            assert_eq!(preflight(Scope::Dispatch), Ok(()), "a readable value, padded, passes");
        });
        assert_eq!(preflight(Scope::Dispatch), Ok(()), "unset passes");
    }

    /// Why: #3770.
    #[test]
    fn only_a_file_fixed_since_load_needs_a_restart() {
        assert!(needs_restart(false, true), "bad at load, fixed now");
        assert!(!needs_restart(false, false), "still bad: today's refusal stands");
        assert!(!needs_restart(true, true), "a good file that changed is never refused");
        assert!(!needs_restart(true, false), "a good file gone bad is the file gate's to refuse");
    }

    fn pausing_at(state: &str) -> DarkmuxConfig {
        serde_json::from_value(serde_json::json!({ "runtime": { "thermal": { "pause_at": state } } })).unwrap()
    }

    /// Why: #3770.
    #[test]
    #[serial_test::serial]
    fn a_fixed_enum_value_asks_for_a_restart_instead_of_naming_the_old_one() {
        let bad = pausing_at("melting");
        let (kept, restart) = value_refusals(Scope::Dispatch, (&bad, true), false, || (pausing_at("critical"), true));
        assert_eq!((kept, restart.is_some()), (BadValues::default(), true));

        let (kept, restart) = value_refusals(Scope::Dispatch, (&bad, true), false, || (bad.clone(), true));
        assert_eq!((kept.bad.len(), restart), (1, None), "still bad: the value is named");
        let (kept, restart) = value_refusals(Scope::Dispatch, (&bad, true), false, || (DarkmuxConfig::default(), false));
        assert_eq!((kept.bad.len(), restart), (1, None), "now it does not parse");
        let (kept, restart) = value_refusals(Scope::Serve, (&bad, true), false, || panic!("this scope does not read the setting"));
        assert_eq!((kept, restart), (BadValues::default(), None));
    }

    /// Why: #3770.
    #[test]
    #[serial_test::serial]
    fn a_file_that_did_not_parse_at_load_asks_for_a_restart_once_it_does() {
        let defaults = DarkmuxConfig::default();
        assert!(value_refusals(Scope::Dispatch, (&defaults, false), false, || (pausing_at("critical"), true)).1.is_some());
        assert_eq!(value_refusals(Scope::Dispatch, (&defaults, false), false, || (DarkmuxConfig::default(), false)).1, None);
        let refused = value_refusals(Scope::Dispatch, (&defaults, false), true, || (DarkmuxConfig::default(), true));
        assert_eq!(refused, (BadValues::default(), None), "the key gate still refuses it, so its message stands alone");
        let good = value_refusals(Scope::Dispatch, (&defaults, true), false, || panic!("a usable file is not read again"));
        assert_eq!(good, (BadValues::default(), None));
    }

    /// Why: #3770.
    #[test]
    #[serial_test::serial]
    fn a_bad_env_value_outlives_the_fixed_file() {
        with_env_var("DARKMUX_THERMAL_PAUSE_AT", "melting", || {
            let (kept, restart) = value_refusals(Scope::Dispatch, (&DarkmuxConfig::default(), false), false, || (DarkmuxConfig::default(), true));
            assert!(matches!(kept.bad.as_slice(), [b] if b.set_in == SetIn::Env("DARKMUX_THERMAL_PAUSE_AT")), "{kept:?}");
            assert!(restart.is_some());
        });
    }

    /// Why: #3770.
    #[test]
    #[serial_test::serial]
    fn a_fixed_sandbox_memory_or_lmstudio_url_asks_for_a_restart_too() {
        for written in [serde_json::json!({ "sandbox": { "memory": "lots" } }), serde_json::json!({ "lmstudio_url": "localhost" })] {
            let bad: DarkmuxConfig = serde_json::from_value(written).unwrap();
            let (kept, restart) = value_refusals(Scope::Dispatch, (&bad, true), false, || (DarkmuxConfig::default(), true));
            assert_eq!((kept, restart.is_some()), (BadValues::default(), true));
            let (kept, restart) = value_refusals(Scope::Dispatch, (&bad, true), false, || (bad.clone(), true));
            assert_eq!((kept.invalid.len(), restart), (1, None), "still bad: the value is named");
        }
        with_env_var("DARKMUX_SANDBOX_MEMORY", "lots", || {
            let (kept, _) = value_refusals(Scope::Dispatch, (&DarkmuxConfig::default(), false), false, || (DarkmuxConfig::default(), true));
            assert_eq!(kept.invalid.len(), 1, "one set in the environment outlives the fixed file");
        });
    }

    /// Why: #3770.
    #[test]
    fn a_restart_refuses_on_its_own_and_names_what_to_restart() {
        let refusal = PreflightRefusal { restart: Some("`darkmux serve`"), ..PreflightRefusal::none(Scope::Dispatch) };
        let text = refusal.into_result().expect_err("refused").to_string();
        assert!(text.ends_with(
            "config.json was not valid when this process started, and is now: restart `darkmux serve` to use the fixed file (#3770)"
        ), "{text}");
    }

    /// `runtime.memory.pressure_gate` is registered, so a bad value never
    /// reaches the gate through an entry point that loads a model.
    #[test]
    #[serial_test::serial]
    fn a_bad_pressure_gate_is_refused_by_every_dispatching_preflight() {
        with_env_var("DARKMUX_MEMORY_PRESSURE_GATE", "sometimes", || {
            for scope in DISPATCHING {
                let refusal = preflight(*scope).expect_err("refused").to_string();
                assert!(refusal.contains("runtime.memory.pressure_gate"), "{scope:?}: {refusal}");
            }
        });
    }

    #[test]
    fn a_urls_port_is_the_one_it_names_else_its_schemes() {
        for (url, port) in [
            ("http://localhost:1234", Some(1234)),
            ("http://127.0.0.1:1234/v1", Some(1234)),
            ("http://[::1]:8080", Some(8080)),
            ("http://localhost", Some(80)),
            ("https://[::1]/v1", Some(443)),
            ("ftp://localhost", None),
            ("localhost:1234", None),
            ("http://bad host:1234", None),
            ("http://localhost:99999", None),
        ] {
            assert_eq!(crate::endpoint::url_port(url), port, "{url}");
        }
    }

    use super::*;
    use crate::config::{DetectionPolicy, FleetMode, HookCategory, HookLevel, IdentityProvider, ThermalState};

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn every_shipped_value_is_a_registered_token() {
        for s in ENUM_SETTINGS {
            match s.shipped() {
                Some(v) => assert!(
                    s.values.iter().any(|(t, _)| *t == v),
                    "{}: shipped value `{v}` is not one of its own values ({})",
                    s.key,
                    s.tokens_joined()
                ),
                None => assert!(s.is_per_item(), "{}: a scalar setting needs a shipped value", s.key),
            }
        }
    }

    #[test]
    fn every_value_has_a_meaning_and_a_canonical_token() {
        for s in ENUM_SETTINGS {
            for (t, m) in s.values {
                assert!(!m.trim().is_empty(), "{}: `{t}` has no meaning", s.key);
                assert_eq!(*t, t.trim().to_ascii_lowercase(), "{}: `{t}` is not canonical", s.key);
            }
            for (old, new) in s.retired {
                assert!(s.canonical(old).is_none(), "{}: retired `{old}` is still a value", s.key);
                assert!(s.canonical(new).is_some(), "{}: `{old}` renamed to non-value `{new}`", s.key);
            }
        }
    }

    #[test]
    fn every_entry_has_a_scope_or_says_why_not() {
        for s in ENUM_SETTINGS {
            assert!(
                !s.scopes.is_empty() || s.no_scope_reason.is_some(),
                "{}: no consuming scope and no stated reason",
                s.key
            );
            assert!(
                s.scopes.is_empty() || s.no_scope_reason.is_none(),
                "{}: has scopes AND a no-scope reason",
                s.key
            );
        }
    }

    #[test]
    fn keys_are_unique() {
        let mut keys: Vec<&str> = ENUM_SETTINGS.iter().map(|s| s.key).collect();
        keys.sort();
        let n = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), n, "duplicate registry key");
    }

    /// The config tier: a present value is valid in any case, a bad one is
    /// refused naming its concrete path, and absent / blank is not bad.
    #[test]
    fn bad_in_config_tier() {
        for s in ENUM_SETTINGS {
            let (first, _) = s.values[0];
            let good = config_with_value(s, &format!("  {}  ", first.to_ascii_uppercase()));
            assert!(bad_in(s, &good, no_env).is_empty(), "{}", s.key);
            if !s.is_per_item() {
                assert_eq!(resolve_in(s, &good, no_env), Ok((first, Source::Config)), "{}", s.key);
                assert_eq!(
                    resolve_in(s, &DarkmuxConfig::default(), no_env),
                    Ok((s.shipped().unwrap(), Source::BuiltIn))
                );
            }
            let bad = bad_in(s, &config_with_value(s, "definitely-not-a-value"), no_env);
            assert_eq!(bad.len(), 1, "{}: {bad:?}", s.key);
            assert_eq!(bad[0].set_in, SetIn::Config(config_path_of(s)));
            assert_eq!(bad[0].raw, "definitely-not-a-value");
            assert!(bad_in(s, &DarkmuxConfig::default(), no_env).is_empty());
            assert!(bad_in(s, &config_with_value(s, "   "), no_env).is_empty(), "{}: blank is unset", s.key);
        }
    }

    /// A bad env value is refused even when the config value is good: never skipped for the next tier.
    #[test]
    fn resolve_in_env_tier_refuses_rather_than_falling_through() {
        for s in ENUM_SETTINGS.iter().filter(|s| s.env.is_some()) {
            let var = s.env.unwrap();
            let good_cfg = config_with_value(s, s.values[0].0);
            let env_bad = |k: &str| (k == var).then(|| "nope".to_string());
            let err = resolve_in(s, &good_cfg, env_bad).unwrap_err();
            assert_eq!(err.set_in, SetIn::Env(var), "{}", s.key);
            let last = s.values[s.values.len() - 1].0;
            let env_good = |k: &str| (k == var).then(|| last.to_string());
            assert_eq!(resolve_in(s, &good_cfg, env_good), Ok((last, Source::Env)));
        }
    }

    /// The message carries all three things the rule names: the raw value,
    /// where it was set, and every valid value with its meaning.
    #[test]
    fn a_bad_value_message_names_value_source_and_valid_values() {
        for s in ENUM_SETTINGS {
            let err = bad_in(s, &config_with_value(s, "zzz-typo"), no_env).remove(0);
            let msg = err.to_string();
            assert!(msg.contains("`zzz-typo`"), "{msg}");
            assert!(msg.contains(&format!("config.json key `{}`", config_path_of(s))), "{msg}");
            for (t, m) in s.values {
                assert!(msg.contains(t) && msg.contains(m), "{}: `{t}` / its meaning missing: {msg}", s.key);
            }
        }
    }

    /// Every retired spelling is refused at both tiers, and the refusal names its replacement. Why: #2947.
    #[test]
    fn every_retired_spelling_is_refused_naming_its_replacement() {
        let mut exercised = 0;
        for s in ENUM_SETTINGS {
            for (old, new) in s.retired {
                let mut bads = bad_in(s, &config_with_value(s, &old.to_ascii_uppercase()), no_env);
                if let Some(var) = s.env {
                    let env = |k: &str| (k == var).then(|| old.to_string());
                    bads.extend(bad_in(s, &DarkmuxConfig::default(), env));
                }
                assert!(!bads.is_empty(), "{}: retired `{old}` accepted", s.key);
                for b in bads {
                    assert_eq!(b.renamed_to, Some(*new));
                    let msg = b.to_string();
                    assert!(msg.contains(&format!("`{old}` was renamed to `{new}` in 5.0")), "{msg}");
                    assert!(b.fix().contains(new), "{}", b.fix());
                }
                exercised += 1;
            }
        }
        assert!(exercised >= 2, "no retired spellings exercised");
    }

    /// The degeneracy policy's rename, stated as the operator decided it.
    #[test]
    fn the_detection_policy_vocabulary_names_the_action() {
        assert_eq!(DetectionPolicy::TOKENS, &["off", "record", "warn", "conclude"]);
        assert_eq!(DetectionPolicy::RETIRED, &[("enforce", "conclude"), ("observe", "record")]);
        assert_eq!(DetectionPolicy::default(), DetectionPolicy::Conclude);
        let s = setting("runtime.detection.degeneracy.policy").unwrap();
        assert_eq!(s.shipped(), Some("conclude"));
        assert!(DetectionPolicy::Conclude.measures() && DetectionPolicy::Conclude.acts() && !DetectionPolicy::Conclude.warns());
        assert!(DetectionPolicy::Warn.measures() && !DetectionPolicy::Warn.acts() && DetectionPolicy::Warn.warns());
        assert!(DetectionPolicy::Record.measures() && !DetectionPolicy::Record.acts() && !DetectionPolicy::Record.warns());
        assert!(!DetectionPolicy::Off.measures() && !DetectionPolicy::Off.acts() && !DetectionPolicy::Off.warns());
    }

    /// Help lists every value with its meaning, the shipped one, and each retired spelling. Why: #2947.
    #[test]
    fn help_lists_every_value_with_its_meaning_the_default_and_retired_spellings() {
        let block = help_block();
        for s in ENUM_SETTINGS {
            let help = s.values_help("    ");
            assert_eq!(help.lines().count(), s.values.len() + s.retired.len(), "{}: {help}", s.key);
            for (t, m) in s.values {
                let line = help
                    .lines()
                    .find(|l| l.trim_start().starts_with(&format!("{t} ")))
                    .unwrap_or_else(|| panic!("{}: no line for `{t}` in:\n{help}", s.key));
                assert!(line.starts_with("    ") && line.contains(m), "{}: `{line}`", s.key);
                let marked = line.ends_with(" (default)") || line.ends_with(" (default on this machine)");
                assert_eq!(marked, s.shipped() == Some(*t), "{}: `{line}`", s.key);
            }
            for (old, new) in s.retired {
                assert!(help.contains(&format!("`{old}` was renamed to `{new}`")), "{}: {help}", s.key);
            }
            assert!(block.contains(&s.values_help("      ")), "{}: missing from the help block", s.key);
        }
    }

    #[test]
    fn the_macro_round_trips_every_token() {
        fn check<T: ConfigEnum>() {
            assert_eq!(T::TABLE.len(), T::TOKENS.len());
            for t in T::TOKENS {
                let v = T::from_token(t).unwrap();
                assert_eq!(v.token(), *t);
                assert!(!v.meaning().is_empty());
                assert_eq!(T::parse(&format!(" {} ", t.to_ascii_uppercase())), Some(v));
            }
            assert_eq!(T::parse("not-a-token"), None);
        }
        check::<DetectionPolicy>();
        check::<ThermalState>();
        check::<FleetMode>();
        check::<IdentityProvider>();
        check::<HookLevel>();
        check::<HookCategory>();
        check::<crate::endpoint::ManagedBackend>();
        check::<crate::endpoint::Dialect>();
        check::<crate::endpoint::BudgetPolicy>();
    }

    /// Everything before the test module, so an enum or match arm in a test never counts.
    fn production(src: &str) -> &str {
        src.find("#[cfg(test)]\nmod tests").map_or(src, |i| &src[..i])
    }

    fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if p.is_dir() {
                if !matches!(name, "target" | ".git" | "node_modules" | "ui" | ".darkmux" | "tests") {
                    rs_files(&p, out);
                }
            } else if p.extension().is_some_and(|x| x == "rs") && !name.ends_with("_tests.rs") {
                out.push(p);
            }
        }
    }

    /// The name declared by an `enum` line of any visibility (`enum X`,
    /// `pub enum X`, `pub(crate) enum X`), or `None`.
    fn enum_decl(line: &str) -> Option<String> {
        let t = line.trim_start();
        let rest = ["pub enum ", "pub(crate) enum ", "pub(super) enum ", "enum "]
            .iter()
            .find_map(|p| t.strip_prefix(p))?;
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        (!name.is_empty()).then_some(name)
    }

    /// A `match` arm whose patterns are all string literals (`"hub" =>`,
    /// `"a" | "b" =>`): a hand-rolled token parse.
    fn is_literal_arm(t: &str) -> bool {
        t.starts_with('"') && t.contains("=>") && {
            let lhs = t.split("=>").next().unwrap_or("");
            lhs.split('|').all(|p| {
                let p = p.trim();
                p.len() >= 2 && p.starts_with('"') && p.ends_with('"')
            })
        }
    }

    /// The review probe shapes are recognized. Why: #2947.
    #[test]
    fn the_scan_recognizes_the_review_probe_shapes() {
        assert_eq!(enum_decl("pub enum ZzProbeBudgetPolicy { Off, Warn }").as_deref(), Some("ZzProbeBudgetPolicy"));
        assert_eq!(enum_decl("pub(crate) enum ZzProbeMode { A, B }").as_deref(), Some("ZzProbeMode"));
        assert_eq!(enum_decl("    enum Private {").as_deref(), Some("Private"));
        assert_eq!(enum_decl("/// an enum in prose"), None);
        assert!(is_literal_arm(r#""fast" => 1,"#));
        assert!(is_literal_arm(r#""a" | "b" => Some(true),"#));
        assert!(!is_literal_arm(r#""msg" + x => y"#.split(" + ").next().unwrap()), "no arrow, no arm");
        assert!(!is_literal_arm(r#"Some(x) => 1,"#));
    }

    /// Every enum in this crate, and every `config_enum!` in the workspace, is registered, and no accessor
    /// hand-rolls a token parse. Text scans: an `==` on a literal elsewhere is not seen. Why: #2947.
    #[test]
    fn every_enum_in_the_config_schema_is_registered() {
        /// Enums in darkmux-types that are not the value of one setting.
        const NOT_SETTINGS: &[(&str, &str)] = &[
            ("Shipped", "how an enum setting's absent value is found (fixed or this host's answer, #3112), never a setting"),
            ("HeaderValue", "a hook header's value shape (literal string or Keychain item), not a token set"),
            ("Kind", "what kind of fact a withheld `config.json` value is (`panel_audience`), never a setting"),
            ("Verdict", "whether a remote console viewer is shown a `config.json` path (`panel_audience`), never a setting"),
            ("RunIdKind", "how a run's identity is formed (`session_id`), never a setting"),
            ("Repo", "which mode a host git call runs in (`host_git`, #3457), never a setting"),
            ("TreeChange", "how a host-git test fixture leaves a file (`host_git::fixture`, test-support only), never a setting"),
            ("AttrPlace", "where a host-git test fixture plants attributes (`host_git::fixture`, test-support only), never a setting"),
            ("ServerState", "what an engine server's record says about its process now (`engine_record`, #3448), never a setting"),
            ("ClientCapability", "what the client API can do, as `whoami` lists it (`client_capability`, #3494), a wire value, never a setting"),
            ("ClientCode", "why the client API refused a request or a work item failed (`client_code`, #3468), a wire value, never a setting"),
            ("Takes", "what one of rec's `rec-mlx serve flint` flags takes (`engine_args`, #3453), a fact about rec, never a setting"),
            ("SessionKind", "a session's kind within its run (`session_id`), never a setting"),
            ("SessionScope", "what a step kind declares about its sessions (`session_id`), never a setting"),
            ("WireKind", "a session kind's tag in the session id wire grammar (`session_id`), never a setting"),
            ("ClientAddrSource", "where a client on this machine found the daemon's address (`config_access`), runtime-only provenance, never a setting"),
            ("FixedKind", "a session kind whose wire fields have a fixed count (`session_id`), never a setting"),
            ("EndpointKind", "derived from `managed` + `url`, never written"),
            ("HardwareBasis", "derived from `managed`, the url's host and `hardware` (#3397), never written"),
            ("EngineChoice", "what `default_engine` resolved to; its values are an open set checked against profiles.json (`default_engine`), not a token list"),
            ("Lenient", "the lenient-read wrapper itself"),
            ("BuildKind", "whether the running binary is a release or a dev build (`build_info`), baked in at build time, never a setting"),
            ("DeclaredFleetMode", "`FleetMode` as a card, presence beat or record states it, with `Unknown` for a newer value; never a setting"),
            ("EndpointSource", "runtime-only provenance, never serialized"),
            ("CredentialSource", "runtime-only resolution result, never serialized"),
            (
                "EndpointAuthType",
                "profiles.json `auth.type`, strictly deserialized: an unknown value fails the \
                 registry load loudly, never a fallback",
            ),
            (
                "Capability",
                "profiles.json capability names, strictly deserialized (an unknown one fails the load)",
            ),
            (
                "CompactionStrategy",
                "profiles.json `compaction.strategy`, strictly deserialized (an unknown one fails the load)",
            ),
            ("QuarantinedEntryKind", "a registry-load diagnostic, never written"),
            ("GitdirPointerKind", "a workspace probe result, never written"),
            ("Scope", "`paths::Scope` / `config_enum::Scope`: code-side enums, not setting values"),
            ("ResolveScope", "a path-resolution mode chosen by code, not a setting"),
            ("Source", "provenance of a resolved value, not a setting"),
            ("Read", "how the registry reads a value, not a setting"),
            ("SetIn", "where a bad value was set, not a setting"),
            ("Number", "the number type a numeric env var parses as (`numeric_env`), never a setting"),
            ("UserFileKind", "which kind of user file the unknown-key gate checked, not a setting"),
            ("Issue", "what the user-file key gate found at one key, not a setting"),
            ("Problem", "what the unknown-key gate found wrong with a file, not a setting"),
            ("Others", "how a schema treats keys it does not name, internal to the gate"),
            ("Depth", "how strictly the user-file gate judges a value, internal to the gate"),
            ("Reach", "which files a user-file check reaches (doctor vs preflight), not a setting"),
            ("Repeat", "what a key written twice in a user file costs its load, not a setting"),
            ("LeftoverPolicy", "whether a retired env var still set is refused or only warned about, fixed per retired setting, not a setting"),
            ("LeftoverValue", "how a retired config key's leftover value is judged, fixed per retired setting, not a setting"),
            ("OldDefault", "a value a retired config key held by default, matched by the leftover check, not a setting"),
        ];
        const PROFILE_ENUMS: &[&str] = &["ManagedBackend", "Dialect", "BudgetPolicy", "Hardware", "AssistantPrefill"];
        const LITERAL_ARMS_ALLOWED: &[(&str, &str)] = &[(
            "parse_bool_token",
            "the one boolean-token vocabulary (1/true/yes/on, 0/false/no/off), not an enum setting",
        )];

        let crate_src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rs_files(&crate_src, &mut files);
        assert!(files.len() >= 10, "the darkmux-types scan found {} files", files.len());
        let registered = |n: &str| ENUM_SETTINGS.iter().any(|s| s.rust_name == n) || PROFILE_ENUMS.contains(&n);

        let mut declared = Vec::new();
        for f in &files {
            let src = std::fs::read_to_string(f).unwrap();
            for line in production(&src).lines() {
                if let Some(name) = enum_decl(line) {
                    declared.push((f.file_name().unwrap().to_string_lossy().to_string(), name));
                }
            }
        }
        assert!(declared.len() >= 15, "the scan found too few enums ({declared:?})");
        for (file, name) in &declared {
            assert!(
                registered(name) || NOT_SETTINGS.iter().any(|(n, _)| n == name),
                "`{name}` ({file}) is an enum in the config crate but is not in \
                 config_enum::ENUM_SETTINGS. Implement ConfigEnum with config_enum! and register it, \
                 or add it to NOT_SETTINGS with the reason it is not a setting value (#2947)"
            );
        }

        let root = crate_src.join("../../..");
        let mut all = Vec::new();
        for d in ["src", "crates", "runtime/src"] {
            rs_files(&root.join(d), &mut all);
        }
        assert!(all.len() >= 100, "the workspace scan found only {} files", all.len());
        let mut invocations = 0;
        for f in &all {
            let src = std::fs::read_to_string(f).unwrap();
            for line in production(&src).lines() {
                let t = line.trim_start();
                let Some(rest) = t.strip_prefix("crate::config_enum!(").or_else(|| t.strip_prefix("darkmux_types::config_enum!(")) else {
                    continue;
                };
                let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                invocations += 1;
                assert!(registered(&name), "`{name}` ({}) implements ConfigEnum but no registry entry uses it (#2947)", f.display());
            }
        }
        assert!(invocations >= 8, "found only {invocations} config_enum! invocations");

        let mut literal_arms_seen = 0;
        for file in ["config_access.rs", "config.rs"] {
            let src = std::fs::read_to_string(crate_src.join(file)).unwrap();
            let mut current_fn = String::new();
            let mut in_macro = false;
            for line in production(&src).lines() {
                let t = line.trim_start();
                if let Some(rest) = t.strip_prefix("pub fn ").or_else(|| t.strip_prefix("fn ")) {
                    current_fn = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                }
                if t.starts_with("crate::config_enum!(") {
                    in_macro = true;
                }
                if in_macro {
                    if t.starts_with("]);") {
                        in_macro = false;
                    }
                    continue;
                }
                let literal_arm = is_literal_arm(t);
                if literal_arm {
                    literal_arms_seen += 1;
                    assert!(
                        LITERAL_ARMS_ALLOWED.iter().any(|(f, _)| *f == current_fn),
                        "{file}: `{current_fn}` matches a config string against literals (`{t}`): \
                         register an enum setting instead of parsing tokens by hand (#2947)"
                    );
                }
            }
        }
        // Anti-vacuity: the scan must see the boolean vocabulary's own arms.
        assert!(literal_arms_seen >= 2, "the literal-arm scan saw {literal_arms_seen} arms");
    }

    /// `runtime.sandbox` is refused at every entry point, and absent it is this host's answer. Why: #3112.
    #[test]
    fn the_sandbox_setting_is_registered_with_this_hosts_default() {
        let s = setting("runtime.sandbox").expect("runtime.sandbox is registered");
        assert_eq!(s.env, Some("DARKMUX_SANDBOX"));
        assert_eq!(s.rust_name, "SandboxKind");
        assert_eq!(s.tokens_joined(), "docker, seatbelt, landlock");
        assert_eq!(s.scopes, &Scope::ALL[..]);
        assert!(s.shipped_by_host(), "the default is the platform's answer");
        // A test build never depends on the host it runs on.
        assert_eq!(s.shipped(), Some("docker"));
        let help = s.values_help("  ");
        assert!(help.lines().any(|l| l.contains("docker") && l.ends_with(" (default on this machine)")), "{help}");
        let bad = bad_in(s, &config_with_value(s, "podman"), no_env);
        assert_eq!(bad.len(), 1);
        assert!(bad[0].to_string().contains("runtime.sandbox"), "{}", bad[0]);
    }

    /// `clients.remote` is off by default and refused by `client serve`. Why: #3560.
    #[test]
    fn the_clients_remote_setting_is_registered_off_by_default() {
        let s = setting("clients.remote").expect("clients.remote is registered");
        assert_eq!(s.env, Some("DARKMUX_CLIENTS_REMOTE"));
        assert_eq!(s.rust_name, "ClientsRemote");
        assert_eq!(s.tokens_joined(), "off, tailscale");
        assert_eq!(s.scopes, &[Scope::ClientServe][..]);
        assert!(!s.shipped_by_host(), "off is the default everywhere");
        assert_eq!(s.shipped(), Some("off"));
        let bad = bad_in(s, &config_with_value(s, "funnel"), no_env);
        assert_eq!(bad.len(), 1);
        assert!(bad[0].to_string().contains("clients.remote") && bad[0].to_string().contains("`funnel`"), "{}", bad[0]);
        assert!(bad_in(s, &config_with_value(s, "Tailscale"), no_env).is_empty(), "case-insensitive");
    }

    /// The `docs/ENVIRONMENT.md` row for each setting carries the registry's value list verbatim.
    #[test]
    fn environment_doc_value_lists_match_the_registry() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/ENVIRONMENT.md");
        let doc = std::fs::read_to_string(path).unwrap();
        for s in ENUM_SETTINGS {
            // The row whose first cell names the env var, or any row naming the key when there is none.
            let needle = match s.env {
                Some(var) => format!("`{var}`"),
                None => format!("`{}`", s.key),
            };
            let first_cell = |l: &str| l.split('|').nth(1).unwrap_or("").to_string();
            let rows: Vec<&str> = doc
                .lines()
                .filter(|l| l.starts_with('|'))
                .filter(|l| if s.env.is_some() { first_cell(l).contains(&needle) } else { l.contains(&needle) })
                .collect();
            assert!(!rows.is_empty(), "{}: no ENVIRONMENT.md row contains {needle}", s.key);
            let phrase = s.docs_phrase();
            assert!(
                rows.iter().any(|r| r.contains(&phrase)),
                "{}: no ENVIRONMENT.md row for {needle} carries `{phrase}`",
                s.key
            );
        }
    }
}
