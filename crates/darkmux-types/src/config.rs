//! Versioned config file, `~/.darkmux/config.json`: its shape and load. A missing or malformed file loads as the default;
//! an unknown key loads, but every entry point refuses it at preflight (`crate::user_files`). Why: #661.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Semver of the `config.json` shape: adding a field or section is a minor bump, renaming, retyping or removing one
/// is major. History per version: `CHANGELOG.md`, each bump's issue, and #3906.
pub const CONFIG_SCHEMA_VERSION: &str = "2.11";

/// A `config.json` key an older darkmux read that this one does not, named by the unknown-key gate with `line`.
/// Pinned by `every_historical_config_key_is_named_as_retired`.
#[derive(Debug, Clone, Copy)]
pub struct RetiredSetting {
    /// The dotted key; a block (`review`) covers every key inside it.
    pub key: &'static str,
    /// The env var that set it, when it had one ([`retired_env_leftovers`]).
    pub env: Option<&'static str>,
    /// What a still-set `env` does at CLI entry: `Refuse` when ignoring it would quietly change behavior, else `Warn`.
    pub env_policy: LeftoverPolicy,
    /// How a leftover `config.json` key's value is judged: at an old default it only warns, else refused. Why: #3057.
    pub leftover: LeftoverValue,
    pub line: &'static str,
}

/// A value `darkmux init` once wrote for a retired key, or one a retired key
/// held by default: ignoring it loses nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldDefault {
    Null,
    Bool(bool),
    Int(i64),
    Str(&'static str),
    EmptyArray,
}

impl OldDefault {
    fn matches(self, value: &serde_json::Value) -> bool {
        use serde_json::Value;
        match (self, value) {
            (OldDefault::Null, Value::Null) => true,
            (OldDefault::Bool(want), Value::Bool(got)) => want == *got,
            (OldDefault::Int(want), Value::Number(n)) => n.as_i64() == Some(want),
            (OldDefault::Str(want), Value::String(got)) => want == got,
            (OldDefault::EmptyArray, Value::Array(a)) => a.is_empty(),
            _ => false,
        }
    }
}

/// How a retired key's leftover value is judged: harmless to ignore only warns, anything else refuses. Why: #3057.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftoverValue {
    /// No value is judged harmless: the key is refused, as before.
    Refuse,
    /// Any value is harmless: ignoring it only makes things slower or quieter.
    Any,
    /// Harmless only at one of these old defaults.
    Default(&'static [OldDefault]),
    /// A block: harmless when it is an object and every key inside it is, by that key's own entry.
    Block,
}

/// Whether a retired `config.json` key holding `value` is harmless to ignore
/// ([`LeftoverValue`]). A key that is not retired is not.
pub fn leftover_is_harmless(key: &str, value: &serde_json::Value) -> bool {
    let Some(entry) = RETIRED_SETTINGS.iter().find(|r| r.key == key) else { return false };
    match entry.leftover {
        LeftoverValue::Refuse => false,
        LeftoverValue::Any => true,
        LeftoverValue::Default(defaults) => defaults.iter().any(|d| d.matches(value)),
        LeftoverValue::Block => value
            .as_object()
            .is_some_and(|map| map.iter().all(|(k, v)| leftover_is_harmless(&format!("{key}.{k}"), v))),
    }
}

/// Every retired or renamed `config.json` key (a rename's `line` names the new key).
pub const RETIRED_SETTINGS: &[RetiredSetting] = &[
    RetiredSetting {
        key: "remote",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Block,
        line: "removed in 5.0 (#3035): \"remote\" was the wrong axis (a local server on the same machine is an \
               endpoint too), so limits are declared per endpoint in profiles.json, under \
               `endpoints.<id>.limits`. Nothing is carried over: delete the block, then set the limits you want \
               on the endpoints that need them",
    },
    RetiredSetting {
        key: "remote.max_tokens_per_step",
        env: Some("DARKMUX_REMOTE_MAX_TOKENS_PER_STEP"),
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Null]),
        line: "removed in 5.0 (#3035): the cap is per DISPATCH (one role execution) now, set per endpoint as \
               `endpoints.<id>.limits.tokens_per_dispatch` in profiles.json. A whole-run budget is that \
               endpoint's rolling `limits.window`. Nothing is carried over: limits are off until you set them",
    },
    RetiredSetting {
        key: "remote.max_tokens_per_execution",
        env: Some("DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION"),
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Null, OldDefault::Int(500_000)]),
        line: "removed in 5.0 (#3035; `remote.max_tokens_per_step` was its brief successor): set \
               `endpoints.<id>.limits.tokens_per_dispatch` on the endpoint in profiles.json instead. Nothing is \
               carried over: limits are off until you set them (500000 was darkmux's old default, not a \
               recommendation)",
    },
    RetiredSetting {
        key: "remote.step_budget_policy",
        env: Some("DARKMUX_REMOTE_STEP_BUDGET_POLICY"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in 5.0 (#3035): what reaching a limit does is `endpoints.<id>.limits.policy` (`off`, `warn` \
               or `wait`) in profiles.json, one policy for the endpoint's whole `limits`",
    },
    RetiredSetting {
        key: "remote.concurrent_cap",
        env: Some("DARKMUX_REMOTE_CONCURRENT_CAP"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in 5.0 (#3035): concurrency is per endpoint. On an endpoint darkmux does not manage, set \
               `endpoints.<id>.limits.concurrent_calls` in profiles.json (absent, its calls run one at a time); \
               on a managed endpoint the scheduler owns parallelism and the field is refused",
    },
    RetiredSetting {
        key: "dirs.ack",
        env: Some("DARKMUX_ACK_DIR"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in 5.0 (#3036): the licensed-adjacent acknowledgment gate and its roles retired, so \
               nothing writes or reads an acknowledgment file. Delete it",
    },
    // Why no schema bump: a file that holds it still loads, and nothing ever read it: #3724.
    RetiredSetting {
        key: "dirs.audit",
        env: None,
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "it never moved the audit files; `audit.dir` is the setting that does (#3724). To send new audit \
               records to that folder: `darkmux config set audit.dir <value>`. Audit files already written stay \
               where they are. If config.json still holds the old key, delete `audit` from its `dirs` block by hand",
    },
    RetiredSetting {
        key: "runtime.log_level",
        env: Some("DARKMUX_LOG"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in 5.0 (#3035): it only ever switched on one debug line on the tool-less hosted dispatch \
               path and nothing else read it. Delete it",
    },
    RetiredSetting {
        key: "machine_rollup",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Block,
        line: "removed in 5.0 (#3036): the periodic `machine.rollup` flow record is gone; the machine lens reads \
               `GET /machine/resources`. Delete the block",
    },
    RetiredSetting {
        key: "machine_rollup.enabled",
        env: Some("DARKMUX_MACHINE_ROLLUP_ENABLED"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in 5.0 (#3036) with the rest of `machine_rollup`. Delete it",
    },
    RetiredSetting {
        key: "machine_rollup.period_seconds",
        env: Some("DARKMUX_MACHINE_ROLLUP_PERIOD_SECONDS"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in 5.0 (#3036) with the rest of `machine_rollup`. Delete it",
    },
    RetiredSetting {
        key: "dirs.notebook",
        env: Some("DARKMUX_NOTEBOOK_DIR"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in 5.0 (#2913): the notebook verbs retired; the bundled `darkmux-lab-notebook` skill writes \
               an entry wherever your own instructions say. Delete it",
    },
    RetiredSetting {
        // flow-action-guard:allow — a retired config key, refused by name
        key: "radio.router_profile",
        env: Some("DARKMUX_RADIO_ROUTER_PROFILE"),
        env_policy: LeftoverPolicy::Warn,
        leftover: LeftoverValue::Any,
        line: "removed in CONFIG 1.28: radio routing runs on the machine's utility model, `internal.utility` in \
               profiles.json. Delete it",
    },
    RetiredSetting {
        key: "dirs.openclaw_config",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Refuse,
        line: "removed with the openclaw runtime (#1405): nothing reads it. Delete it",
    },
    RetiredSetting {
        key: "dirs.runtime_agents",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Refuse,
        line: "removed with the openclaw runtime (#1405): nothing reads it. Delete it",
    },
    RetiredSetting {
        key: "gh",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Block,
        line: "renamed to `cmd` (#2003): move `gh.enabled` / `gh.allowed` to `cmd.enabled` / `cmd.allowed`",
    },
    RetiredSetting {
        key: "orchestrator",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Null, OldDefault::Str("")]),
        line: "removed in #1766 (`init` wrote it from #663): flow records no longer carry an orchestrator. \
               Delete it",
    },
    RetiredSetting {
        key: "remote.stage_budget_policy",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Null, OldDefault::Str("warn")]),
        line: "removed in 5.0 (#3035; `remote.step_budget_policy` was its brief successor): the policy is \
               `endpoints.<id>.limits.policy` in profiles.json",
    },
    RetiredSetting {
        key: "review",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Block,
        line: "removed with the review funnel (#2310): `review` runs as a mission config now, and its judge knobs \
               went with the funnel. Delete the block",
    },
    RetiredSetting {
        key: "runtime.daemon_auth_enabled",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Bool(false)]),
        line: "replaced in 5.0 (#2988) by `serve.token_keychain` (read the serve token from the Keychain; the \
               fleet's execution credential) and `serve.read_auth` (whether reads from off this machine need \
               it, default off). Move your value to `serve.token_keychain`, and set `serve.read_auth true` if \
               you want reads closed",
    },
    RetiredSetting {
        key: "runtime.telemetry_record_every_samples",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Int(5)]),
        line: "removed in #2413: one machine-scoped host sampler replaced the per-dispatch curve; its cadence is \
               `runtime.host_sampler_interval_ms`. Delete it",
    },
    RetiredSetting {
        key: "dirs.crew",
        env: Some("DARKMUX_CREW_DIR"),
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Refuse,
        line: "removed in 5.0: \"crew\" is a retired concept. `DARKMUX_HOME` (or `~/.darkmux`) is the one root, and \
               roles, missions, phases, crews and skills live directly under it. Unset it, and to relocate \
               darkmux set `DARKMUX_HOME`; the autonomous-dispatch preamble override is \
               `<root>/AUTONOMOUS_DISPATCH_PREAMBLE.md`",
    },
    RetiredSetting {
        key: "review.judge_concurrency",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Int(1)]),
        line: "removed with the review funnel (#2310): `review` runs as a mission config now. Delete the block",
    },
    RetiredSetting {
        key: "review.judge_fail_on_any_skip",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Bool(false)]),
        line: "removed with the review funnel (#2310): `review` runs as a mission config now. Delete the block",
    },
    RetiredSetting {
        // flow-action-guard:allow — a retired config key, refused by name
        key: "gh.enabled",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::Bool(false)]),
        line: "renamed to `cmd.enabled` (#2003)",
    },
    RetiredSetting {
        // flow-action-guard:allow — a retired config key, refused by name
        key: "gh.allowed",
        env: None,
        env_policy: LeftoverPolicy::Refuse,
        leftover: LeftoverValue::Default(&[OldDefault::EmptyArray]),
        line: "renamed to `cmd.allowed` (#2003)",
    },
];

/// What a leftover env var does at CLI entry: refuse every command but `doctor` and `config` when its loss would
/// change behavior, else warn once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftoverPolicy {
    Refuse,
    Warn,
}

/// A retired or renamed setting whose env var is still set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredLeftover {
    pub setting_old_key: &'static str,
    pub policy: LeftoverPolicy,
    pub found_in: String,
    /// The value the env var holds (which may name a path).
    pub value: String,
    pub line: String,
}

/// Every renamed or retired setting whose env var is still set. (A leftover
/// `config.json` key is an unknown key, which `user_files` refuses.)
pub fn retired_env_leftovers(env: &dyn Fn(&str) -> Option<String>) -> Vec<RetiredLeftover> {
    let retired = RETIRED_SETTINGS.iter().filter_map(|r| Some((r.key, r.env?, r.env_policy, r.line.to_string())));
    retired
        .filter_map(|(key, var, policy, what)| {
            let v = env(var).filter(|v| !v.trim().is_empty())?;
            let found_in = format!("env var {var} ({v})");
            let verdict = match policy {
                LeftoverPolicy::Refuse => "is refused",
                LeftoverPolicy::Warn => "is ignored",
            };
            Some(RetiredLeftover { setting_old_key: key, policy, line: format!("{found_in} {verdict}: {what}"), found_in, value: v })
        })
        .collect()
}

/// Every leftover env var whose policy is [`LeftoverPolicy::Refuse`]; `doctor` and `config` are the only commands
/// that run past it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredEnvRefusal(pub Vec<RetiredLeftover>);

impl std::fmt::Display for RetiredEnvRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refusing to start: bad config")?;
        for l in &self.0 {
            write!(f, "\n  {}", l.line)?;
        }
        Ok(())
    }
}

impl std::error::Error for RetiredEnvRefusal {}

/// The `~/.darkmux/config.json` document: every field optional and skipped when `None`, so an empty one is `{}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DarkmuxConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lms_bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lmstudio_url: Option<String>,
    /// (#3448) Where each engine darkmux starts servers for is installed.
    /// Absent = each engine's binary looked up on `PATH` by its usual name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engines: Option<EnginesConfig>,
    /// (#316) The engine `engine::local()` answers with here: `lmstudio` (absent) or an endpoint id in `profiles.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_engine: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirs: Option<DirsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redis: Option<RedisConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeBehaviorConfig>,
    /// (#3112, 2.11) What every sandbox may use: see [`SandboxConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet: Option<FleetConfig>,
    /// (#2706) The battery-charge policy gate: see [`PowerConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerConfig>,
    // Serde name stays `mission`; only the Rust type was renamed (#1284).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission: Option<MissionBoardConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radio: Option<RadioConfig>,
    /// (#1685) The `gh`-verb allowlist: see [`CmdConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<CmdConfig>,
    /// (#2093) Flow-record hooks: see [`HooksConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<HooksConfig>,
    /// (#2765) Where the `darkmux serve` daemon listens: see [`ServeConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve: Option<ServeConfig>,
    /// Paired client apps (`darkmux client serve`): see [`ClientsConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clients: Option<ClientsConfig>,

    /// (#1475) The machine-local role -> profile map; an unmapped role falls back to `default_profile`, and a mapping to
    /// a missing profile is a doctor warning and a resolution error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_profiles: Option<BTreeMap<String, String>>,

    /// Forward-compat overflow: unknown top-level keys land here and re-serialize flat.
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// Directory overrides: `env(DARKMUX_*) > config.dirs.X > built-in` at the accessor; `~` expands.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DirsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub flows: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub skills: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub templates: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub fleet_file: Option<String>,
    /// (#1585) Where lab-run artifacts live: the scan root behind `/lab/runs` and the lab arm of `/runs`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub lab: Option<String>,
    /// (#2265) Where finding records live: `<root>/findings` by default.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub findings: Option<String>,
    /// (#2265) Where mod records live: `<root>/mods` by default; a mod's key is minted per mod.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub mods: Option<String>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// The shipped default for `redis.maxlen`, which `init` writes and the accessor's built-in resolves to.
/// `darkmux_flow::status` asserts it at or above `FLOW_READ_CAP_RECORDS`. Why: #1715.
pub const DEFAULT_REDIS_MAXLEN: usize = 10_000;

/// The shipped default for `redis.telemetry_maxlen`, the hub's second stream, so telemetry cannot evict work
/// records. Why: #2101.
pub const DEFAULT_REDIS_TELEMETRY_MAXLEN: usize = 10_000;

/// The Redis flow sink, a feature block gated by `enabled`; the password lives in the Keychain (`darkmux-redis`),
/// and `DARKMUX_REDIS_URL` wins regardless of `enabled`. Why: #661.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RedisConfig {
    /// The gate: `true` connects; `false` or absent is off unless `DARKMUX_REDIS_URL` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub db: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub stream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub maxlen: Option<usize>,
    /// Retention of `<stream>:telemetry`, separate from `maxlen`; `0` is unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub telemetry_maxlen: Option<usize>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// The hash-chained audit sink, a feature block gated by `enabled`; `DARKMUX_AUDIT_DIR` still wins. POSIX only.
/// Why: #163.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AuditConfig {
    /// The gate: `true` writes the hash-chained day files `darkmux flow integrity-check` walks.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub dir: Option<String>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// Per-dispatch runtime behavior knobs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RuntimeBehaviorConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub inactivity_timeout_seconds: Option<u64>,
    /// (#1276) Bound on a model load or unload; the `lms` child is killed at expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub model_load_timeout_seconds: Option<u64>,
    /// (#2361) Bound on one shell command a step runs; its whole process group is killed at expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub step_command_timeout_seconds: Option<u64>,
    /// (#2678) Wall-clock bound on one `darkmux mission launch` run as a whole. `0` (the default) is unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub mission_wall_clock_timeout_seconds: Option<u64>,
    /// (#2394) How many dispatch-free steps (`SeatClaim::NoModel`) the scheduler runs at once.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub dispatch_free_concurrency: Option<u32>,
    /// (#2772) Override for how many local-model dispatches run at once on one instance. Absent derives it per instance
    /// from its `PARALLEL`; not written by `init`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub local_dispatch_concurrency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub max_tokens: Option<u32>,
    /// (#1221) Per-call completion-token cap. Absent = the runtime's built-in default.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub max_tokens_per_call: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub reasoning_checkpoint_interval_tokens: Option<u32>,
    /// (#2171) The generation check-in for every call the reasoning bound does not cover. Absent = the runtime's default.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub generation_checkpoint_interval_tokens: Option<u32>,
    /// (#2190) Per-dispatch budget for stall recoveries before the dispatch escalates. Absent = `MAX_STALL_RECOVERIES`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub max_stall_recoveries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub strict_selection: Option<bool>,
    /// (#1548) Whether the runtime injects nudge messages; the host resolves it and forwards it into the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub feedback_injection: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub default_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub check_updates: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub daemon_cors_origins: Option<String>,
    // (#1011) Fraction of the context window budgeted for injected-context blocks in the coder brief. Default 0.15.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub injected_context_fraction: Option<f64>,
    /// (#1698) Consecutive idle minutes before `darkmux acp` exits. Default 30.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub acp_idle_exit_minutes: Option<u64>,
    /// (#2094) A rest, in milliseconds, between logical turns of every local dispatch. Default `0`; forced to `0` on an
    /// endpoint, which has no local GPU to rest.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub turn_delay_ms: Option<u64>,
    /// (#3275) Which user the dispatch container runs as: `image`, `<uid>` or `<uid>:<gid>`. Unset, the platform decides.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub container_user: Option<String>,
    /// (#3112) The sandbox every isolated run uses ([`SandboxKind`]). Unset, the platform decides.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub sandbox: Option<String>,
    /// (#906) Run a lab run's verify command and grader suites on the host as the user instead of in a container.
    /// Default `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub tests_on_host: Option<bool>,
    /// (#2107) Cadence, in milliseconds, of `darkmux serve`'s host sampler for `/machine/resources`. `0` disables it;
    /// it writes no flow records.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub host_sampler_interval_ms: Option<u64>,
    /// (#2928) Cadence, in milliseconds, of the live channel to the local daemon's viewers. `0` turns it off; clamped to
    /// 100..=1000.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub live_sample_ms: Option<u64>,
    /// (#2110) The thermal governor and breaker: see [`ThermalConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub thermal: Option<ThermalConfig>,
    /// (#3538) The memory pressure gate on a model's start or load: see [`MemoryConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub memory: Option<MemoryConfig>,
    /// (#2846) Per-detector policy: see [`DetectionConfig`] and [`DetectionPolicy`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub detection: Option<DetectionConfig>,
    /// (#2653) Retention, in hours, of the per-dispatch liveness files. Absent = 168; `dispatch_liveness` peeks it raw.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub liveness_retention_hours: Option<u64>,
    /// Print informational stderr lines even on a terminal. Warnings and errors always print.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub verbose: Option<bool>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// What authority one detector has over the dispatch it watches; the values name the action. Why: #2846, #2947.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetectionPolicy {
    Off,
    /// Detect and record what concluding would have done; never act or warn. (Was `observe`.)
    Record,
    /// Detect, and on a finding surface a warning without concluding.
    Warn,
    /// Detect, and on repeating output conclude, escalating if it keeps repeating. (Was `enforce`.)
    #[default]
    Conclude,
}

impl DetectionPolicy {
    pub fn measures(self) -> bool {
        !matches!(self, DetectionPolicy::Off)
    }
    pub fn acts(self) -> bool {
        matches!(self, DetectionPolicy::Conclude)
    }
    pub fn warns(self) -> bool {
        matches!(self, DetectionPolicy::Warn)
    }
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

// Unknown or retired values are refused at the accessor, never defaulted. Why: #2947.
crate::config_enum!(DetectionPolicy, "detection policy", [
    Off = "off" => "the detector does not run (zero CPU, measures nothing)",
    Record = "record" => "measure and record what concluding would have done, silently; never act",
    Warn = "warn" => "measure; on a finding surface a warning (stderr, flow record, envelope); never conclude",
    Conclude = "conclude" => "measure; on repeating output close the thought so the model answers, escalating if it keeps repeating (the shipped behavior)",
], retired: [
    "enforce" => Conclude,
    "observe" => Record,
]);

/// The config vocabulary of `darkmux_flow::Level` for `match.level`, pinned by darkmux-flow. Why: #2947.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

crate::config_enum!(HookLevel, "flow record level", [
    Error = "error" => "records at error level",
    Warn = "warn" => "records at warn level",
    Info = "info" => "records at info level",
    Debug = "debug" => "records at debug level",
    Trace = "trace" => "records at trace level",
]);

/// The config vocabulary of `darkmux_flow::Category` for `match.category`. Why: #2947.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookCategory {
    Work,
    Machinery,
    Audit,
    Review,
    Telemetry,
}

crate::config_enum!(HookCategory, "flow record category", [
    Work = "work" => "records of the work itself (dispatches, missions)",
    Machinery = "machinery" => "records of darkmux's own machinery",
    Audit = "audit" => "audit-trail records (decisions, notes)",
    Review = "review" => "review records",
    Telemetry = "telemetry" => "per-dispatch instrument samples",
]);

/// (#2846) One detector's settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct DetectorConfig {
    /// The raw token, resolved at `config_access::detection_degeneracy_policy`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub policy: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2846) The detector block. Only `degeneracy` is wired today.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct DetectionConfig {
    /// The repeated-output gate (`runtime/src/reasoning_loop.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub degeneracy: Option<DetectorConfig>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3112) What every sandbox darkmux starts may use, whichever backend runs it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SandboxConfig {
    /// The memory a sandbox may hold before it is stopped (`crate::size::SANDBOX_MEMORY_FORM`). Default `4g`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub memory: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3538) What darkmux does about memory pressure when it starts a server or loads a model.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MemoryConfig {
    /// The pressure at which a start or load is refused ([`PressureGate`]). Default `warning`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub pressure_gate: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ThermalConfig {
    /// The gate: `false` still samples the thermal state but never pauses or stops.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub enabled: Option<bool>,
    /// OS thermal state (`nominal`/`fair`/`serious`/`critical`) at or above
    /// which the governor pauses. Default `"serious"`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub pause_at: Option<String>,
    /// OS thermal state at or below which the governor is eligible to
    /// resume, once held for `resume_hold_ms`. Default `"fair"`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub resume_at: Option<String>,
    /// How long (ms) the state must hold at or below `resume_at`, continuously,
    /// before the governor clears the pause. Default `60000` (60s).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub resume_hold_ms: Option<u64>,
    /// Cap (ms) on one pause episode before the breaker takes over. Default `900000`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub max_pause_ms: Option<u64>,
    /// Breaker floor on `cpu_speed_limit_pct`, below which it trips before `critical`. Default `50`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub min_cpu_speed_limit_pct: Option<u64>,
    /// (#2109) Consecutive samples below the floor before the breaker trips on it. Default `3`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub speed_limit_hold_samples: Option<u32>,
    /// (#2774) Base turn delay (ms) once the state holds at or above `resume_at` for `resume_hold_ms`. Default `15000`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub duty_delay_ms: Option<u64>,
    /// (#2774) Multiplier on that delay each time a `serious` episode recovers. Default `2`; `0` is read as `1`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub ratchet_factor: Option<u32>,
    /// (#2774) How many `serious` episodes before the next escalates to an operator-gated pause. Default `2`; `0` is
    /// unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub episode_threshold: Option<u32>,
    /// (#2774) Whether that episode-count escalation is active. Default `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub tier4_enabled: Option<bool>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2706) The battery-charge policy: a floor, and separate start and in-flight gates. A machine with no battery is
/// never gated (`power_policy`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PowerConfig {
    /// The charge floor, in percent. Default `50`. A wide type, clamped at the accessor (contract 7).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub min_battery_pct: Option<u64>,
    /// A new run will not start below the floor. Default `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub refuse_start_below_min: Option<bool>,
    /// A run in flight pauses (checkpoint and resume) when charge crosses the floor. Default `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub pause_running_below_min: Option<bool>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#933) The machine's declared fleet position. `mode` is a string so a typo never fails the whole config.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FleetConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub mode: Option<String>,
    /// (#2916) Which overlay network verifies a connecting machine: see [`FleetIdentityConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub identity: Option<FleetIdentityConfig>,
    /// (#2916) The work-submission listener. See [`FleetListenerConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub listener: Option<FleetListenerConfig>,
    /// (#2916) The receiver's allow-list, matched by each entry's `node_id`; the key is a label. Written by `machine trust`;
    /// empty accepts no work.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub accept_work: Option<BTreeMap<String, AcceptWorkEntry>>,
    /// (#2916) What the fleet listener does with a job whose seat is busy: see [`BusyPolicy`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub busy_policy: Option<String>,
    /// (#3022) Fleet defaults, meaningful only where `fleet.mode` is `hub`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub defaults: Option<FleetDefaultsConfig>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3022) The defaults a fleet hub hands to machines with none of their own, in its machine card only.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FleetDefaultsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub radio: Option<FleetDefaultsRadioConfig>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3022) The fleet default for radio: `answerer_profile` is a `<profile>@<machine>` address.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FleetDefaultsRadioConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub answerer_profile: Option<String>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2916) The identity source for fleet work submission; `provider` is a string refused at preflight when unknown.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct FleetIdentityConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub provider: Option<String>,
    /// The provider's command-line tool, when not on `PATH` under its usual name. Not written by `init`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub bin: Option<String>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3448) The engines darkmux starts servers for: only where each is installed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct EnginesConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub tensorfold: Option<EngineInstall>,
    /// (#3453) rec, for the Flint engine: `bin` names the `rec` command.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub flint: Option<EngineInstall>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3448) Where one engine is installed. Not written by `init`: a literal
/// would be wrong on most machines.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct EngineInstall {
    /// The engine's command (`tensorfold-native`, `rec`) when not on `PATH`; a relative path is anchored to the cwd.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub bin: Option<String>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2916) The work-submission listener, bound only to the identity provider's address for this machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct FleetListenerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub enabled: Option<bool>,
    /// TCP port on the overlay address. Default `8766`; set the same value on every machine.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub port: Option<u16>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2916) One allow-list entry: a machine this machine takes work from.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct AcceptWorkEntry {
    /// The overlay network's stable id for the peer's node, resolved by
    /// `darkmux machine trust`. An entry without one never matches.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub node_id: Option<String>,
    /// The work-class profiles the peer may run here; a profile only on the utility model is refused too.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub profiles: Option<Vec<String>>,
    /// The roles the peer may dispatch here; absent or empty means none (a role grants a tool palette).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub roles: Option<Vec<String>>,
    /// Docker images the peer may name with `--image`, matched exactly; a job naming none runs on darkmux's own image.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub images: Option<Vec<String>>,
    /// Whether the peer may mount a directory under this machine's worktrees base read-write. A path grant only, never
    /// a fetch, checkout or push.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub workspace: Option<bool>,
    /// Repos the peer may hand work off against; reserved for git handoff (#755), read by nothing yet.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub repos: Option<Vec<String>>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2765) Where the `darkmux serve` daemon listens, read by the daemon and by every client that probes for it.
/// The token is a Keychain secret (`darkmux-serve-token`); `read_auth` governs reads only (#2988).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ServeConfig {
    /// TCP port the daemon listens on. Default `8765`; `--port` wins.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub port: Option<u16>,
    /// Address the daemon binds. Default `127.0.0.1`; a non-loopback bind needs `read_auth` and a token.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub bind: Option<String>,
    /// Whether the daemon may read the serve token from the Keychain. Default `false`; `DARKMUX_SERVE_TOKEN` needs no gate.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub token_keychain: Option<bool>,
    /// Whether a read not from this machine needs the serve token. Default `false`; never governs execution (#2988).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub read_auth: Option<bool>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#1230) Mission-board drift-detection knobs for `darkmux mission status`. Renamed from `MissionConfig` (#1284).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MissionBoardConfig {
    /// Days an Active mission may sit with zero `Complete` phases before it is flagged stale. Default 14.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub stale_active_days: Option<u64>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#1698) The radio interpreter's own staffing and persona knobs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RadioConfig {
    // (#2914) `router_profile` was removed: routing runs on the utility model; a leftover lands in `extras`.
    /// Profile override for the answering seat; empty falls through to `role_profiles.radio-host`, then `default_profile`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub answerer_profile: Option<String>,
    /// The radio persona's humor dial (0-100), clamped at the accessor. Default `RADIO_HUMOR_DEFAULT`. A wide type, so
    /// `config set` and a hand edit cannot fail the whole config.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub humor: Option<u64>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (CONFIG 2.8) What a paired client app may run here, read on every work request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClientsConfig {
    /// The profiles a paired app's work may run on. Absent: any local profile; a hosted one only when listed; empty: none.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub profiles: Option<Vec<String>>,
    /// Live previews of a workspace's dev server: see [`ClientsPreviewConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub preview: Option<ClientsPreviewConfig>,
    /// (#3544) How a pairing request is approved: see [`ClientsPairingConfig`].
    #[serde(default, skip_serializing_if = "Option::is_none")] pub pairing: Option<ClientsPairingConfig>,
    /// (#3560) How `client serve` is reached from another device ([`ClientsRemote`]). Read at `client serve`'s start.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub remote: Option<String>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#3544) How `client serve` approves a pairing: a verified Mux Bot at once, any other app by an Allow dialog.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClientsPairingConfig {
    /// The team ids whose signed Mux Bot pairs with no dialog. Absent: `["5LDXYW8B6T"]`; empty: none.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub verified_teams: Option<Vec<String>>,
    /// Whether an app that does not verify gets the Allow dialog. Absent: `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub dialog: Option<bool>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (CONFIG 2.8) Whether a paired app may start a workspace's live preview (it runs the workspace's own code).
/// Off unless turned on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClientsPreviewConfig {
    /// `true` allows previews; absent or `false` refuses every preview start.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub enabled: Option<bool>,
    /// (#3459) Minutes a preview may go unasked-about before `client serve` stops it. Absent: 15; `0`: never.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub idle_minutes: Option<u64>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#1685, #2004) The operator's command allowlist for mission configs that declare a `cmd`; fails closed.
/// `init` writes it with `enabled: false` and an empty `allowed`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CmdConfig {
    /// The gate: `false` or absent refuses every `cmd`-declaring config, whatever `allowed` says.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub enabled: Option<bool>,
    /// The allowlisted verb names, matched verbatim against each config's `cmd`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub allowed: Option<Vec<String>>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2093) Flow-record hooks: a sink that appends matching records to a per-rule outbox a background drainer POSTs.
/// The write path never blocks on the network.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HooksConfig {
    /// The gate: `false` or absent is off. The only env override is `DARKMUX_HOOKS_ENABLED`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub enabled: Option<bool>,
    /// Where per-rule outbox and cursor files live, keyed by a hash of the rule's `match` and `http`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub outbox_dir: Option<String>,
    /// The filter -> target list, in order. An empty `match` matches nothing; `hook.*` records never match.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub rules: Option<Vec<HookRule>>,
    /// (#2093) Hard cap, in MiB, on a rule's undelivered bytes; past it new records for that rule are dropped and counted.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub max_outbox_mb: Option<u64>,
    /// (#2183) Wall-clock cap, in milliseconds, on one `transform` evaluation. Default `5000`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub jq_timeout_ms: Option<u64>,
    /// (#2183) Hard cap, in bytes, on a `transform`'s body. Default `1048576`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub jq_max_output_bytes: Option<u64>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// (#2183) A `headers` value: a literal string, or a Keychain item holding the complete header value.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum HeaderValue {
    Literal(String),
    Keychain { keychain_item: String },
}

/// One hook rule: a predicate (`match`) plus an HTTP outcome (`http`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HookRule {
    /// Renamed `match` on the wire: see `HookMatch`.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "match")]
    pub r#match: Option<HookMatch>,
    /// The target URL a matching record is POSTed to: loopback or a tailnet address (#2135). Delivery is at-least-once,
    /// so the receiver must be idempotent (#2093).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub http: Option<String>,
    /// (#2183) The no-network tier: a directory a delivery writes one JSON file into. Exactly one of `file` and `http`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub file: Option<String>,
    /// (#2183) The name of a jq adapter in `~/.darkmux/hooks/adapters/`, never a path, applied at delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub transform: Option<String>,
    /// (#2183) Extra headers for `http` deliveries; a Keychain value is never written anywhere but the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub headers: Option<BTreeMap<String, HeaderValue>>,
    /// (#2183) `false` drops the `X-Darkmux-*` attribution headers. Absent: `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub attribution_headers: Option<bool>,
    /// (#2135) The Keychain item holding this rule's HMAC-SHA256 signing secret. `DARKMUX_HOOK_SECRET_<index>` wins.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub signing_secret_keychain_item: Option<String>,
    #[serde(flatten)] #[schemars(skip)] pub extras: serde_json::Map<String, serde_json::Value>,
}

/// A hook rule's match predicate: every field an AND'd condition; `action` takes a small glob. An all-`None` match
/// matches nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HookMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub mission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub level: Option<String>,
    /// (#1959) Every other key: the `payload.<path>` predicates; any other key is refused by the config gate.
    #[serde(flatten)] pub extras: serde_json::Map<String, serde_json::Value>,
}

impl HookMatch {
    /// True when every field is empty, the "matches nothing" state doctor warns about.
    pub fn is_empty(&self) -> bool {
        self.action.is_none()
            && self.session_id.is_none()
            && self.mission_id.is_none()
            && self.machine_id.is_none()
            && self.category.is_none()
            && self.level.is_none()
            && self.payload_predicates().next().is_none()
    }

    /// (#1959) Every `payload.<path>` key, with the prefix stripped: exact-match predicates on the record's payload.
    pub fn payload_predicates(&self) -> impl Iterator<Item = (&str, &serde_json::Value)> {
        self.extras
            .iter()
            .filter_map(|(k, v)| k.strip_prefix(PAYLOAD_PREDICATE_PREFIX).map(|rest| (rest, v)))
    }

    /// Whether `key` is valid in a hook rule's `match`; the config gate refuses any other.
    pub fn is_match_key(key: &str, fields: &[String]) -> bool {
        let predicate = key.strip_prefix(PAYLOAD_PREDICATE_PREFIX).is_some_and(|path| !path.is_empty());
        predicate || key == crate::user_files::COMMENT_KEY || fields.iter().any(|f| f == key)
    }

    /// The keys this struct names, the `fields` [`Self::is_match_key`] takes.
    pub fn field_names() -> Vec<String> {
        crate::user_files::top_level_keys::<HookMatch>()
    }

    /// Every key this match carries that [`Self::is_match_key`] refuses: its typos.
    pub fn refused_keys(&self) -> Vec<&str> {
        let fields = Self::field_names();
        self.extras.keys().map(String::as_str).filter(|k| !Self::is_match_key(k, &fields)).collect()
    }
}

/// The key form a hook rule's `match` takes beside the fields it names: a
/// predicate on the record's payload ([`HookMatch::payload_predicates`]).
pub const PAYLOAD_PREDICATE_PREFIX: &str = "payload.";

/// A machine's declared fleet position; it changes only which address viewer links name. Gates no fleet feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FleetMode {
    #[default]
    Standalone,
    Hub,
    Peer,
}

impl FleetMode {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

// Unrecognized tokens are refused at `config_access::fleet_mode`. Why: #2947.
crate::config_enum!(FleetMode, "fleet position", [
    Standalone = "standalone" => "stated on the card, presence and telemetry; viewer links name this machine's own address (the fleet listener and roster are separate settings, unaffected)",
    Hub = "hub" => "stated on the card, presence and telemetry, which gives the Fleet lens its HUB badge and lets the card hand out `fleet.defaults`; viewer links prefer the tailnet address when `tailscale serve` proxies to this daemon (the fleet listener and roster are separate settings, unaffected)",
    Peer = "peer" => "stated on the card, presence and telemetry; viewer links prefer the tailnet address when `tailscale serve` proxies to this daemon (the fleet listener and roster are separate settings, unaffected)",
]);

/// A machine's declared fleet position as it travels on the wire: in its card,
/// its presence beat and its `machine.telemetry` records. [`FleetMode`] is the
/// config value and refuses an unregistered token; this is what a READER of
/// another machine's record meets, so it also has `Unknown` for a value a
/// newer darkmux states (never read as any known mode), and it is the
/// declared mode of a machine whose own `fleet.mode` is bad config: that
/// machine cannot say which mode it declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum DeclaredFleetMode {
    #[default]
    Standalone,
    Hub,
    Peer,
    #[serde(other)]
    Unknown,
}

impl From<FleetMode> for DeclaredFleetMode {
    fn from(mode: FleetMode) -> Self {
        match mode {
            FleetMode::Standalone => Self::Standalone,
            FleetMode::Hub => Self::Hub,
            FleetMode::Peer => Self::Peer,
        }
    }
}

/// (#3112) `runtime.sandbox`: what every isolated run runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxKind {
    Docker,
    Seatbelt,
    Landlock,
}

impl SandboxKind {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

impl From<darkmux_platform::DefaultSandbox> for SandboxKind {
    fn from(d: darkmux_platform::DefaultSandbox) -> Self {
        match d {
            darkmux_platform::DefaultSandbox::Docker => SandboxKind::Docker,
            darkmux_platform::DefaultSandbox::Seatbelt => SandboxKind::Seatbelt,
            darkmux_platform::DefaultSandbox::Landlock => SandboxKind::Landlock,
        }
    }
}

crate::config_enum!(SandboxKind, "sandbox", [
    Docker = "docker" => "a Docker container: needs Docker installed and its daemon running",
    Seatbelt = "seatbelt" => "macOS Seatbelt (sandbox-exec): part of macOS, nothing to install",
    Landlock = "landlock" => "Linux namespaces and Landlock: part of the kernel (Landlock ABI 6, Linux 6.12, and unprivileged user namespaces), nothing to install",
]);

/// (#3560) `clients.remote`: how `client serve` is reached from another device; a new method is a new value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientsRemote {
    Off,
    Tailscale,
}

crate::config_enum!(ClientsRemote, "remote reach", [
    Off = "off" => "client serve is reached from this machine only: it never publishes, and runs `tailscale` only to remove an entry its own record proves an earlier client serve left",
    Tailscale = "tailscale" => "client serve also publishes its port on this machine's tailnet over HTTPS (`tailscale serve`), removed on shutdown; a request through it is answered only for a paired device, with its token, from the tailnet user it paired as",
]);

/// (#3538) `runtime.memory.pressure_gate`: the pressure at which a server start or model load is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureGate {
    Warning,
    Critical,
    Off,
}

impl PressureGate {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

crate::config_enum!(PressureGate, "memory pressure gate", [
    Warning = "warning" => "refuse a start or load while memory pressure is at warning or above; stop darkmux's own start if it turns critical",
    Critical = "critical" => "refuse a start or load only while memory pressure is critical; stop darkmux's own start if it turns critical",
    Off = "off" => "never refuse or stop on memory pressure: only the memory arithmetic decides",
]);

/// (#2947) An OS thermal state. Declared mildest first: the governor ranks a state by its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThermalState {
    Nominal,
    Fair,
    Serious,
    Critical,
}

impl ThermalState {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

crate::config_enum!(ThermalState, "thermal state", [
    Nominal = "nominal" => "no thermal pressure",
    Fair = "fair" => "slightly elevated; the OS may start to throttle",
    Serious = "serious" => "high; the OS is throttling",
    Critical = "critical" => "the OS is throttling hard; the breaker's own threshold",
]);

/// (#2947) The overlay network that verifies a fleet peer (`fleet.identity.provider`). A value, never a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityProvider {
    Tailscale,
}

impl IdentityProvider {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

crate::config_enum!(IdentityProvider, "identity provider", [
    Tailscale = "tailscale" => "the tailnet's own daemon answers who is connecting (`whois`)",
]);

/// (#2916 stage 2) What a machine's fleet listener does with a submitted job
/// whose seat is already in use (`fleet.busy_policy`). A job on a LOCAL model
/// holds that model for its whole run (one request at a time per instance);
/// a job on an endpoint darkmux does not manage runs beside others on that
/// endpoint up to its `limits.concurrent_calls` (one at a time when it
/// declares none). Past either limit, this policy decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum BusyPolicy {
    Refuse,
    Queue,
}

impl BusyPolicy {
    pub fn as_str(self) -> &'static str {
        crate::config_enum::ConfigEnum::token(self)
    }
}

crate::config_enum!(BusyPolicy, "busy policy", [
    Refuse = "refuse" => "answer at once that the seat is busy, naming what is running",
    Queue = "queue" => "hold the job until its seat frees, telling the sender it is waiting",
]);

impl DarkmuxConfig {
    /// The full default config `init` writes: every common knob visible, feature blocks `enabled: false`, and fields
    /// whose literal would be wrong (dirs, caps) absent. `config.example.json` is asserted equal to it.
    pub fn with_defaults() -> Self {
        DarkmuxConfig {
            schema_version: Some(CONFIG_SCHEMA_VERSION.to_string()),
            machine_id: Some("my-machine".to_string()),
            lms_bin: Some("lms".to_string()),
            lmstudio_url: Some("http://localhost:1234".to_string()),
            // (#3448) Not written: a literal install path would be wrong on most machines.
            engines: None,
            default_engine: Some(crate::default_engine::LMSTUDIO.to_string()),
            dirs: None,
            redis: Some(RedisConfig {
                enabled: Some(false),
                host: Some("127.0.0.1".to_string()),
                port: Some(6379),
                db: None,
                stream: Some("darkmux:flow".to_string()),
                maxlen: Some(DEFAULT_REDIS_MAXLEN),
                telemetry_maxlen: Some(DEFAULT_REDIS_TELEMETRY_MAXLEN),
                extras: Default::default(),
            }),
            audit: Some(AuditConfig {
                enabled: Some(false),
                dir: Some("~/.darkmux/audit".to_string()),
                extras: Default::default(),
            }),
            runtime: Some(RuntimeBehaviorConfig {
                inactivity_timeout_seconds: Some(600),
                model_load_timeout_seconds: Some(600),
                step_command_timeout_seconds: Some(600),
                // (#2678) Visible `0`: unbounded.
                mission_wall_clock_timeout_seconds: Some(0),
                dispatch_free_concurrency: Some(8),
                local_dispatch_concurrency: None,
                max_turns: None,
                max_tokens: None,
                max_tokens_per_call: None,
                reasoning_checkpoint_interval_tokens: None,
                generation_checkpoint_interval_tokens: None,
                max_stall_recoveries: None,
                strict_selection: Some(false),
                // (#906) A visible `false`: model-written tests run in a
                // container unless the operator opts in.
                tests_on_host: Some(false),
                // (#1548) A visible `true`.
                feedback_injection: Some(true),
                default_role: None,
                check_updates: Some(true),
                daemon_cors_origins: None,
                injected_context_fraction: Some(0.15),
                acp_idle_exit_minutes: Some(30),
                // (#2094) Visible `0`: no rest.
                turn_delay_ms: Some(0),
                // Not written: the platform decides.
                container_user: None,
                // (#3112) Not written: the platform decides.
                sandbox: None,
                // (#2107) Visible `5000`.
                host_sampler_interval_ms: Some(5000),
                // (#2928) Visible `250`.
                live_sample_ms: Some(250),
                // (#2110, #2846) Visible and on by default.
                detection: Some(DetectionConfig {
                    degeneracy: Some(DetectorConfig {
                        policy: Some(DetectionPolicy::Conclude.as_str().to_string()),
                        extras: Default::default(),
                    }),
                    extras: Default::default(),
                }),
                memory: Some(MemoryConfig {
                    pressure_gate: Some(crate::config_access::MEMORY_PRESSURE_GATE_DEFAULT.to_string()),
                    extras: Default::default(),
                }),
                thermal: Some(ThermalConfig {
                    enabled: Some(true),
                    pause_at: Some("serious".to_string()),
                    resume_at: Some("fair".to_string()),
                    resume_hold_ms: Some(60_000),
                    max_pause_ms: Some(900_000),
                    min_cpu_speed_limit_pct: Some(50),
                    speed_limit_hold_samples: Some(3),
                    // (#2774) Tiers 2-4 of the thermal ladder.
                    duty_delay_ms: Some(15_000),
                    ratchet_factor: Some(2),
                    episode_threshold: Some(2),
                    tier4_enabled: Some(true),
                    extras: Default::default(),
                }),
                // (#2653) Visible `168`.
                liveness_retention_hours: Some(168),
                verbose: Some(false),
                extras: Default::default(),
            }),
            sandbox: Some(SandboxConfig {
                memory: Some(crate::config_access::SANDBOX_MEMORY_DEFAULT.to_string()),
                extras: Default::default(),
            }),
            fleet: Some(FleetConfig {
                mode: Some("standalone".to_string()),
                // (#2916) Visible: the provider, and the listener one flip from on.
                identity: Some(FleetIdentityConfig {
                    provider: Some(crate::config_access::FLEET_IDENTITY_PROVIDER_DEFAULT.to_string()),
                    bin: None,
                    extras: Default::default(),
                }),
                listener: Some(FleetListenerConfig {
                    enabled: Some(false),
                    port: Some(crate::config_access::FLEET_LISTENER_PORT_DEFAULT),
                    extras: Default::default(),
                }),
                accept_work: Some(BTreeMap::new()),
                busy_policy: Some(crate::config_access::FLEET_BUSY_POLICY_DEFAULT.to_string()),
                // (#3022) Visible and empty: only a hub's values are served.
                defaults: Some(FleetDefaultsConfig {
                    radio: Some(FleetDefaultsRadioConfig {
                        answerer_profile: Some(String::new()),
                        extras: Default::default(),
                    }),
                    extras: Default::default(),
                }),
                extras: Default::default(),
            }),
            // (#2706) Visible, both policies on.
            power: Some(PowerConfig {
                min_battery_pct: Some(50),
                refuse_start_below_min: Some(true),
                pause_running_below_min: Some(true),
                extras: Default::default(),
            }),
            mission: Some(MissionBoardConfig {
                stale_active_days: Some(14),
                extras: Default::default(),
            }),
            // (#1698) An empty answering-seat override falls through to `role_profiles.radio-host`.
            radio: Some(RadioConfig {
                answerer_profile: Some(String::new()),
                humor: Some(crate::config_access::RADIO_HUMOR_DEFAULT),
                extras: Default::default(),
            }),
            // (#1475) A visible empty map, so it shows in `config list`.
            role_profiles: Some(BTreeMap::new()),
            // (#1685) Visible, off, with an empty `allowed`.
            cmd: Some(CmdConfig {
                enabled: Some(false),
                allowed: Some(Vec::new()),
                extras: Default::default(),
            }),
            // (#2093) Visible, off, with an empty `rules`.
            hooks: Some(HooksConfig {
                enabled: Some(false),
                outbox_dir: Some("~/.darkmux/hooks".to_string()),
                rules: Some(Vec::new()),
                max_outbox_mb: Some(256),
                jq_timeout_ms: Some(5_000),
                jq_max_output_bytes: Some(1_048_576),
                extras: Default::default(),
            }),
            // (#2765) Visible at the defaults, so a restart that forgets `--port` lands on the operator's value.
            serve: Some(ServeConfig {
                port: Some(crate::config_access::SERVE_PORT_DEFAULT),
                bind: Some(crate::config_access::SERVE_BIND_DEFAULT.to_string()),
                // (#2988) Both auth switches visible at `false`.
                token_keychain: Some(false),
                read_auth: Some(false),
                extras: Default::default(),
            }),
            // Not written: absent `clients.profiles` is a real behavior.
            clients: None,
            extras: Default::default(),
        }
    }

    /// Load the user-scope `config.json`, never a project-local one. Missing or malformed loads as the default.
    pub fn load_resolved() -> Self {
        let path = crate::paths::resolve(crate::paths::ResolveScope::ForceUser).config;
        Self::load_from(&path)
    }

    /// Load from `path`; default on a missing, unreadable or unparseable file (contract 7). The user-file gate refuses
    /// every document this load fails on (`whatever_the_gate_passes_the_typed_load_accepts`).
    pub fn load_from(path: &Path) -> Self {
        Self::load_with_text(path).0
    }

    /// [`Self::load_from`], and the text it read: `{}` for a missing file, `None` for one it could not read.
    pub fn load_with_text(path: &Path) -> (Self, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(raw) => (serde_json::from_str(&raw).unwrap_or_default(), Some(raw)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), Some("{}".to_string())),
            Err(_) => (Self::default(), None),
        }
    }

    /// Whether the user-file gate passes what [`Self::load_with_text`] read, a misspelled key included. Why: #3770.
    pub fn text_is_usable(text: Option<&str>) -> bool {
        text.is_some_and(|t| crate::user_files::config_check_text(Path::new("config.json"), t).refusal.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_enum::ConfigEnum;

    /// Refuse only when ignoring a leftover is unsafe, the same on the env and the config channel.
    #[test]
    fn a_retired_settings_env_and_config_channels_agree_on_whether_ignoring_it_is_unsafe() {
        for r in RETIRED_SETTINGS.iter().filter(|r| r.env.is_some()) {
            let config_ignores_any_value = r.leftover == LeftoverValue::Any;
            match r.env_policy {
                LeftoverPolicy::Warn => {
                    assert!(config_ignores_any_value, "{}: env warns but a config leftover can still refuse", r.key)
                }
                LeftoverPolicy::Refuse => {
                    assert!(!config_ignores_any_value, "{}: env refuses but any config leftover value passes", r.key)
                }
            }
        }
    }

    /// (#1323) A project-local `.darkmux/config.json` never shadows the user-scope config. `DARKMUX_HOME` is unset
    /// so the two scopes diverge.
    #[serial_test::serial]
    #[test]
    fn config_load_resolved_ignores_project_darkmux_shadow() {
        use std::env;
        let proj = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(proj.path().join(".darkmux")).unwrap();
        std::fs::write(
            proj.path().join(".darkmux").join("config.json"),
            r#"{"machine_id":"PROJECT-SHADOW-MUST-NOT-LOAD"}"#,
        )
        .unwrap();

        let prev_home = env::var("DARKMUX_HOME").ok();
        let prev_cwd = env::current_dir().unwrap();
        unsafe { env::remove_var("DARKMUX_HOME") };
        env::set_current_dir(proj.path()).unwrap();

        // Sanity: the project and user scopes diverge here.
        let auto = crate::paths::resolve(crate::paths::ResolveScope::ForceProject).config;
        let force_user = crate::paths::resolve(crate::paths::ResolveScope::ForceUser).config;
        let cfg = DarkmuxConfig::load_resolved();

        // Restore first so a failed assert cannot poison other serial tests.
        env::set_current_dir(prev_cwd).unwrap();
        match prev_home {
            Some(h) => unsafe { env::set_var("DARKMUX_HOME", h) },
            None => unsafe { env::remove_var("DARKMUX_HOME") },
        }

        assert_ne!(
            auto, force_user,
            "sanity: with a project .darkmux/ and no DARKMUX_HOME, the project scope must diverge from ForceUser"
        );
        // Under the project scope this would read the shadow; under `ForceUser` it never does.
        assert_ne!(
            cfg.machine_id.as_deref(),
            Some("PROJECT-SHADOW-MUST-NOT-LOAD"),
            "#1323: load_resolved must ignore a project-local .darkmux/config.json"
        );
    }

    /// Why: #2094.
    #[test]
    fn turn_delay_ms_visible_default_and_round_trips() {
        let cfg = DarkmuxConfig::with_defaults();
        assert_eq!(cfg.runtime.as_ref().unwrap().turn_delay_ms, Some(0));
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"turn_delay_ms\":0"), "visible in the serialized default: {json}");

        let populated = r#"{ "runtime": { "turn_delay_ms": 3000 } }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(populated).unwrap();
        assert_eq!(cfg.runtime.as_ref().unwrap().turn_delay_ms, Some(3000));
        let back: DarkmuxConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.runtime.unwrap().turn_delay_ms, Some(3000), "lossless round-trip");
    }

    /// `with_defaults()`: feature blocks present and off, scalar defaults explicit, `enabled` first in each block.
    #[test]
    fn with_defaults_is_full_visible_and_round_trips() {
        let cfg = DarkmuxConfig::with_defaults();
        let redis = cfg.redis.as_ref().unwrap();
        assert_eq!(redis.enabled, Some(false));
        assert_eq!(redis.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(redis.maxlen, Some(10_000));
        assert_eq!(cfg.audit.as_ref().unwrap().enabled, Some(false));
        assert_eq!(cfg.lms_bin.as_deref(), Some("lms"));
        assert!(cfg.dirs.is_none(), "dirs are derived → surfaced by doctor, not frozen");
        assert!(cfg.runtime.as_ref().unwrap().max_turns.is_none(), "uncapped, not defaulted");
        assert_eq!(
            cfg.runtime.as_ref().unwrap().feedback_injection,
            Some(true),
            "feedback_injection is config_access-backed as of #1548 → written visibly, default on"
        );
        let json = serde_json::to_string_pretty(&cfg).unwrap();
        assert!(
            json.find("\"enabled\"").unwrap() < json.find("\"host\"").unwrap(),
            "enabled must precede the connection knobs"
        );
        // Why: #933.
        assert_eq!(cfg.fleet.as_ref().unwrap().mode.as_deref(), Some("standalone"));
        // Why: #3035.
        assert!(!json.contains("\"remote\""), "no remote block is written: {json}");
        let back: DarkmuxConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.redis.as_ref().unwrap().enabled, Some(false));
        assert_eq!(back.audit.as_ref().unwrap().dir.as_deref(), Some("~/.darkmux/audit"));
        assert_eq!(back.fleet.as_ref().unwrap().mode.as_deref(), Some("standalone"));
    }

    /// The retired env vars nothing reads and whose loss changes nothing.
    const RETIRED_WARN_VARS: [&str; 8] = [
        "DARKMUX_REMOTE_STEP_BUDGET_POLICY",
        "DARKMUX_REMOTE_CONCURRENT_CAP",
        "DARKMUX_ACK_DIR",
        "DARKMUX_NOTEBOOK_DIR",
        "DARKMUX_RADIO_ROUTER_PROFILE",
        "DARKMUX_LOG",
        "DARKMUX_MACHINE_ROLLUP_ENABLED",
        "DARKMUX_MACHINE_ROLLUP_PERIOD_SECONDS",
    ];

    /// (#3035) Each retired `remote.*` setting is named with the `endpoints.<id>.limits.*` field that replaces it.
    #[test]
    fn the_remote_settings_are_retired_with_their_replacements() {
        let replacement = [
            ("remote.max_tokens_per_step", "DARKMUX_REMOTE_MAX_TOKENS_PER_STEP", "limits.tokens_per_dispatch"),
            ("remote.max_tokens_per_execution", "DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION", "limits.tokens_per_dispatch"),
            ("remote.step_budget_policy", "DARKMUX_REMOTE_STEP_BUDGET_POLICY", "limits.policy"),
            ("remote.concurrent_cap", "DARKMUX_REMOTE_CONCURRENT_CAP", "limits.concurrent_calls"),
        ];
        for (key, var, field) in replacement {
            let entry = RETIRED_SETTINGS.iter().find(|r| r.key == key).unwrap_or_else(|| panic!("{key} is not retired"));
            assert_eq!(entry.env, Some(var), "{key}");
            // Ignoring a spend cap removes it, so its env var is refused; the others warn.
            let spend_cap = field == "limits.tokens_per_dispatch";
            let want = if spend_cap { LeftoverPolicy::Refuse } else { LeftoverPolicy::Warn };
            assert_eq!(entry.env_policy, want, "{key}");
            assert!(entry.line.contains(field) && entry.line.contains("endpoints.<id>"), "{key}: {}", entry.line);
            let one = |k: &str| (k == var).then(|| "9".to_string());
            let found = retired_env_leftovers(&one);
            assert_eq!(found.len(), 1, "{var}: {found:?}");
            assert_eq!(found[0].policy, want, "{var}");
            assert!(found[0].line.contains(var) && found[0].line.contains(field), "{found:?}");
        }
        let block = RETIRED_SETTINGS.iter().find(|r| r.key == "remote").expect("the block is retired");
        assert!(block.line.contains("endpoints.<id>.limits"), "{}", block.line);
        let doc = serde_json::json!({ "remote": { "concurrent_cap": 2 } });
        let issues = crate::user_files::key_issues::<DarkmuxConfig>(&doc, &crate::user_files::config_retired);
        assert!(issues.iter().any(|i| i.to_string().contains("endpoints.<id>.limits")), "a leftover block is refused: {issues:?}");
    }

    #[test]
    fn retired_env_leftovers_are_found_in_the_env() {
        assert!(retired_env_leftovers(&|_| None).is_empty());
        let blank = |_: &str| Some("  ".to_string());
        assert!(retired_env_leftovers(&blank).is_empty(), "an empty env value reads as unset");
        let crew = |k: &str| (k == "DARKMUX_CREW_DIR").then(|| "/x".to_string());
        let found = retired_env_leftovers(&crew);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].line.contains("DARKMUX_CREW_DIR") && found[0].line.contains("DARKMUX_HOME"), "{found:?}");
        for var in RETIRED_WARN_VARS {
            let one = |k: &str| (k == var).then(|| "/x".to_string());
            let found = retired_env_leftovers(&one);
            assert_eq!(found.len(), 1, "{var} is a retired env var: {found:?}");
            assert!(found[0].line.contains(var), "{found:?}");
        }
    }

    /// Each leftover's policy is decided by whether ignoring it is safe.
    #[test]
    fn each_leftover_refuses_or_warns_by_whether_ignoring_it_is_safe() {
        let policy_of = |var: &str| {
            let one = |k: &str| (k == var).then(|| "/x".to_string());
            let found = retired_env_leftovers(&one);
            assert_eq!(found.len(), 1, "{var}: {found:?}");
            (found[0].policy, found[0].line.clone())
        };
        for var in ["DARKMUX_CREW_DIR", "DARKMUX_REMOTE_MAX_TOKENS_PER_STEP", "DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION"] {
            let (policy, line) = policy_of(var);
            assert_eq!(policy, LeftoverPolicy::Refuse, "{var}");
            assert!(line.contains("is refused"), "{line}");
        }
        for var in RETIRED_WARN_VARS {
            let (policy, line) = policy_of(var);
            assert_eq!(policy, LeftoverPolicy::Warn, "{var}");
            assert!(line.contains("is ignored"), "{line}");
        }
    }

    /// Why: #2914.
    #[test]
    fn radio_router_profile_is_removed_and_a_leftover_lands_in_extras() {
        let cfg = DarkmuxConfig::with_defaults();
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(!json.contains("router_profile"), "with_defaults must not write the removed key: {json}");
        assert!(json.contains("answerer_profile"), "the answering seat's knob stays: {json}");

        let old: DarkmuxConfig =
            serde_json::from_str(r#"{"schema_version":"1.27","radio":{"router_profile":"radio","answerer_profile":""}}"#)
                .unwrap();
        let radio = old.radio.as_ref().unwrap();
        assert_eq!(radio.extras.get("router_profile").and_then(|v| v.as_str()), Some("radio"), "lenient-on-read");
        assert_eq!(radio.answerer_profile.as_deref(), Some(""));
    }

    /// Why: #1475.
    #[test]
    fn role_profiles_map_visible_default_and_round_trips() {
        let cfg = DarkmuxConfig::with_defaults();
        assert_eq!(
            cfg.role_profiles.as_ref().map(|m| m.is_empty()),
            Some(true),
            "with_defaults writes a visible empty role_profiles map"
        );
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"role_profiles\":{}"), "empty map serializes visible, got: {json}");

        let populated = r#"{
            "role_profiles": {
                "probe-high": "qwen27b",
                "probe-mid": "devstral",
                "probe-low": "qwen4b",
                "judge": "qwen35b",
                "verify": "qwen35b"
            }
        }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(populated).unwrap();
        let map = cfg.role_profiles.as_ref().unwrap();
        assert_eq!(map.get("judge").map(String::as_str), Some("qwen35b"));
        assert_eq!(map.get("verify").map(String::as_str), Some("qwen35b"), "many roles -> one profile");
        assert_eq!(map.get("probe-low").map(String::as_str), Some("qwen4b"));
        let back: DarkmuxConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.role_profiles, cfg.role_profiles, "lossless round-trip");

        let cfg: DarkmuxConfig = serde_json::from_str(r#"{ "machine_id": "x" }"#).unwrap();
        assert!(cfg.role_profiles.is_none(), "absent role_profiles is None, not a brick");
    }

    /// Why: #2093.
    #[test]
    fn hooks_config_visible_default_and_round_trips() {
        let cfg = DarkmuxConfig::with_defaults();
        let hooks = cfg.hooks.as_ref().expect("hooks block is written visible");
        assert_eq!(hooks.enabled, Some(false));
        assert_eq!(hooks.outbox_dir.as_deref(), Some("~/.darkmux/hooks"));
        assert_eq!(hooks.rules.as_ref().map(|r| r.is_empty()), Some(true));
        // Why: #2093.
        assert_eq!(hooks.max_outbox_mb, Some(256), "default hard cap is visible in the written config");

        let json = serde_json::to_string_pretty(&cfg).unwrap();
        assert!(json.contains("\"hooks\""), "hooks block visible in serialized config");
        assert!(json.contains("\"rules\": []"), "empty rules array is VISIBLE, not omitted: {json}");
        assert!(
            json.find("\"hooks\"").unwrap() > 0
                && json[json.find("\"hooks\"").unwrap()..].find("\"enabled\"").unwrap()
                    < json[json.find("\"hooks\"").unwrap()..].find("\"outbox_dir\"").unwrap(),
            "enabled precedes outbox_dir within the hooks block"
        );

        let populated = r#"{
            "hooks": {
                "enabled": true,
                "outbox_dir": "~/.darkmux/hooks",
                "rules": [
                    { "match": { "action": "crawl.*" }, "http": "http://127.0.0.1:8790/events" },
                    { "match": { "action": "dispatch.error", "session_id": "abc" }, "http": "http://localhost:9000/alerts" }
                ]
            }
        }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(populated).unwrap();
        let hooks = cfg.hooks.as_ref().unwrap();
        assert_eq!(hooks.enabled, Some(true));
        let rules = hooks.rules.as_ref().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].http.as_deref(), Some("http://127.0.0.1:8790/events"));
        assert_eq!(rules[0].r#match.as_ref().unwrap().action.as_deref(), Some("crawl.*"));
        assert_eq!(rules[1].r#match.as_ref().unwrap().session_id.as_deref(), Some("abc"));
        let back: DarkmuxConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.hooks.as_ref().unwrap().rules.as_ref().unwrap().len(), 2);

        let cfg: DarkmuxConfig = serde_json::from_str(r#"{ "machine_id": "x" }"#).unwrap();
        assert!(cfg.hooks.is_none(), "absent hooks block is None, not a brick");
    }

    /// An unknown `hooks` sub-field overflows into `extras` (contract 7).
    #[test]
    fn hooks_config_unknown_field_overflows_to_extras() {
        let json = r#"{ "hooks": { "enabled": false, "future_field": 42 } }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(json).unwrap();
        let hooks = cfg.hooks.as_ref().unwrap();
        assert_eq!(hooks.extras.get("future_field"), Some(&serde_json::json!(42)));
    }

    /// Why: #933.
    #[test]
    fn fleet_mode_parse_and_roundtrip() {
        assert_eq!(FleetMode::parse("hub"), Some(FleetMode::Hub));
        assert_eq!(FleetMode::parse("  PEER "), Some(FleetMode::Peer));
        assert_eq!(FleetMode::parse("standalone"), Some(FleetMode::Standalone));
        assert_eq!(FleetMode::parse("hubb"), None, "typo → None, not silently standalone");
        assert_eq!(FleetMode::default(), FleetMode::Standalone);
        for m in [FleetMode::Standalone, FleetMode::Hub, FleetMode::Peer] {
            assert_eq!(FleetMode::parse(m.as_str()), Some(m));
        }
    }

    /// A typo'd `fleet.mode` does not fail the whole-config parse. Why: #933.
    #[test]
    fn bad_fleet_mode_does_not_brick_config() {
        let json = r#"{ "machine_id": "x", "fleet": { "mode": "hubb" } }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.machine_id.as_deref(), Some("x"), "other fields still parse");
        assert_eq!(cfg.fleet.as_ref().unwrap().mode.as_deref(), Some("hubb"), "raw token preserved for doctor");
        assert_eq!(FleetMode::parse(cfg.fleet.unwrap().mode.as_deref().unwrap()), None);
    }

    /// Default serializes to `{}` and round-trips empty.
    #[test]
    fn default_round_trips_empty() {
        let cfg = DarkmuxConfig::default();
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(json, "{}");
        let back: DarkmuxConfig = serde_json::from_str(&json).unwrap();
        assert!(back.machine_id.is_none());
        assert!(back.redis.is_none());
        assert!(back.dirs.is_none());
        assert!(back.runtime.is_none());
        assert!(back.extras.is_empty());
    }

    #[test]
    fn full_shape_round_trips() {
        let json = r#"{
            "schema_version": "1.0",
            "machine_id": "studio",
            "lms_bin": "/usr/local/bin/lms",
            "lmstudio_url": "http://localhost:1234",
            "dirs": { "flows": "~/dm/flows" },
            "redis": { "host": "100.64.0.2", "port": 6379, "stream": "darkmux:flow", "maxlen": 10000 },
            "runtime": { "inactivity_timeout_seconds": 600, "max_turns": 40, "strict_selection": true },
            "serve": { "token_keychain": true, "read_auth": true }
        }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.machine_id.as_deref(), Some("studio"));
        assert_eq!(cfg.redis.as_ref().unwrap().host.as_deref(), Some("100.64.0.2"));
        assert_eq!(cfg.redis.as_ref().unwrap().port, Some(6379));
        assert_eq!(cfg.dirs.as_ref().unwrap().flows.as_deref(), Some("~/dm/flows"));
        assert_eq!(cfg.runtime.as_ref().unwrap().max_turns, Some(40));
        assert_eq!(cfg.runtime.as_ref().unwrap().strict_selection, Some(true));
        // Why: #881, #2988.
        assert_eq!(cfg.serve.as_ref().unwrap().token_keychain, Some(true));
        assert_eq!(cfg.serve.as_ref().unwrap().read_auth, Some(true));
        let round = serde_json::to_string(&cfg).unwrap();
        let back: DarkmuxConfig = serde_json::from_str(&round).unwrap();
        assert_eq!(back.machine_id, cfg.machine_id);
        assert_eq!(back.redis.as_ref().unwrap().port, Some(6379));
    }

    /// A pre-1.8 config's removed `orchestrator` key lands in `extras`. Why: #1758.
    #[test]
    fn old_config_with_removed_orchestrator_field_still_loads() {
        let json = r#"{
            "schema_version": "1.7",
            "machine_id": "studio",
            "orchestrator": "claude-code",
            "lms_bin": "lms"
        }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.machine_id.as_deref(), Some("studio"), "sibling fields still parse");
        assert_eq!(cfg.lms_bin.as_deref(), Some("lms"), "sibling fields still parse");
        assert_eq!(
            cfg.extras.get("orchestrator").and_then(|v| v.as_str()),
            Some("claude-code"),
            "the removed field lands in extras, not a typed slot or a parse error"
        );
    }

    /// Unknown top-level keys land in `extras` and re-serialize flat; Redis has no password field.
    #[test]
    fn unknown_keys_land_in_extras_and_reserialize_flat() {
        let json = r#"{ "machine_id": "x", "future_knob": 7, "nested_future": {"a": 1} }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.machine_id.as_deref(), Some("x"));
        assert_eq!(cfg.extras.get("future_knob").and_then(|v| v.as_u64()), Some(7));
        let out: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        let obj = out.as_object().unwrap();
        assert!(!obj.contains_key("extras"), "extras must flatten, not nest");
        assert!(obj.contains_key("future_knob"), "unknown key re-serializes flat");
    }

    #[test]
    fn redis_password_is_not_a_typed_field() {
        // A stray `redis.password` lands in the sub-struct's `extras`, never a typed slot.
        let json = r#"{ "redis": { "host": "h", "password": "leaked" } }"#;
        let cfg: DarkmuxConfig = serde_json::from_str(json).unwrap();
        let redis = cfg.redis.unwrap();
        assert_eq!(redis.host.as_deref(), Some("h"));
        assert!(redis.extras.contains_key("password"), "password is overflow, not typed");
    }

    /// A file the gate refuses is not usable; a missing one is. Why: #3770.
    #[test]
    fn only_a_text_the_gate_passes_is_usable() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("config.json");
        let usable = || DarkmuxConfig::text_is_usable(DarkmuxConfig::load_with_text(&path).1.as_deref());
        assert!(usable(), "missing");
        for (text, want) in [("{}", true), (r#"{"redis": {"port": 6379}}"#, true), (r#"{"redis": {"port": "x"}}"#, false), (r#"{"redis": {"prot": 6379}}"#, false), ("{", false)] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(usable(), want, "{text}");
        }
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(!usable(), "not text");
        assert_eq!(DarkmuxConfig::load_with_text(tmp.path()).1, None, "a folder cannot be read");
    }

    #[test]
    fn load_from_missing_file_is_default() {
        let cfg = DarkmuxConfig::load_from(Path::new("/nonexistent/darkmux/config.json"));
        assert!(cfg.machine_id.is_none());
        assert!(cfg.extras.is_empty());
    }

    #[test]
    fn load_from_malformed_file_is_default_not_panic() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "{ not valid json").unwrap();
        let cfg = DarkmuxConfig::load_from(tmp.path());
        assert!(cfg.machine_id.is_none(), "malformed config falls back to default, never panics");
    }
}
