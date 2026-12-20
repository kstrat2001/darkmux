//! (#937) `darkmux config set/get/list` — a convenience reader/writer over
//! `~/.darkmux/config.json` so the network-health remediation blocks (#932/#934)
//! can promise copy-pasteable fixes (`darkmux config set redis.host <addr>`)
//! instead of "hand-edit the JSON." Operator-owned file; this just saves the
//! hand-edit step (sovereignty #44 — read + propose, the operator can still edit
//! by hand and `config list`/`doctor` explain what's set).
//!
//! `set` validates the dotted key against a registry (a typo is surfaced, never
//! silently written) and coerces the value to the field's type. **Secrets are
//! NOT config** (the Redis password + serve token live in the macOS Keychain) —
//! `set` refuses the known secret keys and points at the `security` form.

use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use darkmux_types::config::DarkmuxConfig;
use darkmux_types::config_enum::{self, EnumSetting};
use darkmux_types::paths::{ResolveScope, resolve};
use serde_json::Value;
use std::path::Path;

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Set a config key (dotted path) to a value, e.g.
    /// `darkmux config set redis.host 100.64.0.2`,
    /// `darkmux config set fleet.mode hub`, or
    /// `darkmux config set role_profiles.code-reviewer qwen35b` (bind a role to
    /// a profile). The role must be one `darkmux role list` shows and the
    /// profile one the registry defines: either refused names the closest,
    /// and nothing is written. An empty value clears a binding, whatever its
    /// role.
    ///
    /// With no VALUE, prints what the key accepts: for an enum-valued key,
    /// every valid value with its meaning.
    #[command(after_long_help = config_enum::help_block())]
    Set {
        /// Dotted config key (e.g. `redis.host`, `fleet.mode`,
        /// `runtime.strict_selection`, `role_profiles.<role-id>`).
        key: String,
        /// The value. Coerced to the key's type (bool/number/string); an
        /// enum-valued key accepts only its listed values. Omit it to list
        /// what the key accepts.
        value: Option<String>,
    },
    /// Print a key's value as stored in config.json (the durable setting).
    /// `darkmux doctor` shows the fully RESOLVED value with provenance
    /// (env > config.json > built-in default).
    Get {
        /// Dotted config key.
        key: String,
    },
    /// Print the full config.json (the durable settings on this machine),
    /// then, at a terminal (on stderr, so the JSON on stdout stays
    /// parseable), every enum-valued setting with its valid values and
    /// their meanings.
    #[command(after_long_help = config_enum::help_block())]
    List,
}

/// The scalar type of a settable value — drives parsing the operator's string
/// arg into the right JSON scalar and validating it.
#[derive(Clone, Copy)]
enum Ty {
    Str,
    Bool,
    Uint,
    Float,
    /// (#2947) A value of a registered enum setting
    /// (`darkmux_types::config_enum::ENUM_SETTINGS`). The ONLY way `config
    /// set` constrains a string to a token set: there is no per-enum
    /// variant, so a key cannot be validated here without being in the
    /// registry, which is what gives it the preflight refusal, the doctor
    /// Fail and the help listing too. (Replaces the per-enum `FleetMode`,
    /// `IdentityProvider`, `DetectionPolicy` and `ThermalState` variants,
    /// each of which duplicated its own value list.)
    Enum(&'static EnumSetting),
    /// (#1685) Comma-separated list of non-empty, trimmed strings, coerced
    /// to a JSON array — `darkmux config set cmd.allowed pr-list,pr-merge`.
    /// REPLACES the whole array (there is no incremental add); an empty
    /// string clears it to `[]`.
    StrList,
    /// (#2093) The value is parsed as raw JSON and stored verbatim — for a
    /// field too structured for any scalar `Ty` (`hooks.rules`: an array of
    /// `{match: {...}, http: "..."}` objects). Any syntactically valid JSON
    /// is accepted here; SEMANTIC validation (a non-loopback URL, an empty
    /// match) is `HookSink`/`darkmux doctor`'s job, per the config-leniency
    /// contract (registry entry 7 — validation at resolution/consumption,
    /// never the hot load path).
    Json,
}

/// Every settable dotted key + its type — THE contract for `config set`. A key
/// not listed here is rejected with a suggestion (typo-surfacing). Drift-guarded
/// by `every_with_defaults_key_is_settable` so a new visible config field can't
/// silently become un-settable. Secrets are deliberately absent (see
/// `SECRET_KEYS`); `schema_version` is managed, not operator-set.
///
/// (#1475 packet 1) The `role_profiles` map is NOT listed here — its keys are
/// dynamic (`role_profiles.<role-id>`, one per role the operator binds), so
/// `key_type` recognizes that prefix directly. `with_defaults` writes it as an
/// empty `{}` (no leaves), so the settable-keys drift guard is unaffected.
const KEYS: &[(&str, Ty)] = &[
    ("machine_id", Ty::Str),
    ("lms_bin", Ty::Str),
    ("engines.tensorfold.bin", Ty::Str),
    ("engines.flint.bin", Ty::Str),
    ("default_engine", Ty::Str),
    // (#3827) A URL with its scheme, checked before it is written
    // (`check_lmstudio_url`).
    ("lmstudio_url", Ty::Str),
    ("redis.enabled", Ty::Bool),
    ("redis.host", Ty::Str),
    ("redis.port", Ty::Uint),
    ("redis.db", Ty::Uint),
    ("redis.stream", Ty::Str),
    ("redis.maxlen", Ty::Uint),
    ("redis.telemetry_maxlen", Ty::Uint),
    ("audit.enabled", Ty::Bool),
    ("audit.dir", Ty::Str),
    ("runtime.inactivity_timeout_seconds", Ty::Uint),
    ("runtime.model_load_timeout_seconds", Ty::Uint),
    // (#2361) The bound on a step's own shell command — mods.gate's
    // test_command, procedural.shell.
    ("runtime.step_command_timeout_seconds", Ty::Uint),
    // (#2678) The run-level wall-clock bound on `mission launch` as a
    // whole — `0` (the default) means unbounded.
    ("runtime.mission_wall_clock_timeout_seconds", Ty::Uint),
    // (#2394) How many dispatch-free steps run at once — its own ceiling,
    // never the hosted-endpoint cap.
    ("runtime.dispatch_free_concurrency", Ty::Uint),
    // (#2772) Override for the per-resident-instance LOCAL model dispatch
    // cap — absent means "derive it live from the instance's own declared
    // PARALLEL" (see `config_access::local_dispatch_concurrency`'s doc).
    // #2195's caution again: a new runtime knob missing from THIS registry
    // is settable nowhere.
    ("runtime.local_dispatch_concurrency", Ty::Uint),
    ("runtime.max_turns", Ty::Uint),
    ("runtime.max_tokens", Ty::Uint),
    ("runtime.max_tokens_per_call", Ty::Uint),
    ("runtime.reasoning_checkpoint_interval_tokens", Ty::Uint),
    // (#2171) The GENERATION check-in — bounds every call that does NOT
    // carry the reasoning bound above, not just reasoning ones.
    ("runtime.generation_checkpoint_interval_tokens", Ty::Uint),
    // (#2190) Per-dispatch budget for intra-turn stall recoveries — see
    // #2195's caution: this registry has broken main TWICE by a new
    // runtime knob being forgotten here.
    ("runtime.max_stall_recoveries", Ty::Uint),
    ("runtime.strict_selection", Ty::Bool),
    ("runtime.feedback_injection", Ty::Bool),
    ("runtime.default_role", Ty::Str),
    ("runtime.check_updates", Ty::Bool),
    ("runtime.daemon_cors_origins", Ty::Str),
    ("runtime.injected_context_fraction", Ty::Float),
    // (#1698 Packet B2) The `darkmux acp` process's idle self-exit budget.
    ("runtime.acp_idle_exit_minutes", Ty::Uint),
    // (#2094) The global inter-turn rest, in milliseconds, the internal
    // runtime sleeps between inference turns on every LOCAL dispatch.
    ("runtime.turn_delay_ms", Ty::Uint),
    // (#2107, #1833) Cadence of `darkmux serve`'s daemon-side continuous
    // host sampler feeding the machine stats drawer. `0` disables it.
    ("runtime.host_sampler_interval_ms", Ty::Uint),
    // (#2928) The live channel's cadence; `0` is off, clamped 100..=1000.
    ("runtime.live_sample_ms", Ty::Uint),
    // (#2653) Retention window, in hours, for
    // `<darkmux-home>/liveness/<pid>.log` per-dispatch heartbeat files
    // (`darkmux_types::dispatch_liveness`). `0` disables pruning entirely
    // (the same zero-means-off convention as `host_sampler_interval_ms`
    // above and `redis.maxlen` below — never "retain nothing").
    ("runtime.liveness_retention_hours", Ty::Uint),
    // (5.0) Informational stderr lines on an interactive terminal; see
    // `darkmux_types::diagnostics`.
    ("runtime.verbose", Ty::Bool),
    // (#3275) A string: a bare uid stays `"1000"`, the field is a string.
    ("runtime.container_user", Ty::Str),
    ("runtime.tests_on_host", Ty::Bool),
    // (#3112) A string in Docker's size syntax (`4g`), checked before it
    // is written (`check_sandbox_memory`).
    ("sandbox.memory", Ty::Str),
    // (#2110/#2109) The thermal governor + breaker's tuning block —
    // see `ThermalConfig`'s own doc. (#2947) The enum-valued keys
    // (`runtime.detection.degeneracy.policy`, `runtime.thermal.pause_at` /
    // `resume_at`, `fleet.mode`, `fleet.identity.provider`) are NOT listed
    // here: `key_type` resolves them from `config_enum::ENUM_SETTINGS`.
    ("runtime.thermal.enabled", Ty::Bool),
    ("runtime.thermal.resume_hold_ms", Ty::Uint),
    ("runtime.thermal.max_pause_ms", Ty::Uint),
    ("runtime.thermal.min_cpu_speed_limit_pct", Ty::Uint),
    ("runtime.thermal.speed_limit_hold_samples", Ty::Uint),
    // (#2774) Tiers 2-4 of the operator's thermal escalation ladder — see
    // `ThermalConfig`'s own field docs.
    ("runtime.thermal.duty_delay_ms", Ty::Uint),
    ("runtime.thermal.ratchet_factor", Ty::Uint),
    ("runtime.thermal.episode_threshold", Ty::Uint),
    ("runtime.thermal.tier4_enabled", Ty::Bool),
    // (#2916) Fleet work submission (`fleet.identity.provider` is an enum
    // setting, resolved from the registry). `fleet.accept_work.*` is deliberately
    // NOT here: an allow-list entry's `node_id` is resolved through the
    // identity provider by `darkmux machine trust`, never typed, so the map
    // has no `config set` form at all.
    ("fleet.identity.bin", Ty::Str),
    ("fleet.listener.enabled", Ty::Bool),
    ("fleet.listener.port", Ty::Uint),
    // (#3022) What a fleet hub hands to machines with no setting of their
    // own; meaningful on the hub only.
    ("fleet.defaults.radio.answerer_profile", Ty::Str),
    // (#2706) The battery-charge gate. Two separate booleans, one per
    // decision (start vs in-flight) — see `PowerConfig`'s own doc for why
    // that is not one mode. A machine with no battery is never gated by
    // any of them.
    ("power.min_battery_pct", Ty::Uint),
    ("power.refuse_start_below_min", Ty::Bool),
    ("power.pause_running_below_min", Ty::Bool),
    // (#1230 Packet 5) `mission status`'s stale-active drift threshold.
    ("mission.stale_active_days", Ty::Uint),
    // (#1698 Packet B2) The radio interpreter's staffing + persona knobs.
    // (#2914) `radio.router_profile` is gone: the routing seat runs on the
    // machine's utility model, never on a profile.
    ("radio.answerer_profile", Ty::Str),
    ("radio.humor", Ty::Uint),
    ("dirs.flows", Ty::Str),
    ("dirs.audit", Ty::Str),
    ("dirs.skills", Ty::Str),
    ("dirs.templates", Ty::Str),
    ("dirs.identity", Ty::Str),
    ("dirs.fleet_file", Ty::Str),
    // (#1585) The drift guard `every_with_defaults_key_is_settable` cannot
    // catch an omission here: it walks `with_defaults()`, where `dirs` is
    // `None`, so no `dirs.*` key is ever checked. Adding a `DirsConfig` field
    // means adding it HERE by hand, or the tier exists in the resolver and is
    // unreachable from `config set`/`get`.
    ("dirs.lab", Ty::Str),
    // (#2265) The finding-record store — see `DirsConfig::findings`.
    ("dirs.findings", Ty::Str),
    // (#2265) The mod-record store — see `DirsConfig::mods`.
    ("dirs.mods", Ty::Str),
    // (#1685) The `gh`-verb allowlist gate — see `CmdConfig`'s own doc.
    ("cmd.enabled", Ty::Bool),
    ("cmd.allowed", Ty::StrList),
    // The profiles a paired client app may run on — see `ClientsConfig`.
    ("clients.profiles", Ty::StrList),
    // Whether a paired app may start a live preview — see `ClientsPreviewConfig`.
    ("clients.preview.enabled", Ty::Bool),
    // (#3459) How long a preview no app asks about runs — see `ClientsPreviewConfig`.
    ("clients.preview.idle_minutes", Ty::Uint),
    // (#3544) How a pairing is approved — see `ClientsPairingConfig`.
    ("clients.pairing.verified_teams", Ty::StrList),
    ("clients.pairing.dialog", Ty::Bool),
    // (#2093) The flow-record hook sink — see `HooksConfig`'s own doc.
    // `hooks.rules` is deliberately NOT a per-field-settable structure (a
    // rule is an object, not a scalar) — it's settable only as a whole,
    // via raw JSON (`Ty::Json`). An operator wiring up their first rule by
    // hand-editing `~/.darkmux/config.json` is the expected path; `config
    // set hooks.rules '[...]'` covers the scriptable case.
    ("hooks.enabled", Ty::Bool),
    ("hooks.outbox_dir", Ty::Str),
    ("hooks.rules", Ty::Json),
    // (#2183) jq transform bounds — a runaway or oversized adapter output is a
    // TERMINAL per-line failure, so both caps are operator-tunable like every other
    // hooks knob rather than living only in code.
    ("hooks.jq_timeout_ms", Ty::Uint),
    ("hooks.jq_max_output_bytes", Ty::Uint),
    // (#2093 merge-gate finding 5) The hard cap on undelivered bytes per
    // rule, in MiB — see `HooksConfig::max_outbox_mb`'s own doc.
    ("hooks.max_outbox_mb", Ty::Uint),
    // (#2765) Where the daemon listens — and where every client looks for
    // it. `Ty::Uint` like `redis.port`: a value past 65535 fails the
    // `DarkmuxConfig` re-parse `set_at` runs before writing, so it is
    // refused rather than written. `serve.token` is NOT here — it is a
    // secret, and `SECRET_KEYS` above refuses it with the Keychain form.
    ("serve.port", Ty::Uint),
    ("serve.bind", Ty::Str),
    ("serve.token_keychain", Ty::Bool),
    ("serve.read_auth", Ty::Bool),
];

/// Keys that are deliberately NOT config — a secret that lives in the macOS
/// Keychain. `set` refuses them with the `security` form instead of a generic
/// "unknown key", so the operator learns where the secret actually goes.
const SECRET_KEYS: &[(&str, &str)] = &[
    ("redis.password", "darkmux-redis"),
    ("redis.requirepass", "darkmux-redis"),
    ("serve.token", "darkmux-serve-token"),
    ("runtime.serve_token", "darkmux-serve-token"),
];

/// Returns the process exit code: `0`, or `2` for `config set <key>` with
/// no value (it describes the key, and still fails a script that forgot the
/// value, as the old missing-argument usage error did; #2947 review C7).
pub fn run(cmd: ConfigCmd) -> Result<i32> {
    // `darkmux config get/set/list` operates on the user-scope config.json,
    // matching `DarkmuxConfig::load_resolved`. Config is user/machine-level;
    // there is no per-project config.
    let path = resolve(ResolveScope::ForceUser).config;
    match cmd {
        ConfigCmd::Set { key, value: Some(value) } => {
            let msg = set_at(&path, &key, &value)?;
            println!("{msg}");
        }
        ConfigCmd::Set { key, value: None } => {
            println!("{}", describe_key_at(&path, &key)?);
            eprintln!("darkmux config set: no value given for `{key}` (nothing was written)");
            return Ok(2);
        }
        ConfigCmd::Get { key } => {
            println!("{}", get_warned(&path, &key)?);
        }
        ConfigCmd::List => {
            // (5.0) The console's config-list panel, for a viewer that is not
            // this machine: values that name an address, a path, a URL, a
            // credential pointer or the execution surface are withheld.
            let listed = list_warned(&path, darkmux_types::panel_audience::remote())?;
            println!("{listed}");
            // (#2947) stderr, so `darkmux config list | jq` still parses,
            // and only for a person at a terminal: the serve daemon's
            // config-list console panel keeps the last stderr lines and
            // shows them as a warning (review C5).
            if show_value_help_on_list(
                std::io::IsTerminal::is_terminal(&std::io::stderr()),
                std::env::var_os("DARKMUX_PANEL").is_some(),
            ) {
                eprintln!("\n{}", config_enum::help_block());
            }
        }
    }
    Ok(0)
}

fn warn_about_duplicates(path: &Path) {
    if let Some(warning) = duplicate_warning_at(path) {
        eprintln!("warning: {warning}");
    }
}

/// `config get`: [`get_at`], after the duplicate-key warning.
fn get_warned(path: &Path, key: &str) -> Result<String> {
    warn_about_duplicates(path);
    get_at(path, key)
}

/// `config list`: [`list_for`], after the duplicate-key warning.
fn list_warned(path: &Path, remote: bool) -> Result<String> {
    warn_about_duplicates(path);
    list_for(path, remote)
}

/// Look up a key's type, or `None` if it isn't a known settable key. Static
/// keys come from `KEYS`; the `role_profiles.<role-id>` map (#1475 packet 1) is
/// DYNAMIC — any single `role_profiles.<role-id>` segment is a settable string
/// (the bound profile name). Only the SHAPE is validated here (one level:
/// `role_profiles.<role> -> <profile>`); that the role and the profile exist
/// is checked by `set_at` before it writes ([`check_role_binding`]), and by
/// `darkmux doctor` for a file edited by hand.
fn key_type(key: &str) -> Option<Ty> {
    if let Some(role) = key.strip_prefix("role_profiles.") {
        // Exactly one more segment — reject a blank role (`role_profiles.`) or a
        // deeper path (`role_profiles.a.b`); the map is role -> profile name.
        return (!role.is_empty() && !role.contains('.')).then_some(Ty::Str);
    }
    // Scalar enum settings only: a per-item one (`hooks.rules[].match.
    // level`) has no `config set` key of its own; it is validated when
    // `hooks.rules` is set as a whole (see `set_at`).
    if let Some(setting) = config_enum::setting(key).filter(|s| !s.is_per_item()) {
        return Some(Ty::Enum(setting));
    }
    KEYS.iter().find(|(k, _)| *k == key).map(|(_, t)| *t)
}

/// (#2947 review C5) Whether `config list` prints the enum value help on
/// stderr: only to a terminal, and never under a console panel.
fn show_value_help_on_list(stderr_is_tty: bool, under_panel: bool) -> bool {
    stderr_is_tty && !under_panel
}

/// Every statically settable key with its type: `KEYS` plus the enum
/// settings the registry owns (#2947). The dynamic `role_profiles.<role>`
/// map is not enumerable and is not included.
fn all_keys() -> Vec<(&'static str, Ty)> {
    KEYS.iter()
        .copied()
        .chain(config_enum::ENUM_SETTINGS.iter().filter(|s| !s.is_per_item()).map(|s| (s.key, Ty::Enum(s))))
        .collect()
}

/// (#2947) `darkmux config set <key>` with no value: what the key accepts
/// and what is stored. For an enum-valued key, every valid value with its
/// meaning, the env var that overrides it, and the shipped default.
fn describe_key_at(path: &Path, key: &str) -> Result<String> {
    let Some(ty) = key_type(key) else {
        bail!("unknown config key `{key}`{}", suggestion(key));
    };
    let stored_value = load_object(path).ok().and_then(|root| get_path(&root, key).cloned());
    let stored = stored_value.as_ref().map(|v| v.to_string()).unwrap_or_else(|| "(unset)".to_string());
    Ok(match ty {
        Ty::Enum(s) => {
            // (#2947 review C7) A stored value that is not one of the values
            // is said to be so here, not just echoed.
            let stored = match stored_value.as_ref() {
                Some(Value::String(raw)) if s.canonical(raw).is_none() => match s.renamed(raw) {
                    // (#2947 review C-f) Name the replacement, as doctor does.
                    Some(new) => format!(
                        "{stored} - not a valid value: `{}` was renamed to `{new}` in 5.0",
                        raw.trim().to_ascii_lowercase()
                    ),
                    None => format!("{stored} - not a valid value; runs that read it refuse to start"),
                },
                Some(v) if !v.is_string() => format!("{stored} - not a valid value (not a string)"),
                _ => stored,
            };
            let env = s.env.map(|e| format!("\n  env override: {e}")).unwrap_or_default();
            format!(
                "`{key}` takes one of these values ({}):\n{}\n  stored in config.json: {stored}{env}\n  \
                 set it with: darkmux config set {key} <value>",
                s.kind,
                s.values_help("    ")
            )
        }
        other => format!(
            "`{key}` takes {}.\n  stored in config.json: {stored}\n  set it with: darkmux config set {key} <value>",
            match other {
                Ty::Str => "a string",
                Ty::Bool => "a boolean (true/false, 1/0, yes/no, on/off)",
                Ty::Uint => "a non-negative integer",
                Ty::Float => "a number",
                Ty::StrList => "a comma-separated list",
                Ty::Json => "a JSON value",
                Ty::Enum(_) => unreachable!("handled above"),
            }
        ),
    })
}

/// The keys `config set` refuses by name, each with its own remedy: a
/// secret (the Keychain form), a retired key (what replaced it), the one
/// role the dynamic map does not take, and `fleet.accept_work.*` (the
/// command that writes it).
fn refuse_unsettable_key(key: &str) -> Result<()> {
    if let Some((_, item)) = SECRET_KEYS.iter().find(|(k, _)| *k == key) {
        bail!(
            "`{key}` is a secret and never lives in config.json — store it in the macOS Keychain:\n  \
             security add-generic-password -U -a \"$USER\" -s {item} -w <value>"
        );
    }
    // A retired or renamed key names what replaced it, never a near-miss guess.
    if let Some(line) = darkmux_types::user_files::config_retired(key) {
        bail!("`{key}`: {line}");
    }
    // (#2914) The one role id the dynamic map refuses: radio routing runs on
    // the machine's utility model (`internal.utility`), not on a profile, so
    // a binding for it could never be honored and would only look like one.
    if key == "role_profiles.radio-router" {
        bail!(
            "`role_profiles.radio-router` has no effect: radio routing runs on the machine's \
             utility model, declared once as `internal.utility` in ~/.darkmux/profiles.json, \
             never on a profile. Set that binding instead (`darkmux doctor` shows it). A leftover \
             `radio-router` entry is removed by hand, from the `role_profiles` block in \
             ~/.darkmux/config.json (no `config` verb removes a binding). The answering seat is \
             still a profile binding: `role_profiles.radio-host`. (#2914)"
        );
    }
    if let Some(remedy) = accept_work_remedy(key) {
        bail!("{remedy}");
    }
    Ok(())
}

/// Set `key` to `value` in the config.json at `path`, returning the operator
/// confirmation line. Pure-ish (file IO only) so tests drive it with a temp path.
pub(crate) fn set_at(path: &Path, key: &str, value: &str) -> Result<String> {
    refuse_unsettable_key(key)?;
    let Some(ty) = key_type(key) else {
        bail!("unknown config key `{key}`{}", suggestion(key));
    };
    // Flatten the parse detail into ONE message (anyhow's Display shows only the
    // top context), so the operator always sees the specific hint —
    // "invalid value for `fleet.mode`: invalid fleet.mode `hubb` — valid: …".
    let parsed = parse_value(ty, value).map_err(|e| anyhow!("invalid value for `{key}`: {e}"))?;
    check_value(key, value)?;

    let mut root = load_object_for_write(path)?;
    set_path(&mut root, key, parsed.clone());

    // Sanity: the result must still deserialize as a DarkmuxConfig (it will —
    // every key maps to a typed field of the right type), so a write can never
    // produce a config the loader would reject.
    let parsed_cfg = serde_json::from_value::<DarkmuxConfig>(root.clone())
        .context("the resulting config.json would not parse — aborting the write")?;
    // (#2947 review C2) A structured key that carries enum-valued fields
    // (`hooks.rules` and its `match.level` / `match.category`) is checked
    // against every per-item registry entry under it, so a typo is refused
    // here rather than silently matching nothing.
    let bad: Vec<String> = config_enum::ENUM_SETTINGS
        .iter()
        .filter(|s| s.is_per_item() && s.key.starts_with(&format!("{key}[].")))
        .flat_map(|s| config_enum::bad_in(s, &parsed_cfg, |_| None))
        .map(|b| format!("{}. {}", b.summary(), b.valid_line()))
        .collect();
    if !bad.is_empty() {
        bail!("invalid value for `{key}`:\n  {}", bad.join("\n  "));
    }

    let pretty = serde_json::to_string_pretty(&root).context("serializing config.json")?;
    std::fs::write(path, pretty + "\n").with_context(|| format!("writing {}", path.display()))?;
    Ok(format!(
        "set `{key}` = {parsed} in {}\n{RESTART_CLAUSE}",
        path.display()
    ))
}

/// The keys that staff radio's answering seat. Their value may be a
/// `<profile>@<machine>` address (the seat then runs on that fleet peer), so
/// it is parsed where it is written: a malformed address is refused here, not
/// found when the seat is first used.
fn names_the_answering_seat(key: &str) -> bool {
    key == "radio.answerer_profile" || key == "role_profiles.radio-host" || key == FLEET_DEFAULT_SEAT_KEY
}

/// The address check for the answering-seat keys ([`names_the_answering_seat`]);
/// any other key passes.
/// The value checks beyond the field's type: a key that names a profile
/// address or an engine is checked before it is written.
fn check_value(key: &str, value: &str) -> Result<()> {
    check_answering_seat(key, value)?;
    check_role_binding(key, value)?;
    check_default_engine(key, value)?;
    check_container_user(key, value)?;
    check_sandbox_memory(key, value)?;
    check_lmstudio_url(key, value)?;
    check_skills_dir(key, value)
}

/// (#3827) `lmstudio_url` must carry its `scheme://`: without one no model
/// call can dial it. Refused here, before it is written, as every entry
/// point and doctor refuse it after (`config_access::lmstudio_url_problem`).
fn check_lmstudio_url(key: &str, value: &str) -> Result<()> {
    if key != "lmstudio_url" {
        return Ok(());
    }
    match darkmux_types::config_access::lmstudio_url_problem_of(value, darkmux_types::config_access::Source::Config) {
        Some(p) => Err(anyhow!("invalid value for `{key}`: {}; the form is {}", p.problem, p.valid)),
        None => Ok(()),
    }
}

/// (#3795) `dirs.skills` must not be relative: it would name a different
/// skills source in every directory, so `init` would install the skills of
/// the repository it runs in. Refused here, as `init` and doctor refuse it.
fn check_skills_dir(key: &str, value: &str) -> Result<()> {
    if key != "dirs.skills" {
        return Ok(());
    }
    let cwd = std::env::current_dir().ok();
    match darkmux_types::config_access::relative_skills_dir_problem_for(None, Some(value), cwd.as_deref()) {
        Some(problem) => Err(anyhow!("invalid value for `{key}`: {problem}")),
        None => Ok(()),
    }
}

/// (#3112) `sandbox.memory` is a size every sandbox backend takes; anything
/// else is refused here, before it is written, as every entry point would
/// refuse it after.
fn check_sandbox_memory(key: &str, value: &str) -> Result<()> {
    if key != "sandbox.memory" {
        return Ok(());
    }
    darkmux_types::size::sandbox_memory_bytes(value)
        .map(|_| ())
        .map_err(|why| anyhow!("invalid value for `{key}`: {why}; the form is {}", darkmux_types::size::SANDBOX_MEMORY_FORM))
}

/// `role_profiles.<role> <profile>`: the role must be one darkmux can
/// dispatch and the profile one the registry defines, refused before it is
/// written (contract 9), naming the closest of each. Doctor fails the same
/// pair (`role_profiles_status`); refusing it here means it is never written
/// in the first place. radio's answering seat may name a profile on a fleet
/// peer (`<profile>@<machine>`), whose registry defines it, so that form
/// skips the registry check, as doctor's does. A blank value binds nothing
/// (the map drops it, `config_access::role_profiles`), so it is always
/// accepted, whatever the role: it is how a binding is cleared (no `config`
/// verb removes one), including a binding whose role no longer exists.
fn check_role_binding(key: &str, value: &str) -> Result<()> {
    let Some(role) = key.strip_prefix("role_profiles.") else { return Ok(()) };
    if value.trim().is_empty() {
        return Ok(());
    }
    let roles: Vec<String> = crate::crew::loader::load_roles()
        .map_err(|e| anyhow!("cannot check `{key}`: the role library did not load ({e:#}); `darkmux doctor` names the file"))?
        .into_iter()
        .map(|r| r.id)
        .collect();
    refuse_unknown_binding_role(key, role, &roles)?;
    if is_peer_seat(role, value) {
        return Ok(());
    }
    let loaded = darkmux_profiles::profiles::load_registry_quiet(None).map_err(|e| {
        anyhow!("cannot check `{key}`: the profile registry did not load ({e:#}); `darkmux doctor` names the problem")
    })?;
    let defined: Vec<&str> = loaded.registry.profiles.keys().map(String::as_str).collect();
    refuse_undefined_binding_profile(key, value.trim(), &defined)
}

/// The refusal for a `role_profiles.<role>` key whose role does not exist.
/// A role of the operator's own exists once its manifest is in the user
/// roles directory, so the refusal names that path for one not added yet.
fn refuse_unknown_binding_role(key: &str, role: &str, roles: &[String]) -> Result<()> {
    if roles.iter().any(|r| r == role) {
        return Ok(());
    }
    let hint = closest_hint(role, roles.iter().map(String::as_str));
    let manifest = crate::crew::loader::user_roles_dir().join(format!("{role}.json"));
    bail!(
        "`{key}`: `{role}` names no role{hint}. `darkmux role list` shows the roles; a role of your own exists once \
         its manifest is at {}, so add that first. Nothing was written",
        manifest.display()
    )
}

/// The refusal for a binding whose profile the registry does not define.
fn refuse_undefined_binding_profile(key: &str, profile: &str, defined: &[&str]) -> Result<()> {
    if defined.contains(&profile) {
        return Ok(());
    }
    let hint = closest_hint(profile, defined.iter().copied());
    bail!(
        "invalid value for `{key}`: `{profile}` names no profile in the registry{hint}. `darkmux profile list` \
         shows them; nothing was written"
    )
}

/// `; the closest is `<c>`` by the one suggester, or nothing when there are
/// no candidates.
fn closest_hint<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> String {
    darkmux_types::user_files::closest(name, candidates).map(|c| format!("; the closest is `{c}`")).unwrap_or_default()
}

/// A `radio-host` binding written as `<profile>@<machine>`: the seat runs on
/// that fleet peer, whose registry defines the profile.
fn is_peer_seat(role: &str, value: &str) -> bool {
    role == "radio-host"
        && darkmux_types::profile_address::ProfileAddress::parse(value).is_ok_and(|a| a.machine.is_some())
}

/// `fleet.accept_work.<name>` is a config key with no `config set` form:
/// `darkmux machine trust` resolves the peer's node id through the identity
/// provider and writes the entry. The remedy names that command, never a
/// near-miss key.
fn accept_work_remedy(key: &str) -> Option<String> {
    let rest = key.strip_prefix("fleet.accept_work")?;
    let name = match rest.strip_prefix('.') {
        Some(n) if !n.is_empty() => n,
        _ if rest.is_empty() || rest == "." => "<name>",
        _ => return None,
    };
    Some(format!(
        "`{key}` is written only by `darkmux machine trust {name}`, which looks the machine's node up through the \
         identity provider and stores its id (`darkmux machine untrust {name}` removes it); `config set` cannot \
         write it"
    ))
}

/// (#3275) `runtime.container_user` is `image`, `<uid>` or `<uid>:<gid>`;
/// anything else is refused here, before it is written, as every dispatch
/// would refuse it after.
fn check_container_user(key: &str, value: &str) -> Result<()> {
    if key != "runtime.container_user" {
        return Ok(());
    }
    darkmux_platform::ContainerUser::parse(value).map(|_| ()).map_err(|why| anyhow!("invalid value for `{key}`: {why}"))
}

fn check_answering_seat(key: &str, value: &str) -> Result<()> {
    if !names_the_answering_seat(key) {
        return Ok(());
    }
    let address = darkmux_types::profile_address::ProfileAddress::parse(value)
        .map_err(|e| anyhow!("invalid value for `{key}`: {e}"))?;
    if key == FLEET_DEFAULT_SEAT_KEY && address.machine.is_none() {
        bail!(
            "invalid value for `{key}`: `{value}` names no machine. A fleet default is read on machines \
             whose registries differ from this one's, so it must be `<profile>@<machine>`"
        );
    }
    Ok(())
}

/// (#316) `default_engine` names `lmstudio` or an OpenAI-compatible endpoint
/// in the profile registry; anything else is refused here, before it is
/// written, as every dispatching entry point would refuse it after.
fn check_default_engine(key: &str, value: &str) -> Result<()> {
    use darkmux_types::default_engine;
    if key != default_engine::KEY {
        return Ok(());
    }
    let source = darkmux_types::config_access::Source::Config;
    match darkmux_profiles::profiles::load_registry_quiet(None) {
        Ok(l) => default_engine::resolve(value, source, &l.registry),
        Err(e) => default_engine::resolve_without_registry(value, source, &format!("{e:#}")),
    }
    .map(|_| ())
        .map_err(|e| anyhow!("invalid value for `{key}`: {}. valid: {}", e.problem, e.valid))
}

/// The hub's fleet default for the answering seat (#3022). Unlike the
/// machine's own seat, it must carry a machine: it is read on other machines.
const FLEET_DEFAULT_SEAT_KEY: &str = "fleet.defaults.radio.answerer_profile";

/// (#2782 C6) Appended to EVERY `config set` confirmation.
///
/// `config_access::config()` is a process-wide `OnceLock` with no
/// invalidation path, so a config-tier write lands on disk and is invisible
/// to every darkmux process already running — permanently, not until some
/// refresh. Only the env tier is read live, and an env var cannot change
/// inside a running process either.
///
/// **General rather than a per-key list, on purpose.** The OnceLock is not
/// one key's property, it is how every key resolves. A key list here would have to be maintained
/// against "which long-lived process reads what", would be wrong the first
/// time a knob gained a second consumer, and is exactly the hand-picked-
/// subset shape that produced #2782's own C7 and MF1. The mechanism is one
/// sentence and is true for every key, so state the mechanism.
///
/// It is stated as a MECHANISM, not an outcome ("processes read this file at
/// start"), which stays true for a key no daemon happens to read — such a
/// process still holds the old value; it just does not matter. Claiming
/// "restart the daemon for this to take effect" would be the outcome form,
/// and wrong for most keys.
const RESTART_CLAUSE: &str = "  note: config is read once per process at start. Anything already \
running — the `darkmux serve` daemon, an in-flight `mission launch` — keeps the old value until it \
restarts.";

/// Print a key's stored value, or note it's unset (falls through to env/default).
fn get_at(path: &Path, key: &str) -> Result<String> {
    if let Some((_, item)) = SECRET_KEYS.iter().find(|(k, _)| *k == key) {
        // This used to return here WITHOUT reading the file, asserting
        // "darkmux never stores it in config.json". Two problems: the claim
        // was made without looking, and it is false in a reachable state —
        // `#[serde(flatten)] extras` plus `set_at`'s whole-root writeback
        // preserves a hand-added secret across every subsequent `config set`.
        // So the one command an operator runs to check whether a secret leaked
        // into their config reassured them it hadn't. Describe the mechanism
        // (`config set` refuses to write it) and then actually look.
        let present = load_object(path).ok().is_some_and(|root| get_path(&root, key).is_some());
        return Ok(if present {
            format!(
                "`{key}` is read from the macOS Keychain (item `{item}`), and `darkmux config set` refuses to write it here — \
                 but it IS PRESENT in {}. Something added it by hand; remove it, and treat the value as exposed.",
                path.display()
            )
        } else {
            format!(
                "`{key}` is read from the macOS Keychain (item `{item}`); `darkmux config set` refuses to write it to config.json. \
                 Not present in {}.",
                path.display()
            )
        });
    }
    if key_type(key).is_none() {
        bail!("unknown config key `{key}`{}", suggestion(key));
    }
    let root = load_object(path)?;
    Ok(match get_path(&root, key) {
        Some(v) => format!("{v}"),
        None => format!(
            "(unset — falls through to env/built-in default; `darkmux doctor` shows the resolved value for `{key}`)"
        ),
    })
}

/// Print the whole config.json (or a hint when there isn't one yet).
/// `pub(crate)` (#1698 Packet B2) — the radio answering seat's grounding
/// assembler (`src/radio_answer.rs`) reuses this AS the "live config
/// surface" grounding source rather than re-deriving its own read of
/// `config.json` (single derivation of "what does `config list` show").
pub(crate) fn list_at(path: &Path) -> Result<String> {
    list_for(path, false)
}

/// [`list_at`], or (`remote`) as a viewer that is not this machine reads it in
/// the console: every value `panel_audience::config_verdict` does not show
/// reads "(shown on this machine only)"; the keys, and the plain settings,
/// stay.
fn list_for(path: &Path, remote: bool) -> Result<String> {
    if !path.exists() {
        return Ok(format!(
            "(no config.json at {} — run `darkmux init` to write the full default config)",
            path.display()
        ));
    }
    let mut root = load_object(path)?;
    redact_secret_keys(&mut root);
    if remote {
        darkmux_types::panel_audience::shape_config_json(&mut root);
    }
    serde_json::to_string_pretty(&root).context("serializing config.json")
}

/// Replace the value at every [`SECRET_KEYS`] path with a marker, in place.
///
/// `config set` refuses to write these, but nothing stops a hand edit, and
/// `#[serde(flatten)] extras` preserves whatever it finds. Printing the file
/// verbatim then defeats the entire Keychain carve-out, whose stated purpose
/// is that these values never reach a terminal — and on this project, never
/// reach an agent-session transcript.
///
/// Applied in [`list_at`] rather than at the call sites, because it has two
/// consumers: the `darkmux config list` verb and
/// `radio_answer::config_block`, which uses the same function as the live
/// config-surface grounding for the answering seat. One layer covers both.
/// (That grounding is already gated to machine-local seats, so this is not a
/// cloud-egress fix — it is a terminal, transcript, and local-model-context
/// one.)
///
/// The KEY is deliberately still shown. Its presence is exactly what the
/// operator needs to know; only the value is withheld.
fn redact_secret_keys(root: &mut Value) {
    for (key, _) in SECRET_KEYS {
        let mut cur: &mut Value = root;
        let mut parts = key.split('.').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                if let Some(obj) = cur.as_object_mut() {
                    if let Some(slot) = obj.get_mut(part) {
                        *slot = Value::String("(redacted — secrets belong in the Keychain, not here)".into());
                    }
                }
                break;
            }
            match cur.get_mut(part) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
}

/// Load config.json as a JSON object; a missing file is an empty object (so
/// `set` can create it), a malformed file is a hard error here (unlike the
/// lenient load path — `config set` must not silently clobber a file it can't
/// understand).
pub(crate) fn load_object(path: &Path) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(raw) if raw.trim().is_empty() => Ok(Value::Object(Default::default())),
        Ok(raw) => {
            let v: Value = serde_json::from_str(&raw)
                .with_context(|| format!("{} is not valid JSON — fix it by hand first", path.display()))?;
            match v {
                Value::Object(_) => Ok(v),
                _ => bail!("{} is not a JSON object", path.display()),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Default::default())),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Every key the config.json at `path` writes twice, as the gate words
/// each, `None` when there is none (or the file is clean otherwise judged:
/// other problems are doctor's and the preflights').
fn duplicate_lines_at(path: &Path) -> Option<String> {
    use darkmux_types::user_files::{Issue, Problem};
    let refusal = darkmux_types::user_files::config_check_at(path).refusal?;
    let Problem::Keys(keys) = &refusal.problem else { return None };
    let lines: Vec<String> = keys.iter().filter(|k| matches!(k.issue, Issue::Duplicate(_))).map(ToString::to_string).collect();
    (!lines.is_empty()).then(|| lines.join("; "))
}

/// What `config get` and `config list` print on stderr before they show a
/// config.json with a key written twice: they read a `Value`, which holds
/// only the last copy, while the runtime may be on defaults.
fn duplicate_warning_at(path: &Path) -> Option<String> {
    duplicate_lines_at(path).map(|lines| {
        format!(
            "{}: {lines}\n  `config get` and `config list` show the last copy of each; fix the file by hand (`darkmux doctor` names the fix)",
            path.display()
        )
    })
}

/// [`load_object`] for a writer: a file written by a newer darkmux is refused
/// ("upgrade darkmux") instead of being rewritten by a binary that cannot place
/// its keys (the same refusal every reader gives it, `data_version::newer_refusal`).
pub(crate) fn load_object_for_write(path: &Path) -> Result<Value> {
    let root = load_object(path)?;
    let known = darkmux_types::config::CONFIG_SCHEMA_VERSION;
    if let Some(found) = darkmux_types::data_version::newer(&root, known) {
        bail!("{}: {}", path.display(), darkmux_types::data_version::newer_refusal("config", &found, known));
    }
    // A rewrite from `root` would keep only the last copy of a key written
    // twice and delete the rest, silently: the operator chooses which stays.
    // Every repeat counts here, a `_comment` note included, which the gate
    // lets a load through with but a rewrite would still lose.
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let repeated: Vec<String> = darkmux_types::user_files::duplicate_paths(&raw).iter().map(|p| format!("`{p}`")).collect();
    if !repeated.is_empty() {
        bail!(
            "{}: {} written more than once in the same object. Refusing to rewrite it: a rewrite would keep only the \
             last copy of each and delete the rest. Fix it by hand first",
            path.display(),
            repeated.join(", ")
        );
    }
    Ok(root)
}

/// Parse the operator's string arg into the JSON scalar the field expects.
fn parse_value(ty: Ty, raw: &str) -> Result<Value> {
    Ok(match ty {
        Ty::Str => Value::String(raw.to_string()),
        // (#2774 review C7) The SAME vocabulary the env tier accepts —
        // see `config_access::parse_bool_token`. Strict here (a typo is
        // refused with a named error) because this surface is an explicit
        // operator command with a human reading the result, unlike the env
        // tier's lenient hot-load read.
        Ty::Bool => match darkmux_types::config_access::parse_bool_token(raw) {
            Some(b) => Value::Bool(b),
            None => bail!("expected a boolean (true/false, 1/0, yes/no, on/off), got `{raw}`"),
        },
        Ty::Uint => {
            let n: u64 = raw
                .trim()
                .parse()
                .map_err(|_| anyhow!("expected a non-negative integer, got `{raw}`"))?;
            Value::Number(n.into())
        }
        Ty::Float => {
            let f: f64 = raw
                .trim()
                .parse()
                .map_err(|_| anyhow!("expected a number, got `{raw}`"))?;
            serde_json::Number::from_f64(f)
                .map(Value::Number)
                .ok_or_else(|| anyhow!("`{raw}` is not a finite number"))?
        }
        // (#2947) One arm for every enum setting: the registry's own value
        // list, stored as its canonical token.
        Ty::Enum(setting) => match setting.canonical(raw) {
            Some(token) => Value::String(token.to_string()),
            None => {
                let list = setting
                    .values
                    .iter()
                    .map(|(t, m)| format!("  {t}  {m}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                // (#2947) A retired spelling names its replacement first.
                if let Some(new) = setting.renamed(raw) {
                    bail!(
                        "`{raw}` was renamed to `{new}` in 5.0: `darkmux config set {} {new}`: valid values:\n{list}",
                        setting.key
                    )
                }
                bail!("`{raw}` is not a valid {}: valid values:\n{list}", setting.kind)
            }
        },
        Ty::StrList => Value::Array(
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()))
                .collect(),
        ),
        Ty::Json => serde_json::from_str(raw)
            .map_err(|e| anyhow!("not valid JSON: {e}"))?,
    })
}

/// Set a dotted path in a JSON object, creating intermediate objects. Replaces
/// a non-object intermediate (e.g. a stray scalar where a block belongs).
fn set_path(root: &mut Value, key: &str, val: Value) {
    let parts: Vec<&str> = key.split('.').collect();
    let mut cur = root;
    for seg in &parts[..parts.len() - 1] {
        let is_obj = cur.get(*seg).map(Value::is_object).unwrap_or(false);
        if !is_obj {
            cur[*seg] = Value::Object(Default::default());
        }
        cur = cur.get_mut(*seg).expect("just ensured the object exists");
    }
    cur[parts[parts.len() - 1]] = val;
}

/// Read a dotted path from a JSON object.
fn get_path<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    let mut cur = root;
    for seg in key.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// "Did you mean" suffix for an unknown key: the closest settable key, by
/// the one suggester every unknown-key message uses
/// (`darkmux_types::user_files::closest`).
fn suggestion(key: &str) -> String {
    if let Some(remedy) = accept_work_remedy(key) {
        return format!(": {remedy}");
    }
    let keys = all_keys();
    match darkmux_types::user_files::closest(key, keys.iter().map(|(k, _)| *k)) {
        Some(near) => format!(": did you mean `{near}`? (`darkmux config list` shows every settable key)"),
        None => ": run `darkmux config list` to see the settable keys".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn tmp() -> NamedTempFile {
        NamedTempFile::new().unwrap()
    }

    /// A config written by a newer darkmux is refused ("upgrade darkmux") by `config set`,
    /// and the file is left byte-for-byte as it was.
    #[test]
    fn config_set_refuses_a_config_written_by_a_newer_darkmux() {
        let f = tmp();
        let original = "{\"schema_version\": \"99.0\", \"from_the_future\": true}\n";
        std::fs::write(f.path(), original).unwrap();
        let err = set_at(f.path(), "serve.port", "8799").unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux") && err.contains("Upgrade darkmux"), "{err}");
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), original);
    }

    /// A key written twice: `config set` would rewrite the file from a
    /// `Value` holding only the last copy, silently deleting the others, so
    /// it refuses, naming each, and leaves the file byte-for-byte as it was.
    #[test]
    fn config_set_refuses_a_config_with_a_key_written_twice() {
        let f = tmp();
        let original = r#"{"machine_id": "a", "role_profiles": {"coder": "p", "coder": "q"}, "machine_id": "b"}"#;
        std::fs::write(f.path(), original).unwrap();
        let err = set_at(f.path(), "serve.port", "8799").unwrap_err().to_string();
        assert!(err.contains("`machine_id`") && err.contains("`role_profiles.coder`") && err.contains("written more than once"), "{err}");
        assert!(err.contains("by hand"), "{err}");
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), original);
    }

    /// A repeated `_comment` note loads (the gate lets it through), but a
    /// rewrite would keep only its last copy: the writer refuses it too,
    /// naming it, and leaves the file as it was.
    #[test]
    fn config_set_refuses_a_config_with_a_repeated_comment_note() {
        let f = tmp();
        let original = r#"{"runtime": {"_comment": "note one", "max_turns": 5, "_comment": "note two"}}"#;
        std::fs::write(f.path(), original).unwrap();
        let err = set_at(f.path(), "serve.port", "8799").unwrap_err().to_string();
        assert!(err.contains("`runtime._comment`") && err.contains("by hand"), "{err}");
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), original);
    }

    /// `config get` and `config list` read a `Value`, so they show the last
    /// copy of a key written twice while the runtime may be on defaults:
    /// they warn, naming each duplicate. A clean file gets no warning.
    #[test]
    fn config_get_and_list_warn_about_a_key_written_twice() {
        let f = tmp();
        std::fs::write(f.path(), r#"{"machine_id": "a", "machine_id": "b"}"#).unwrap();
        let warning = duplicate_warning_at(f.path()).expect("a warning");
        assert!(warning.contains("duplicate key `machine_id`") && warning.contains("so the file fails to load"), "{warning}");
        assert!(warning.contains("last copy"), "says what get and list show: {warning}");
        // What `get` and `list` print after the warning is the last copy.
        assert_eq!(get_warned(f.path(), "machine_id").unwrap(), "\"b\"");
        assert!(list_warned(f.path(), false).unwrap().contains("\"machine_id\": \"b\""));
        std::fs::write(f.path(), r#"{"machine_id": "a"}"#).unwrap();
        assert_eq!(duplicate_warning_at(f.path()), None);
        std::fs::write(f.path(), r#"{"machine_idd": "a"}"#).unwrap();
        assert_eq!(duplicate_warning_at(f.path()), None, "only duplicates: other problems are doctor's and preflight's");
    }

    /// (#2765) The knob the operator could not reach. `darkmux config list`
    /// showed no `serve` block at all, so there was no
    /// `darkmux config set serve.port 8799` to reach for — the port lived
    /// only in the launch command, and a restart that forgot it silently
    /// reverted while every client kept probing the built-in.
    #[test]
    fn serve_port_and_bind_are_settable_and_coerced() {
        let f = tmp();
        let p = f.path();
        set_at(p, "serve.port", "8799").unwrap();
        set_at(p, "serve.bind", "0.0.0.0").unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(v["serve"]["port"], serde_json::json!(8799), "coerced to a number");
        assert_eq!(v["serve"]["bind"], Value::String("0.0.0.0".into()));
        // And it round-trips through the typed config, which is what
        // `set_at`'s own re-parse gate enforces before writing.
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.serve.as_ref().and_then(|s| s.port), Some(8799));
    }

    /// A port past the u16 range is REFUSED rather than written — the
    /// `DarkmuxConfig` re-parse gate catches it, so an operator cannot
    /// leave a config behind that the daemon would then reject at startup.
    #[test]
    fn a_serve_port_outside_the_u16_range_is_refused() {
        let f = tmp();
        assert!(set_at(f.path(), "serve.port", "70000").is_err());
        assert!(set_at(f.path(), "serve.port", "not-a-port").is_err());
    }

    /// The serve BEARER TOKEN is a secret and stays one. Adding a `serve`
    /// block is exactly the moment someone would reach for
    /// `config set serve.token`, and the refusal must still point at the
    /// Keychain rather than becoming an "unknown key" — or worse, writing
    /// it.
    #[test]
    fn serve_token_is_still_refused_as_a_secret_now_that_a_serve_block_exists() {
        let f = tmp();
        let err = set_at(f.path(), "serve.token", "hunter2").unwrap_err().to_string();
        assert!(err.contains("darkmux-serve-token"), "{err}");
        assert!(err.contains("security add-generic-password"), "{err}");
        assert_eq!(
            std::fs::read_to_string(f.path()).unwrap(),
            "",
            "a refused secret must not touch the file"
        );
    }

    /// (#2782 C6) `config set` is the surface the operator actually types,
    /// and it was the one place the OnceLock restart clause did NOT appear.
    ///
    /// Pinned as GENERAL: the assertion runs over keys from unrelated
    /// families, so re-narrowing this to one key's special case fails here
    /// rather than in review.
    #[test]
    #[serial_test::serial]
    fn every_set_confirmation_carries_the_restart_clause() {
        let _home = BindingHome::new();
        let f = tmp();
        let p = f.path();
        for (key, value) in [
            ("serve.port", "8799"),
            ("redis.host", "192.0.2.10"),
            ("fleet.mode", "hub"),
            ("role_profiles.coder", "qwen35b"),
        ] {
            let msg = set_at(p, key, value).unwrap();
            assert!(
                msg.contains(&format!("set `{key}`")),
                "the confirmation still names the key it wrote: {msg}"
            );
            assert!(
                msg.contains("read once per process at start"),
                "`{key}` must carry the restart clause — the OnceLock is a \
                 property of config resolution, not of one key: {msg}"
            );
            assert!(
                msg.contains("darkmux serve"),
                "`{key}`'s clause must name the long-lived process an \
                 operator would otherwise have to guess at: {msg}"
            );
        }
    }

    #[test]
    fn set_creates_and_coerces_types() {
        let f = tmp();
        let p = f.path();
        // missing/empty file → starts from {}; string, bool, number, float, fleet.
        set_at(p, "redis.host", "100.64.0.2").unwrap();
        set_at(p, "redis.port", "6380").unwrap();
        set_at(p, "redis.enabled", "true").unwrap();
        set_at(p, "runtime.injected_context_fraction", "0.2").unwrap();
        set_at(p, "fleet.mode", "HUB").unwrap();
        set_at(p, "runtime.turn_delay_ms", "3000").unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(v["redis"]["host"], Value::String("100.64.0.2".into()));
        assert_eq!(v["redis"]["port"], serde_json::json!(6380), "coerced to number");
        assert_eq!(v["redis"]["enabled"], Value::Bool(true), "coerced to bool");
        assert_eq!(v["runtime"]["injected_context_fraction"], serde_json::json!(0.2));
        assert_eq!(v["fleet"]["mode"], Value::String("hub".into()), "fleet.mode normalized to canonical token");
        assert_eq!(v["runtime"]["turn_delay_ms"], serde_json::json!(3000));
        // The written file still parses as a DarkmuxConfig.
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.redis.unwrap().port, Some(6380));
        assert_eq!(cfg.runtime.unwrap().turn_delay_ms, Some(3000));
    }

    /// (#3276 re-review F2) A value every dispatch would refuse is refused
    /// before it is written, as `default_engine`'s is.
    #[test]
    fn container_user_refuses_a_value_that_does_not_parse() {
        let f = tmp();
        let err = set_at(f.path(), "runtime.container_user", "garbage").unwrap_err().to_string();
        assert!(err.contains("runtime.container_user") && err.contains("`garbage`"), "{err}");
        assert!(!std::fs::read_to_string(f.path()).unwrap_or_default().contains("garbage"), "nothing written");
    }

    /// (#3112) `config set sandbox.memory 16g` writes it; a value no sandbox
    /// takes (`lots`, `0`, a negative) is refused naming the form, and
    /// nothing is written.
    #[test]
    fn sandbox_memory_is_settable_and_a_bad_size_is_refused() {
        let f = tmp();
        set_at(f.path(), "sandbox.memory", "16g").unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(f.path()).unwrap()).unwrap();
        assert_eq!(cfg.sandbox.unwrap().memory.as_deref(), Some("16g"));
        for bad in ["lots", "0", "-1g", "262145g"] {
            let err = set_at(f.path(), "sandbox.memory", bad).unwrap_err().to_string();
            assert!(err.contains("sandbox.memory") && err.contains(&format!("`{bad}`")) && err.contains("a whole number followed by k, m or g"), "{err}");
            assert!(std::fs::read_to_string(f.path()).unwrap().contains("\"16g\""), "{bad} was written");
        }
    }

    /// (#3827) `config set lmstudio_url` refuses a value with no
    /// `scheme://` (it would never be dialed), naming the form, and writes
    /// nothing; a URL with a scheme is written.
    #[test]
    fn lmstudio_url_without_a_scheme_is_refused_naming_the_form() {
        let f = tmp();
        set_at(f.path(), "lmstudio_url", "http://localhost:4321").unwrap();
        for bad in ["localhost:1234", "192.168.1.5:1234/v1", "://h:1", "http://", "https://", "http://:1234"] {
            let err = set_at(f.path(), "lmstudio_url", bad).unwrap_err().to_string();
            assert!(err.contains("lmstudio_url") && err.contains("`http://localhost:1234`"), "{err}");
            assert!(std::fs::read_to_string(f.path()).unwrap().contains("http://localhost:4321"), "{bad} was written");
        }
    }

    /// (#3276 review F1) `runtime.container_user` is settable, and kept a
    /// string (a bare uid is not coerced to a number: the field is a string).
    #[test]
    fn container_user_is_settable_as_a_string() {
        let f = tmp();
        let p = f.path();
        for v in ["1000:1000", "1000", "image"] {
            set_at(p, "runtime.container_user", v).unwrap();
            let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
            assert_eq!(cfg.runtime.unwrap().container_user.as_deref(), Some(v));
        }
    }

    /// (#2094) `runtime.turn_delay_ms` rejects a non-integer value the same
    /// way every other `Ty::Uint` key does, and `config get` reports the
    /// stored value verbatim.
    #[test]
    fn turn_delay_ms_rejects_bad_value_and_get_round_trips() {
        let f = tmp();
        let p = f.path();
        let err = set_at(p, "runtime.turn_delay_ms", "abc").unwrap_err();
        assert!(
            format!("{err}").contains("runtime.turn_delay_ms"),
            "error names the key: {err}"
        );
        set_at(p, "runtime.turn_delay_ms", "500").unwrap();
        assert_eq!(get_at(p, "runtime.turn_delay_ms").unwrap(), "500");
    }

    /// (#2190) `runtime.max_stall_recoveries` is settable via `darkmux config
    /// set` and round-trips through get — the exact knob #2190's live
    /// evidence needed (a hard-coded budget of 2 with no operator override).
    /// Same `Ty::Uint` shape as `turn_delay_ms` above.
    #[test]
    fn max_stall_recoveries_settable_and_get_round_trips() {
        let f = tmp();
        let p = f.path();
        let err = set_at(p, "runtime.max_stall_recoveries", "abc").unwrap_err();
        assert!(
            format!("{err}").contains("runtime.max_stall_recoveries"),
            "error names the key: {err}"
        );
        set_at(p, "runtime.max_stall_recoveries", "4").unwrap();
        assert_eq!(get_at(p, "runtime.max_stall_recoveries").unwrap(), "4");
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.runtime.unwrap().max_stall_recoveries, Some(4));
    }

    /// (#2653 MUST FIX 4) `runtime.liveness_retention_hours` was documented
    /// as the mechanism (`darkmux config set <key> <value>`) but absent from
    /// the `KEYS` registry, so `set` rejected it as a typo — `set_at`
    /// returning `Err` on `"168"` (a perfectly valid value) is the CI-red
    /// this test guards against regressing. `0` (the zero-means-disabled
    /// value, #2653 MUST FIX 6) round-trips too.
    #[test]
    fn liveness_retention_hours_settable_and_get_round_trips() {
        let f = tmp();
        let p = f.path();
        set_at(p, "runtime.liveness_retention_hours", "168").unwrap();
        assert_eq!(get_at(p, "runtime.liveness_retention_hours").unwrap(), "168");
        set_at(p, "runtime.liveness_retention_hours", "0").unwrap();
        assert_eq!(get_at(p, "runtime.liveness_retention_hours").unwrap(), "0");
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.runtime.unwrap().liveness_retention_hours, Some(0));
    }

    /// (#1475 packet 1) `role_profiles.<role>` is a dynamic settable key — it
    /// round-trips through set → get → list and the written file parses back as
    /// a `DarkmuxConfig` with the role bound to the profile name. Many roles may
    /// name one profile.
    ///
    /// (#1547) The pre-#1547 version of this test used bare
    /// `judge`/`verify`/`probe-high`, none of which were ever real role ids —
    /// itself an instance of the trap #1547 fixes: a doc/test example that
    /// reads as live config but no-ops on every dispatch path. `set_at` itself
    /// only validates the KEY SHAPE (one role segment) — that the role id is
    /// real is a resolution-time / `darkmux doctor` concern (config-leniency
    /// contract 7), so this test isn't the place that would catch a typo'd
    /// role id; that's `role_profiles_status` in `darkmux-doctor`. Uses
    /// neutral sample ids (#2418 — the review funnel's own role ids this test
    /// once used, `review-judge`/`review-verify`/`review-probe-high`, were
    /// retired along with the funnel, #2310 P4d, and re-using retired
    /// vocabulary as a "real role" example would just be the same trap
    /// again).
    /// (#2914) Radio routing runs on the machine's utility model, not on a
    /// profile: `radio.router_profile` is no longer a key, and
    /// `role_profiles.radio-router` is refused (the one role id the dynamic
    /// map does not accept), each with the fix named.
    #[test]
    #[serial_test::serial]
    fn radio_router_staffing_keys_are_refused_with_the_fix() {
        let _home = BindingHome::new();
        let f = tmp();
        let p = f.path();
        // flow-action-guard:allow — a retired config key, refused by name
        let err = set_at(p, "radio.router_profile", "radio").unwrap_err().to_string();
        assert!(err.contains("removed") && err.contains("internal.utility"), "a retired key names its fix: {err}");
        let err = set_at(p, "role_profiles.radio-router", "radio").unwrap_err().to_string();
        assert!(err.contains("utility model") && err.contains("internal.utility"), "names the fix: {err}");
        // (C6) A leftover binding is removed by hand: no `config unset`
        // exists, and a blank value is refused like any other value.
        let err = set_at(p, "role_profiles.radio-router", "").unwrap_err().to_string();
        assert!(err.contains("~/.darkmux/config.json") && err.contains("by hand"), "says how to remove it: {err}");
        // The answering seat is still ordinary work, still a profile binding.
        set_at(p, "role_profiles.radio-host", "deep").unwrap();
        set_at(p, "radio.answerer_profile", "deep").unwrap();
    }

    /// (#3022) The hub's fleet default is read on machines whose registries
    /// differ from the hub's, so a bare profile name is refused where it is
    /// written; the machine's own seat still takes one.
    #[test]
    fn the_fleet_default_seat_must_name_a_machine() {
        let f = tmp();
        let p = f.path();
        let key = "fleet.defaults.radio.answerer_profile";
        let err = set_at(p, key, "deep").unwrap_err().to_string();
        assert!(err.contains(key) && err.contains("<profile>@<machine>"), "names the form: {err}");
        assert!(get_at(p, key).unwrap().contains("not set") || !get_at(p, key).unwrap().contains("deep"));
        set_at(p, key, "deep@studio").unwrap();
        assert!(get_at(p, key).unwrap().contains("deep@studio"));
        set_at(p, "radio.answerer_profile", "deep").unwrap();
    }

    /// The answering seat may run on a fleet peer: its two keys take a valid
    /// `<profile>@<machine>` address and refuse a malformed one, naming it.
    #[test]
    #[serial_test::serial]
    fn the_answering_seat_keys_take_a_valid_profile_address_and_refuse_a_malformed_one() {
        let _home = BindingHome::new();
        let f = tmp();
        let p = f.path();
        for key in ["radio.answerer_profile", "role_profiles.radio-host"] {
            set_at(p, key, "deep@studio").unwrap_or_else(|e| panic!("{key}: {e:#}"));
            assert!(get_at(p, key).unwrap().contains("deep@studio"), "{key} reads back the address");
            for bad in ["deep@", "@studio", "a@b@c", "deep@stu dio"] {
                let err = set_at(p, key, bad).unwrap_err().to_string();
                assert!(err.contains(bad) && err.contains(key), "{key} refuses `{bad}` naming both: {err}");
            }
            assert!(get_at(p, key).unwrap().contains("deep@studio"), "a refused write leaves the old value");
        }
    }

    /// (#316) `default_engine` is checked before it is written: `lmstudio`
    /// in any case is taken, a value naming no engine is refused and the old
    /// value stays.
    ///
    /// The registry is pinned through `DARKMUX_PROFILES`, so the outcome never
    /// depends on the machine's own profiles.json.
    #[test]
    #[serial_test::serial]
    fn default_engine_takes_lmstudio_and_refuses_a_value_naming_no_engine() {
        let f = tmp();
        let p = f.path();
        let dir = tempfile::tempdir().unwrap();
        let reg = dir.path().join("profiles.json");
        std::fs::write(
            &reg,
            r#"{"profiles": {"p": {"models": [{"id": "m", "n_ctx": 1}]}},
                "endpoints": {"mlx": {"url": "http://127.0.0.1:8080/v1"}}}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("DARKMUX_PROFILES", &reg) };
        let lmstudio = set_at(p, "default_engine", "LMStudio");
        let unknown = set_at(p, "default_engine", "mxl").map_err(|e| e.to_string());
        let endpoint = set_at(p, "default_engine", "mlx");
        unsafe { std::env::set_var("DARKMUX_PROFILES", dir.path().join("absent.json")) };
        let no_registry = set_at(p, "default_engine", "mlx").map_err(|e| e.to_string());
        unsafe { std::env::remove_var("DARKMUX_PROFILES") };
        lmstudio.unwrap();
        let err = unknown.unwrap_err();
        assert!(err.starts_with("invalid value for `default_engine`: `mxl` is neither"), "{err}");
        assert!(err.contains("the closest is `mlx`"), "{err}");
        endpoint.unwrap();
        let err = no_registry.unwrap_err();
        assert!(err.contains("`mlx` names an endpoint, but the profile registry"), "{err}");
        assert!(get_at(p, "default_engine").unwrap().contains("mlx"), "a refused write leaves the old value");
    }

    /// An isolated darkmux home whose registry defines `deep`, `qwen35b` and
    /// `qwen27b`, so a `role_profiles` write is checked against it and never
    /// against the machine's own registry or role library.
    struct BindingHome {
        _state: darkmux_types::test_isolation::IsolatedState,
    }

    impl BindingHome {
        fn new() -> Self {
            let state = darkmux_types::test_isolation::IsolatedState::new();
            let reg = state.join("profiles.json");
            std::fs::write(
                &reg,
                r#"{"profiles": {"deep": {"models": [{"id": "m", "n_ctx": 1}]},
                    "qwen35b": {"models": [{"id": "m", "n_ctx": 1}]},
                    "qwen27b": {"models": [{"id": "m", "n_ctx": 1}]}}}"#,
            )
            .unwrap();
            // SAFETY: every caller is #[serial]; `IsolatedState` restores it.
            unsafe { std::env::set_var("DARKMUX_PROFILES", &reg) };
            Self { _state: state }
        }
    }

    #[test]
    #[serial_test::serial]
    fn role_profiles_dynamic_key_round_trips() {
        let _home = BindingHome::new();
        let f = tmp();
        let p = f.path();
        set_at(p, "role_profiles.code-reviewer", "qwen35b").unwrap();
        set_at(p, "role_profiles.test-designer", "qwen35b").unwrap();
        set_at(p, "role_profiles.reviewer", "qwen27b").unwrap();

        // get reads the stored value back.
        assert!(get_at(p, "role_profiles.code-reviewer").unwrap().contains("qwen35b"));
        assert!(get_at(p, "role_profiles.reviewer").unwrap().contains("qwen27b"));
        // An unbound role reports unset (falls through to default_profile).
        assert!(get_at(p, "role_profiles.analyst").unwrap().contains("unset"));

        // list dumps the whole map.
        let listed = list_at(p).unwrap();
        assert!(listed.contains("role_profiles"));

        // The written file parses back as a DarkmuxConfig with the bindings.
        let cfg: DarkmuxConfig =
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        let map = cfg.role_profiles.unwrap();
        assert_eq!(map.get("code-reviewer").map(String::as_str), Some("qwen35b"));
        assert_eq!(map.get("test-designer").map(String::as_str), Some("qwen35b"), "many roles -> one profile");
    }

    /// A binding names a role darkmux can dispatch and a profile the registry
    /// defines, or it is refused before it is written, naming the closest of
    /// each (contract 9, the same pair doctor fails).
    #[test]
    #[serial_test::serial]
    fn role_profiles_refuses_an_unknown_role_or_profile_naming_the_closest() {
        let _home = BindingHome::new();
        let f = tmp();
        let p = f.path();
        let err = set_at(p, "role_profiles.code-reviwer", "qwen35b").unwrap_err().to_string();
        assert!(err.contains("`code-reviwer` names no role; the closest is `code-reviewer`"), "{err}");
        assert!(err.contains("darkmux role list"), "{err}");
        let err = set_at(p, "role_profiles.code-reviewer", "nosuchprofile").unwrap_err().to_string();
        assert!(err.contains("`nosuchprofile` names no profile in the registry"), "{err}");
        assert!(err.contains("darkmux profile list"), "{err}");
        let err = set_at(p, "role_profiles.code-reviewer", "qwen35").unwrap_err().to_string();
        assert!(err.contains("the closest is `qwen35b`"), "{err}");
        assert!(!p.exists() || std::fs::read_to_string(p).unwrap().trim().is_empty(), "nothing was written");
        // radio's answering seat may name a profile on a fleet peer, whose
        // registry (not this one) defines it.
        set_at(p, "role_profiles.radio-host", "elsewhere@studio").unwrap();
        let err = set_at(p, "role_profiles.radio-host", "elsewhere").unwrap_err().to_string();
        assert!(err.contains("names no profile"), "a bare name is this machine's: {err}");
        set_at(p, "role_profiles.code-reviewer", "").expect("a blank value binds nothing, so there is no profile to check");
    }

    /// A binding whose role is gone (its manifest removed) can still be
    /// cleared: a blank value binds nothing, and no `config unset` exists. A
    /// non-blank value for that role is still refused, naming where a role of
    /// the operator's own is defined.
    #[test]
    #[serial_test::serial]
    fn a_binding_on_a_role_that_is_gone_can_still_be_cleared() {
        let _home = BindingHome::new();
        let f = tmp();
        let p = f.path();
        std::fs::write(p, "{\"role_profiles\": {\"oldrole\": \"deep\"}}\n").unwrap();
        set_at(p, "role_profiles.oldrole", "").expect("clearing a binding is always accepted");
        set_at(p, "role_profiles.oldrole", "  ").expect("whitespace is blank too");
        let err = set_at(p, "role_profiles.oldrole", "deep").unwrap_err().to_string();
        assert!(err.contains("`oldrole` names no role"), "{err}");
        let manifest = crate::crew::loader::user_roles_dir().join("oldrole.json");
        assert!(err.contains(&manifest.display().to_string()), "names where its manifest goes: {err}");
    }

    /// `fleet.accept_work.<name>` has no `config set` form: the remedy is the
    /// command that writes it, not a near-miss key.
    #[test]
    fn fleet_accept_work_names_machine_trust_as_the_way_to_write_it() {
        let f = tmp();
        let err = set_at(f.path(), "fleet.accept_work.studio", "x").unwrap_err().to_string();
        assert!(err.contains("darkmux machine trust studio"), "{err}");
        assert!(!err.contains("fleet.identity.bin"), "no near-miss guess: {err}");
        assert!(!err.contains("unknown config key"), "it is a key, written by another command: {err}");
        let err = get_at(f.path(), "fleet.accept_work.studio").unwrap_err().to_string();
        assert!(err.contains("darkmux machine trust studio"), "{err}");
        let err = set_at(f.path(), "fleet.accept_work", "x").unwrap_err().to_string();
        assert!(err.contains("darkmux machine trust <name>"), "{err}");
    }

    /// The `role_profiles` map is one level deep: a blank role or a deeper path
    /// isn't settable, and the bare `role_profiles` key sets a specific role, not
    /// the whole map.
    #[test]
    fn role_profiles_rejects_malformed_keys() {
        let f = tmp();
        assert!(set_at(f.path(), "role_profiles", "x").is_err(), "bare map key not settable");
        assert!(set_at(f.path(), "role_profiles.", "x").is_err(), "blank role rejected");
        assert!(set_at(f.path(), "role_profiles.a.b", "x").is_err(), "deeper path rejected");
    }

    /// (#1685) `cmd.allowed` round-trips as a JSON array, trims whitespace,
    /// drops empty entries, and REPLACES (rather than appends to) whatever
    /// was there before.
    #[test]
    fn cmd_allowed_str_list_round_trips_and_replaces() {
        let f = tmp();
        let p = f.path();
        set_at(p, "cmd.enabled", "true").unwrap();
        set_at(p, "cmd.allowed", "pr-list, pr-info ,,pr-merge").unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        let cmd = cfg.cmd.unwrap();
        assert_eq!(cmd.enabled, Some(true));
        assert_eq!(
            cmd.allowed,
            Some(vec!["pr-list".to_string(), "pr-info".to_string(), "pr-merge".to_string()])
        );
        // A second set REPLACES the list, not appends.
        set_at(p, "cmd.allowed", "pr-approve").unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.cmd.unwrap().allowed, Some(vec!["pr-approve".to_string()]));
        // An empty value clears the list.
        set_at(p, "cmd.allowed", "").unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.cmd.unwrap().allowed, Some(Vec::<String>::new()));
    }

    /// (#2093) `hooks.enabled` and `hooks.outbox_dir` are ordinary scalar
    /// keys through the dotted-key registry.
    #[test]
    fn hooks_enabled_and_outbox_dir_set() {
        let f = tmp();
        let p = f.path();
        set_at(p, "hooks.enabled", "true").unwrap();
        set_at(p, "hooks.outbox_dir", "~/.darkmux/hooks").unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        let hooks = cfg.hooks.unwrap();
        assert_eq!(hooks.enabled, Some(true));
        assert_eq!(hooks.outbox_dir.as_deref(), Some("~/.darkmux/hooks"));
    }

    /// (#2093) `hooks.rules` is a structured array — settable as raw JSON
    /// (`Ty::Json`), the one exception to the scalar-only registry. Valid
    /// JSON that doesn't shape-match `Vec<HookRule>` is still accepted at
    /// THIS layer (HookRule's own fields are all-`Option` + `extras`
    /// overflow, so it never fails to parse) — semantic validation (a
    /// non-loopback URL, an empty match) is `HookSink`/doctor's job, not
    /// `config set`'s, per the config-leniency contract.
    #[test]
    fn hooks_rules_settable_as_raw_json() {
        let f = tmp();
        let p = f.path();
        set_at(
            p,
            "hooks.rules",
            r#"[{"match":{"action":"crawl.*"},"http":"http://127.0.0.1:8790/events"}]"#,
        )
        .unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        let rules = cfg.hooks.unwrap().rules.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].http.as_deref(), Some("http://127.0.0.1:8790/events"));
        assert_eq!(rules[0].r#match.as_ref().unwrap().action.as_deref(), Some("crawl.*"));

        // Invalid JSON is a clean rejection, not a panic.
        assert!(set_at(p, "hooks.rules", "not json").is_err());
    }

    #[test]
    fn unknown_key_is_rejected_with_suggestion() {
        let f = tmp();
        let err = set_at(f.path(), "redis.hsot", "x").unwrap_err().to_string();
        assert!(err.contains("unknown config key"), "{err}");
        assert!(err.contains("did you mean `redis.host`?"), "suggests the near key: {err}");
    }

    #[test]
    fn secret_key_is_refused_with_keychain_pointer() {
        let f = tmp();
        let err = set_at(f.path(), "redis.password", "leaked").unwrap_err().to_string();
        assert!(err.contains("secret"), "{err}");
        assert!(err.contains("security add-generic-password"), "points at the keychain form: {err}");
        assert!(err.contains("darkmux-redis"), "names the item: {err}");
        // And nothing was written.
        assert!(std::fs::read_to_string(f.path()).unwrap_or_default().trim().is_empty());
    }

    #[test]
    fn bad_value_type_is_rejected() {
        let f = tmp();
        assert!(set_at(f.path(), "redis.port", "not-a-number").is_err());
        // (#2774 review C7) `yes` is now ACCEPTED — the env tier always
        // took it, and the two surfaces disagreeing about what a boolean
        // is was the finding. A token NEITHER side recognizes is still
        // refused; see `config_set_accepts_exactly_the_boolean_vocabulary_
        // the_env_tier_does` for the shared vocabulary.
        assert!(set_at(f.path(), "redis.enabled", "yes").is_ok());
        assert!(set_at(f.path(), "redis.enabled", "maybe").is_err(), "an unrecognized token is refused");
        let err = set_at(f.path(), "fleet.mode", "hubb").unwrap_err().to_string();
        assert!(err.contains("fleet.mode") && err.contains("`hubb`") && err.contains("standalone"), "{err}");
    }

    #[test]
    fn thermal_state_typo_is_rejected_not_silently_stored() {
        // (#2110/#2109 review finding 6) A typo used to parse cleanly as
        // Ty::Str and silently invert the governor's intent (see
        // Ty::ThermalState's own doc). This proves it's now rejected.
        let f = tmp();
        let err = set_at(f.path(), "runtime.thermal.pause_at", "seroius").unwrap_err().to_string();
        assert!(err.contains("not a valid thermal state"), "{err}");
        assert!(err.contains("serious"), "error should list valid values: {err}");
    }

    #[test]
    fn thermal_state_accepts_valid_tokens_case_insensitively() {
        let f = tmp();
        set_at(f.path(), "runtime.thermal.pause_at", "SERIOUS").unwrap();
        assert!(get_at(f.path(), "runtime.thermal.pause_at").unwrap().contains("serious"));
        set_at(f.path(), "runtime.thermal.resume_at", "fair").unwrap();
        assert!(get_at(f.path(), "runtime.thermal.resume_at").unwrap().contains("fair"));
    }

    #[test]
    fn thermal_ladder_keys_are_settable_and_typed() {
        // (#2774) The escalation ladder's own knobs — same registry-driven
        // path the pre-existing thermal keys use, no bespoke plumbing.
        let f = tmp();
        set_at(f.path(), "runtime.thermal.duty_delay_ms", "20000").unwrap();
        assert!(get_at(f.path(), "runtime.thermal.duty_delay_ms").unwrap().contains("20000"));
        set_at(f.path(), "runtime.thermal.ratchet_factor", "3").unwrap();
        assert!(get_at(f.path(), "runtime.thermal.ratchet_factor").unwrap().contains('3'));
        set_at(f.path(), "runtime.thermal.episode_threshold", "0").unwrap();
        assert!(get_at(f.path(), "runtime.thermal.episode_threshold").unwrap().contains('0'));
        set_at(f.path(), "runtime.thermal.tier4_enabled", "false").unwrap();
        assert!(get_at(f.path(), "runtime.thermal.tier4_enabled").unwrap().contains("false"));

        assert!(
            set_at(f.path(), "runtime.thermal.duty_delay_ms", "not-a-number").is_err(),
            "still typed as Ty::Uint — a non-numeric value must be rejected"
        );
        // (#2774 review C7) `yes` is the env tier's own vocabulary and is
        // now accepted here too — an operator disabling a safety tier must
        // not have to guess which of two spellings each surface takes.
        set_at(f.path(), "runtime.thermal.tier4_enabled", "yes").unwrap();
        assert!(get_at(f.path(), "runtime.thermal.tier4_enabled").unwrap().contains("true"));
        assert!(
            set_at(f.path(), "runtime.thermal.tier4_enabled", "sometimes").is_err(),
            "still typed as Ty::Bool — a token neither surface recognizes is refused, not guessed"
        );
    }

    #[test]
    fn get_reports_value_or_unset() {
        let f = tmp();
        set_at(f.path(), "machine_id", "studio").unwrap();
        assert!(get_at(f.path(), "machine_id").unwrap().contains("studio"));
        assert!(get_at(f.path(), "redis.host").unwrap().contains("unset"));
    }

    #[test]
    fn set_preserves_other_keys() {
        let f = tmp();
        set_at(f.path(), "machine_id", "studio").unwrap();
        set_at(f.path(), "redis.host", "h").unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(f.path()).unwrap()).unwrap();
        assert_eq!(v["machine_id"], Value::String("studio".into()), "first key survives the second set");
        assert_eq!(v["redis"]["host"], Value::String("h".into()));
    }

    /// (#2947) Conformance, `config set` half: for EVERY registered enum
    /// setting, an unknown value is refused (naming the key, the raw value
    /// and every valid value with its meaning) and leaves the file
    /// untouched; every valid value is accepted in any case and stored
    /// canonically; and `config set <key>` with no value lists every valid
    /// value with its meaning. Iterates the registry, so a new setting is
    /// covered by registering it.
    #[test]
    fn every_registered_enum_setting_is_validated_and_described_by_config_set() {
        for s in config_enum::ENUM_SETTINGS.iter().filter(|s| !s.is_per_item()) {
            let f = tmp();
            let err = set_at(f.path(), s.key, "zz-unknown").unwrap_err().to_string();
            assert!(err.contains(s.key) && err.contains("`zz-unknown`"), "{}: {err}", s.key);
            for (t, m) in s.values {
                assert!(err.contains(t) && err.contains(m), "{}: `{t}` / meaning missing: {err}", s.key);
            }
            assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "", "{}: a refused value wrote the file", s.key);
            for (t, _) in s.values {
                set_at(f.path(), s.key, &format!(" {} ", t.to_ascii_uppercase())).unwrap();
                assert_eq!(get_at(f.path(), s.key).unwrap(), format!("\"{t}\""), "{}", s.key);
            }
            let help = describe_key_at(f.path(), s.key).unwrap();
            for (t, m) in s.values {
                assert!(help.contains(t) && help.contains(m), "{}: `{t}` missing from {help}", s.key);
            }
        }
    }

    /// (#2947) THE conformance test for the enum-settings rule, over every
    /// surface at once. For EVERY registry entry, an unknown value set via
    /// the env tier (when the entry has an env var) and via the config
    /// file tier must:
    ///
    /// - make `preflight(scope)` refuse for every scope the entry lists,
    ///   naming the raw value, where it was set, and every valid value (and
    ///   leave every scope the entry does NOT list alone). A listed scope
    ///   refuses even when one particular run through it would never read
    ///   the setting (a tool-less remote dispatch and the thermal ladder,
    ///   say): the scopes are where the setting COULD be consumed, and bad
    ///   config is bad config;
    /// - make its `darkmux doctor` row Fail;
    /// - be refused by `darkmux config set`;
    /// - and the help block must list its values with their meanings.
    ///
    /// It iterates `ENUM_SETTINGS`, so a new enum setting is held to all of
    /// it by being registered. That the ENTRY POINTS call `preflight` is
    /// proven separately, by spawning them (`tests/cli.rs`,
    /// `every_enum_setting_is_refused_by_every_cli_entry_point_that_consumes_it`
    /// and `radio_refuses_bad_enum_config_before_routing`) and by calling
    /// the primitives (darkmux-crew, darkmux-lab, darkmux-fleet,
    /// darkmux-serve's listener), since a direct `preflight` call cannot
    /// show that.
    #[serial_test::serial]
    #[test]
    fn every_enum_setting_obeys_the_rule_on_every_surface() {
        use config_enum::{preflight, SetIn, Scope, ENUM_SETTINGS};
        let help = config_enum::help_block();
        for s in ENUM_SETTINGS {
            let mut tiers: Vec<(SetIn, &str)> = vec![(SetIn::Config(config_enum::config_path_of(s)), "zz-bad-config")];
            if let Some(var) = s.env {
                tiers.push((SetIn::Env(var), "zz-bad-env"));
            }
            for (set_in, raw) in tiers {
                let _guard;
                match &set_in {
                    SetIn::Env(var) => {
                        _guard = None;
                        unsafe { std::env::set_var(var, raw) };
                    }
                    SetIn::Config(_) => {
                        let cfg = config_enum::config_with_value(s, raw);
                        _guard = Some(darkmux_types::config_access::set_config_for_test(cfg));
                    }
                    SetIn::Profiles(_) => unreachable!("a config.json setting is never set in profiles.json"),
                }
                // Preflight, per scope.
                for scope in Scope::ALL {
                    let r = preflight(scope);
                    if s.scopes.contains(&scope) {
                        let msg = r.expect_err(&format!("{} via {set_in}: {scope:?} must refuse", s.key)).to_string();
                        assert!(msg.contains(&format!("`{raw}`")), "{msg}");
                        assert!(msg.contains(&set_in.to_string()), "names where it was set: {msg}");
                        for (t, m) in s.values {
                            assert!(msg.contains(t) && msg.contains(m), "{}: `{t}` missing: {msg}", s.key);
                        }
                    } else {
                        assert!(r.is_ok(), "{} via {set_in}: {scope:?} does not consume it but refused: {r:?}", s.key);
                    }
                }
                // Doctor.
                let row = darkmux_doctor::check_enum_settings()
                    .into_iter()
                    .find(|c| c.status == darkmux_doctor::Status::Fail)
                    .unwrap_or_else(|| panic!("{} via {set_in}: no doctor Fail row", s.key));
                assert_eq!(row.status, darkmux_doctor::Status::Fail, "{} via {set_in}: {row:?}", s.key);
                assert!(row.message.contains(&format!("`{raw}`")), "{row:?}");
                if let SetIn::Env(var) = &set_in {
                    unsafe { std::env::remove_var(var) };
                }
                drop(_guard);
            }
            // config set refuses (the file tier's write surface).
            let f = tmp();
            match s.key.split_once("[].") {
                // A per-item setting is written through its list key.
                Some((list, item)) => {
                    let mut rule = Value::Object(Default::default());
                    set_path(&mut rule, item, Value::String("zz-bad".into()));
                    rule["http"] = Value::String("http://127.0.0.1:9/x".into());
                    let json = serde_json::to_string(&Value::Array(vec![rule])).unwrap();
                    let err = set_at(f.path(), list, &json).unwrap_err().to_string();
                    assert!(err.contains("`zz-bad`"), "{}: {err}", s.key);
                }
                None => {
                    assert!(set_at(f.path(), s.key, "zz-bad").is_err(), "{}: config set accepted a bad value", s.key);
                }
            }
            assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "", "{}: a refused value was written", s.key);
            // Help.
            for (t, m) in s.values {
                assert!(help.contains(t) && help.contains(m), "{}: help lacks `{t}`", s.key);
            }
            // Clean again: every scope passes.
            for scope in Scope::ALL {
                assert!(preflight(scope).is_ok(), "{}: {scope:?} still refusing after cleanup", s.key);
            }
        }
    }

    /// (#2988 follow-up) `config set` refuses a retired key with the line
    /// naming its replacement, not a near-miss guess, and the two serve
    /// auth switches are settable booleans.
    #[test]
    fn config_set_names_the_replacement_for_a_retired_key() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let err = set_at(&path, "runtime.daemon_auth_enabled", "true").unwrap_err().to_string();
        assert!(err.contains("serve.token_keychain") && err.contains("serve.read_auth"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}", "nothing was written");
        assert!(set_at(&path, "serve.token_keychain", "true").is_ok());
        assert!(set_at(&path, "serve.read_auth", "true").is_ok());
        assert!(set_at(&path, "serve.read_auth", "maybe").is_err());
    }

    /// (#3036) The removed `machine_rollup` keys are named as removed, never
    /// answered with a near-miss like `audit.enabled`.
    #[test]
    fn config_set_names_the_removed_machine_rollup_keys() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        for key in ["machine_rollup.enabled", "machine_rollup.period_seconds", "runtime.log_level"] {
            let err = set_at(&path, key, "true").unwrap_err().to_string();
            assert!(err.contains("removed in 5.0") && !err.contains("audit.enabled"), "{key}: {err}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}", "nothing was written");
    }

    /// (#3795) A relative `dirs.skills` names a different skills source in
    /// every directory, which brings the working directory back as a source
    /// `init` installs from. `config set` refuses it, naming the key and the
    /// value, and writes nothing; an absolute or `~`-rooted value is set.
    #[test]
    fn config_set_refuses_a_relative_skills_dir_and_takes_an_absolute_or_home_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        for relative in ["skills", "./skills", "../x/skills"] {
            let err = set_at(&path, "dirs.skills", relative).unwrap_err().to_string();
            assert!(err.contains("dirs.skills") && err.contains(&format!("({relative})")) && err.contains("absolute"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}", "nothing was written");
        }
        for ok in ["/abs/skills", "~/skills"] {
            set_at(&path, "dirs.skills", ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
    }

    /// `config set` refuses a retired key, naming what replaced it, and writes
    /// nothing.
    #[test]
    fn config_set_refuses_a_retired_key_naming_the_replacement() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let err = set_at(&path, "dirs.crew", "/x").unwrap_err().to_string();
        assert!(err.contains("`dirs.crew`") && err.contains("DARKMUX_HOME"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}", "nothing was written");
    }

    /// (#3035) `config set` refuses each retired `remote.*` key naming the
    /// `endpoints.<id>.limits` field that replaced it, and writes nothing.
    #[test]
    fn config_set_refuses_a_retired_remote_key_naming_the_endpoint_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        for (key, field) in [
            ("remote.max_tokens_per_step", "limits.tokens_per_dispatch"),
            ("remote.step_budget_policy", "limits.policy"),
            ("remote.concurrent_cap", "limits.concurrent_calls"),
        ] {
            let err = set_at(&path, key, "1").unwrap_err().to_string();
            assert!(err.contains(key) && err.contains(field), "{err}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}", "nothing was written");
    }

    /// (#2947 rename) `config set` refuses every retired spelling of every
    /// registered scalar setting and suggests the new word; doctor says the
    /// same (the summary carries the rename).
    #[serial_test::serial]
    #[test]
    fn config_set_and_doctor_name_the_replacement_for_a_retired_spelling() {
        let mut exercised = 0;
        for s in config_enum::ENUM_SETTINGS.iter().filter(|s| !s.is_per_item()) {
            for (old, new) in s.retired {
                let f = tmp();
                let err = set_at(f.path(), s.key, old).unwrap_err().to_string();
                assert!(err.contains(&format!("renamed to `{new}`")), "{err}");
                assert!(err.contains(&format!("darkmux config set {} {new}", s.key)), "{err}");
                let _g = darkmux_types::config_access::set_config_for_test(config_enum::config_with_value(s, old));
                let row = darkmux_doctor::check_enum_settings()
                    .into_iter()
                    .find(|c| c.status == darkmux_doctor::Status::Fail)
                    .expect("doctor fails a retired spelling");
                assert!(row.message.contains(&format!("was renamed to `{new}` in 5.0")), "{row:?}");
                assert!(row.hint.unwrap_or_default().contains(&format!("config set {} {new}", s.key)));
                exercised += 1;
            }
        }
        assert!(exercised >= 2);
    }

    /// (#2947 review C7) `config set <key>` with no value names a stored
    /// invalid value as invalid.
    #[test]
    fn describe_names_a_stored_invalid_value_as_invalid() {
        let f = tmp();
        std::fs::write(f.path(), r#"{"fleet":{"mode":"hubb"}}"#).unwrap();
        let out = describe_key_at(f.path(), "fleet.mode").unwrap();
        assert!(out.contains("\"hubb\" - not a valid value"), "{out}");
        std::fs::write(f.path(), r#"{"fleet":{"mode":"hub"}}"#).unwrap();
        let out = describe_key_at(f.path(), "fleet.mode").unwrap();
        assert!(!out.contains("not a valid value"), "{out}");
        // (#2947 review C-f) A stored retired spelling names its replacement.
        std::fs::write(f.path(), r#"{"runtime":{"detection":{"degeneracy":{"policy":"enforce"}}}}"#).unwrap();
        let out = describe_key_at(f.path(), "runtime.detection.degeneracy.policy").unwrap();
        // On the STORED line, not merely in the value list's retired note.
        assert!(
            out.contains("stored in config.json: \"enforce\" - not a valid value: `enforce` was renamed to `conclude` in 5.0"),
            "{out}"
        );
    }

    #[test]
    fn config_list_value_help_is_for_a_terminal_only() {
        assert!(show_value_help_on_list(true, false));
        assert!(!show_value_help_on_list(false, false), "piped or captured stderr gets nothing");
        assert!(!show_value_help_on_list(true, true), "a console panel gets nothing");
    }

    /// (#2947) Help lists every registered enum setting's values with their
    /// meanings: the block `config list` prints and `config set --help` /
    /// `config list --help` carry as their long help.
    #[test]
    fn the_help_block_lists_every_enum_setting_with_its_values_and_meanings() {
        let help = config_enum::help_block();
        for s in config_enum::ENUM_SETTINGS {
            assert!(help.contains(s.key), "{} missing from help", s.key);
            if let Some(e) = s.env {
                assert!(help.contains(e), "{e} missing from help");
            }
            for (t, m) in s.values {
                assert!(help.contains(t) && help.contains(m), "{}: `{t}` missing from help", s.key);
            }
        }
        use clap::CommandFactory;
        let mut cmd = crate::cli::Cli::command();
        let config = cmd.find_subcommand_mut("config").expect("config verb");
        for verb in ["set", "list"] {
            let long = config
                .find_subcommand_mut(verb)
                .expect(verb)
                .render_long_help()
                .to_string();
            for s in config_enum::ENUM_SETTINGS {
                assert!(long.contains(s.key), "`config {verb} --help` does not list {}", s.key);
            }
        }
    }

    /// (#2947) The unregistered-enum guard, `config set` half: no key in the
    /// static `KEYS` table is also a registry key (the registry owns every
    /// enum key), and `Ty` has no way to constrain a string other than
    /// `Ty::Enum(<registry entry>)`, so a new enum-valued key cannot be
    /// validated here without being registered. What this cannot see: a
    /// key typed `Ty::Str` whose values are an enum in meaning; that shape
    /// is caught only if it has a Rust enum (see darkmux-types'
    /// `every_enum_in_the_config_schema_is_registered`).
    #[test]
    fn no_static_key_shadows_an_enum_setting() {
        for (k, _) in KEYS {
            assert!(config_enum::setting(k).is_none(), "`{k}` is in KEYS AND the enum registry");
        }
    }

    /// Drift guard: every visible key `with_defaults()` writes must be settable
    /// via `config set` — so adding a visible config field without a registry
    /// entry fails here, not silently at an operator's `config set`.
    #[test]
    fn every_with_defaults_key_is_settable() {
        let v = serde_json::to_value(DarkmuxConfig::with_defaults()).unwrap();
        let mut leaves = Vec::new();
        collect_leaves(&v, String::new(), &mut leaves);
        for leaf in leaves {
            // `schema_version` is managed, not operator-set.
            if leaf == "schema_version" {
                continue;
            }
            assert!(
                key_type(&leaf).is_some(),
                "with_defaults writes `{leaf}` but it isn't in the config-set KEYS registry — add it"
            );
        }
    }

    fn collect_leaves(v: &Value, prefix: String, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, val) in map {
                    let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                    collect_leaves(val, path, out);
                }
            }
            _ => out.push(prefix),
        }
    }

    /// Reverse drift guard: a typo IN the registry (a key that isn't a real
    /// typed field) would land in `extras` on parse and pass silently — the
    /// re-parse gate is lenient about unknown keys. Assert each KEYS key, when
    /// set, leaves EVERY extras map empty, i.e. it resolves to a typed field.
    #[test]
    fn every_keys_entry_resolves_to_a_typed_field() {
        for (key, ty) in all_keys() {
            let sentinel = match ty {
                Ty::Bool => Value::Bool(true),
                Ty::Uint => serde_json::json!(1),
                Ty::Float => serde_json::json!(0.5),
                Ty::Str => Value::String("standalone".into()),
                // (#2947) The entry's own shipped token.
                Ty::Enum(s) => Value::String(s.shipped().expect("a scalar enum setting has a shipped value").into()),
                Ty::StrList => serde_json::json!(["sentinel"]),
                // An empty array is valid JSON that parses cleanly to an
                // empty `Vec<HookRule>` — sufficient to prove the KEY
                // resolves to the typed `hooks.rules` field rather than
                // overflowing into `extras`.
                Ty::Json => serde_json::json!([]),
            };
            let mut root = Value::Object(Default::default());
            set_path(&mut root, key, sentinel);
            let cfg: DarkmuxConfig = serde_json::from_value(root).unwrap();
            assert_eq!(
                total_extras(&cfg),
                0,
                "KEYS key `{key}` is not a real typed field — it overflowed into `extras` (registry typo)"
            );
        }
    }

    /// Sum of every `extras` overflow map in a parsed config — non-zero means an
    /// unknown key landed in forward-compat overflow rather than a typed field.
    fn total_extras(c: &DarkmuxConfig) -> usize {
        c.extras.len()
            + c.dirs.as_ref().map_or(0, |x| x.extras.len())
            + c.redis.as_ref().map_or(0, |x| x.extras.len())
            + c.audit.as_ref().map_or(0, |x| x.extras.len())
            + c.runtime.as_ref().map_or(0, |x| x.extras.len())
            + c.fleet.as_ref().map_or(0, |x| {
                x.extras.len()
                    + x.identity.as_ref().map_or(0, |i| i.extras.len())
                    + x.listener.as_ref().map_or(0, |l| l.extras.len())
            })
            + c.cmd.as_ref().map_or(0, |x| x.extras.len())
            + c.hooks.as_ref().map_or(0, |x| x.extras.len())
    }

    #[test]
    fn get_on_a_secret_key_points_at_the_keychain() {
        let f = tmp();
        let out = get_at(f.path(), "redis.password").unwrap();
        assert!(out.contains("Keychain"), "{out}");
        assert!(out.contains("darkmux-redis"), "names the item: {out}");
    }

    /// Canary for the secret-in-file tests. Not a credential — it exists so an
    /// assertion can prove the real value never reaches an output surface.
    const CANARY: &str = "NOT-A-REAL-SECRET-canary";

    fn write_cfg_with_secret(p: &Path) {
        std::fs::write(
            p,
            format!(
                r#"{{"schema_version":"1.2","machine_id":"testbox","redis":{{"enabled":true,"host":"127.0.0.1","password":"{CANARY}"}}}}"#
            ),
        )
        .unwrap();
    }

    /// `config get <secret>` answered "darkmux never stores it in config.json"
    /// WITHOUT opening the file — it short-circuited on `SECRET_KEYS` before
    /// `load_object`. The claim is also false in a reachable state:
    /// `#[serde(flatten)] extras` plus a whole-root writeback preserves a
    /// hand-added key across every `config set`. So the one command an
    /// operator runs to check whether a secret leaked into their config
    /// actively reassured them it hadn't.
    #[test]
    fn get_on_a_secret_key_reports_it_when_the_file_actually_has_one() {
        let f = tmp();
        write_cfg_with_secret(f.path());
        let out = get_at(f.path(), "redis.password").unwrap();
        assert!(
            !out.contains("never stores it in config.json"),
            "must not claim absence without having looked: {out}"
        );
        assert!(out.to_lowercase().contains("present"), "must say it IS in the file: {out}");
        assert!(!out.contains(CANARY), "must not echo the value while reporting it: {out}");
    }

    /// The other half: with no such key in the file, say so without
    /// over-claiming about what darkmux "never" does.
    #[test]
    fn get_on_a_secret_key_absent_from_the_file_says_so_without_overclaiming() {
        let f = tmp();
        std::fs::write(f.path(), r#"{"schema_version":"1.2"}"#).unwrap();
        let out = get_at(f.path(), "redis.password").unwrap();
        assert!(out.contains("darkmux-redis"), "still names the Keychain item: {out}");
        assert!(!out.contains("never stores"), "no universal claim: {out}");
    }

    /// `config list` printed the file verbatim, so a hand-added secret reached
    /// the terminal — and any agent-session transcript. It also feeds
    /// `radio_answer::config_block` as the live config-surface grounding, so
    /// redacting here covers both consumers at one layer.
    #[test]
    fn list_redacts_a_secret_that_was_hand_added_to_the_file() {
        let f = tmp();
        write_cfg_with_secret(f.path());
        let out = list_at(f.path()).unwrap();
        assert!(!out.contains(CANARY), "the value must never reach stdout: {out}");
        assert!(out.contains("redacted"), "the key is still shown, marked: {out}");
        assert!(out.contains("machine_id"), "the rest of the config still renders: {out}");
    }

    /// (#2774 review C7) The two surfaces an operator can set a boolean
    /// through — `DARKMUX_*` env and `darkmux config set` — must agree on
    /// what a boolean IS. They did not: `yes` was accepted by env and
    /// refused by `config set`, on a knob (`runtime.thermal.tier4_enabled`)
    /// that disables a safety tier. This pins the shared vocabulary from
    /// BOTH directions, so widening one side without the other goes red.
    #[test]
    fn config_set_accepts_exactly_the_boolean_vocabulary_the_env_tier_does() {
        use darkmux_types::config_access::parse_bool_token;
        for tok in ["true", "1", "yes", "on", "TRUE", " Yes "] {
            assert_eq!(parse_bool_token(tok), Some(true), "env tier: {tok}");
            assert_eq!(
                parse_value(Ty::Bool, tok).unwrap(),
                Value::Bool(true),
                "config set must accept the same token the env tier does: {tok}"
            );
        }
        for tok in ["false", "0", "no", "off", "FALSE", " Off "] {
            assert_eq!(parse_bool_token(tok), Some(false), "env tier: {tok}");
            assert_eq!(
                parse_value(Ty::Bool, tok).unwrap(),
                Value::Bool(false),
                "config set must accept the same token the env tier does: {tok}"
            );
        }
        // And a token NEITHER side recognizes is refused here, named — not
        // silently coerced to one of the two answers.
        assert_eq!(parse_bool_token("maybe"), None);
        let err = parse_value(Ty::Bool, "maybe").unwrap_err();
        assert!(format!("{err:#}").contains("maybe"), "got: {err:#}");
    }
}
