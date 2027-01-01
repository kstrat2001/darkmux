//! `darkmux config set/get/list` over `~/.darkmux/config.json`: copy-pasteable fixes instead of hand edits.
//! Secrets are not config: `set` refuses them and names the Keychain form. Why: #937.

use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use darkmux_profiles::registry_write::{self, WriteError};
use darkmux_types::config::DarkmuxConfig;
use darkmux_types::config_enum::{self, EnumSetting};
use darkmux_types::paths::{ResolveScope, resolve};
use darkmux_types::panel_audience::withhold_credentials;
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
    /// Print a key's value as stored in config.json (the durable setting),
    /// with a hook header's value or a URL's credentials redacted.
    /// `darkmux doctor` shows the fully RESOLVED value with provenance
    /// (env > config.json > built-in default).
    Get {
        /// Dotted config key.
        key: String,
    },
    /// Print the full config.json (the durable settings on this machine),
    /// redacted as in `get`; then, at a terminal (on stderr, so the JSON on stdout stays
    /// parseable), every enum-valued setting with its valid values and
    /// their meanings.
    #[command(after_long_help = config_enum::help_block())]
    List,
}

#[derive(Clone, Copy)]
enum Ty {
    Str,
    Bool,
    Uint,
    Float,
    /// The only way `config set` constrains a string to a token set, so an enum key must be registered. Why: #2947.
    Enum(&'static EnumSetting),
    /// Replaces the whole array (no incremental add); an empty string clears it. Why: #1685.
    StrList,
    /// Any valid JSON; semantic checks are `HookSink`'s and doctor's, per contract 7. Why: #2093.
    Json,
}

/// A key not listed here is refused with a suggestion; secrets and `schema_version` are absent on purpose.
/// `role_profiles.<role>` keys are dynamic, so `key_type` takes that prefix directly. Why: #1475.
const KEYS: &[(&str, Ty)] = &[
    ("machine_id", Ty::Str),
    ("lms_bin", Ty::Str),
    ("engines.tensorfold.bin", Ty::Str),
    ("engines.flint.bin", Ty::Str),
    ("default_engine", Ty::Str),
    // Checked for a scheme before it is written. Why: #3827.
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
    ("runtime.step_command_timeout_seconds", Ty::Uint),
    // `0` (the default) means unbounded. Why: #2678.
    ("runtime.mission_wall_clock_timeout_seconds", Ty::Uint),
    // Its own ceiling, never the hosted-endpoint cap. Why: #2394.
    ("runtime.dispatch_free_concurrency", Ty::Uint),
    // Absent derives the cap live from the instance's declared PARALLEL. A runtime knob missing here
    // is settable nowhere. Why: #2772, #2195.
    ("runtime.local_dispatch_concurrency", Ty::Uint),
    ("runtime.max_turns", Ty::Uint),
    ("runtime.max_tokens", Ty::Uint),
    ("runtime.max_tokens_per_call", Ty::Uint),
    ("runtime.reasoning_checkpoint_interval_tokens", Ty::Uint),
    // Bounds every call that does not carry the reasoning bound. Why: #2171.
    ("runtime.generation_checkpoint_interval_tokens", Ty::Uint),
    // A runtime knob forgotten in this table has broken main twice. Why: #2195.
    ("runtime.max_stall_recoveries", Ty::Uint),
    ("runtime.strict_selection", Ty::Bool),
    ("runtime.feedback_injection", Ty::Bool),
    ("runtime.default_role", Ty::Str),
    ("runtime.check_updates", Ty::Bool),
    ("runtime.daemon_cors_origins", Ty::Str),
    ("runtime.injected_context_fraction", Ty::Float),
    ("runtime.acp_idle_exit_minutes", Ty::Uint),
    ("runtime.turn_delay_ms", Ty::Uint),
    // `0` disables it. Why: #2107.
    ("runtime.host_sampler_interval_ms", Ty::Uint),
    // `0` is off, clamped 100..=1000. Why: #2928.
    ("runtime.live_sample_ms", Ty::Uint),
    // `0` disables pruning, never "retain nothing". Why: #2653.
    ("runtime.liveness_retention_hours", Ty::Uint),
    ("runtime.verbose", Ty::Bool),
    // A string: a bare uid stays `"1000"`. Why: #3275.
    ("runtime.container_user", Ty::Str),
    ("runtime.tests_on_host", Ty::Bool),
    // Checked before it is written. Why: #3112.
    ("sandbox.memory", Ty::Str),
    // The enum-valued thermal and fleet keys are not listed: `key_type` reads them from the registry. Why: #2947.
    ("runtime.thermal.enabled", Ty::Bool),
    ("runtime.thermal.resume_hold_ms", Ty::Uint),
    ("runtime.thermal.max_pause_ms", Ty::Uint),
    ("runtime.thermal.min_cpu_speed_limit_pct", Ty::Uint),
    ("runtime.thermal.speed_limit_hold_samples", Ty::Uint),
    ("runtime.thermal.duty_delay_ms", Ty::Uint),
    ("runtime.thermal.ratchet_factor", Ty::Uint),
    ("runtime.thermal.episode_threshold", Ty::Uint),
    ("runtime.thermal.tier4_enabled", Ty::Bool),
    // `fleet.accept_work.*` has no `config set` form: `darkmux machine trust` writes it. Why: #2916.
    ("fleet.identity.bin", Ty::Str),
    ("fleet.listener.enabled", Ty::Bool),
    ("fleet.listener.port", Ty::Uint),
    // Meaningful on the hub only. Why: #3022.
    ("fleet.defaults.radio.answerer_profile", Ty::Str),
    // A machine with no battery is never gated by these. Why: #2706.
    ("power.min_battery_pct", Ty::Uint),
    ("power.refuse_start_below_min", Ty::Bool),
    ("power.pause_running_below_min", Ty::Bool),
    ("mission.stale_active_days", Ty::Uint),
    // `radio.router_profile` is gone: the routing seat runs on the utility model. Why: #2914.
    ("radio.answerer_profile", Ty::Str),
    ("radio.humor", Ty::Uint),
    ("dirs.flows", Ty::Str),
    ("dirs.skills", Ty::Str),
    ("dirs.templates", Ty::Str),
    ("dirs.identity", Ty::Str),
    ("dirs.fleet_file", Ty::Str),
    // The settable-keys guard walks `with_defaults()`, where `dirs` is `None`: add a `DirsConfig`
    // field here by hand. Why: #1585.
    ("dirs.lab", Ty::Str),
    ("dirs.findings", Ty::Str),
    ("dirs.mods", Ty::Str),
    ("cmd.enabled", Ty::Bool),
    ("cmd.allowed", Ty::StrList),
    ("clients.profiles", Ty::StrList),
    ("clients.preview.enabled", Ty::Bool),
    ("clients.preview.idle_minutes", Ty::Uint),
    ("clients.pairing.verified_teams", Ty::StrList),
    ("clients.pairing.dialog", Ty::Bool),
    // `hooks.rules` is settable only as a whole, as raw JSON (`Ty::Json`). Why: #2093.
    ("hooks.enabled", Ty::Bool),
    ("hooks.outbox_dir", Ty::Str),
    ("hooks.rules", Ty::Json),
    // Operator-tunable: a runaway or oversized adapter output is a terminal per-line failure. Why: #2183.
    ("hooks.jq_timeout_ms", Ty::Uint),
    ("hooks.jq_max_output_bytes", Ty::Uint),
    ("hooks.max_outbox_mb", Ty::Uint),
    // A port past 65535 fails `set_at`'s re-parse; `serve.token` is a secret, refused above. Why: #2765.
    ("serve.port", Ty::Uint),
    ("serve.bind", Ty::Str),
    ("serve.token_keychain", Ty::Bool),
    ("serve.read_auth", Ty::Bool),
];

/// Refused with the `security` form, not "unknown key", so the operator learns where the secret goes.
const SECRET_KEYS: &[(&str, &str)] = &[
    ("redis.password", "darkmux-redis"),
    ("redis.requirepass", "darkmux-redis"),
    ("serve.token", "darkmux-serve-token"),
    ("runtime.serve_token", "darkmux-serve-token"),
];

/// `2` for `config set <key>` with no value: it describes the key and still fails a script. Why: #2947.
pub fn run(cmd: ConfigCmd) -> Result<i32> {
    // User scope, as `DarkmuxConfig::load_resolved`: there is no per-project config.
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
            let listed = list_warned(&path, darkmux_types::panel_audience::remote())?;
            println!("{listed}");
            // stderr, so `config list | jq` parses, and only at a terminal: the console panel shows stderr as a warning.
            // Why: #2947.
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

fn get_warned(path: &Path, key: &str) -> Result<String> {
    warn_about_duplicates(path);
    get_at(path, key)
}

fn list_warned(path: &Path, remote: bool) -> Result<String> {
    warn_about_duplicates(path);
    list_for(path, remote)
}

/// One key's value as a command prints it, judged at its place in the file.
fn shown_at(root: &Value, key: &str) -> Option<Value> {
    let mut only = Value::Object(Default::default());
    set_path(&mut only, key, get_path(root, key)?.clone());
    withhold_credentials(&mut only);
    get_path(&only, key).cloned()
}

/// The `role_profiles.<role>` map is dynamic: only its shape is checked here; [`check_role_binding`] checks
/// the role and the profile. Why: #1475.
fn key_type(key: &str) -> Option<Ty> {
    if let Some(role) = key.strip_prefix("role_profiles.") {
        return (!role.is_empty() && !role.contains('.')).then_some(Ty::Str);
    }
    // Scalar enum settings only: a per-item one is checked when `hooks.rules` is set whole.
    if let Some(setting) = config_enum::setting(key).filter(|s| !s.is_per_item()) {
        return Some(Ty::Enum(setting));
    }
    KEYS.iter().find(|(k, _)| *k == key).map(|(_, t)| *t)
}

fn show_value_help_on_list(stderr_is_tty: bool, under_panel: bool) -> bool {
    stderr_is_tty && !under_panel
}

/// The dynamic `role_profiles.<role>` map is not enumerable and is not included.
fn all_keys() -> Vec<(&'static str, Ty)> {
    KEYS.iter()
        .copied()
        .chain(config_enum::ENUM_SETTINGS.iter().filter(|s| !s.is_per_item()).map(|s| (s.key, Ty::Enum(s))))
        .collect()
}

fn shown_stored(path: &Path, key: &str) -> String {
    let shown = load_object(path).ok().and_then(|root| shown_at(&root, key));
    shown.map_or_else(|| "(unset)".to_string(), |v| v.to_string())
}

/// For an enum key: every valid value with its meaning, its env var and the shipped default. Why: #2947.
fn describe_key_at(path: &Path, key: &str) -> Result<String> {
    let Some(ty) = key_type(key) else {
        return Err(unknown_key(key));
    };
    let stored_value = load_object(path).ok().and_then(|root| get_path(&root, key).cloned());
    let stored = shown_stored(path, key);
    Ok(match ty {
        Ty::Enum(s) => {
            let stored = match stored_value.as_ref() {
                Some(Value::String(raw)) if s.canonical(raw).is_none() => match s.renamed(raw) {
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

fn refuse_unsettable_key(key: &str, value: &str) -> Result<()> {
    if let Some((_, item)) = SECRET_KEYS.iter().find(|(k, _)| *k == key) {
        bail!(
            "`{key}` is a secret and never lives in config.json — store it in the macOS Keychain:\n  \
             security add-generic-password -U -a \"$USER\" -s {item} -w\n\
             It asks for the value, and keeps up to 128 characters of it."
        );
    }
    // A retired or renamed key names what replaced it, never a near-miss guess.
    if let Some(line) = darkmux_types::user_files::config_retired(key) {
        bail!("`{key}`: {}", darkmux_types::user_files::retired_line_with(&line, Some(value)));
    }
    // Radio routing runs on the utility model, so a binding for it could never be honored. Why: #2914.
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

/// Why: #3837.
fn create_private_parent(path: &Path) -> Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else { return Ok(()) };
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(parent).with_context(|| format!("creating {}", parent.display()))
}

pub(crate) fn set_at(path: &Path, key: &str, value: &str) -> Result<String> {
    refuse_unsettable_key(key, value)?;
    let Some(ty) = key_type(key) else {
        return Err(unknown_key(key));
    };
    // One message: anyhow's Display shows only the top context.
    let parsed = parse_value(ty, value).map_err(|e| anyhow!("invalid value for `{key}`: {e}"))?;
    if is_the_printed_value(path, key, value)? {
        return Ok(format!("`{key}` is left as it is in {}: this is what `darkmux config get` prints for it", path.display()));
    }
    check_value(key, value)?;

    let written = update_config(path, |root| {
        set_path(root, key, parsed.clone());

        // The result must still deserialize, so a write never produces a config the loader rejects.
        let parsed_cfg = serde_json::from_value::<DarkmuxConfig>(root.clone())
            .context("the resulting config.json would not parse — aborting the write")?;
        // Enum-valued fields inside a structured key are checked too, so a typo is refused, not silently unmatched.
        // Why: #2947.
        let bad: Vec<String> = config_enum::ENUM_SETTINGS
            .iter()
            .filter(|s| s.is_per_item() && s.key.starts_with(&format!("{key}[].")))
            .flat_map(|s| config_enum::bad_in(s, &parsed_cfg, |_| None))
            .map(|b| format!("{}. {}", b.summary(), b.valid_line()))
            .collect();
        if !bad.is_empty() {
            bail!("invalid value for `{key}`:\n  {}", bad.join("\n  "));
        }
        Ok(Some(shown_at(root, key)))
    })?;

    Ok(format!(
        "set `{key}` = {} in {}\n{RESTART_CLAUSE}",
        written.flatten().unwrap_or_default(),
        path.display()
    ))
}

/// Whether `value` is what `config get` prints for `key`, with something hidden in it. Edited, it is refused:
/// it would replace a credential with its placeholder. Why: #3726.
fn is_the_printed_value(path: &Path, key: &str, value: &str) -> Result<bool> {
    let given = serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_string()));
    if !any_string(&given, &darkmux_types::url_authority::holds_redacted) {
        return Ok(false);
    }
    if load_object(path).ok().and_then(|root| shown_at(&root, key)) != Some(given) {
        bail!(
            "invalid value for `{key}`: it holds a value `darkmux config` printed as redacted, and writing it would \
             replace the real one. Put the real value back (a hook header can name a Keychain item instead: \
             {{\"keychain_item\": \"<item>\"}})"
        );
    }
    Ok(true)
}

/// Whether `test` holds for a string or a key name of `v`, at any depth.
fn any_string(v: &Value, test: &dyn Fn(&str) -> bool) -> bool {
    match v {
        Value::String(s) => test(s),
        Value::Array(items) => items.iter().any(|item| any_string(item, test)),
        Value::Object(map) => map.iter().any(|(k, child)| test(k) || any_string(child, test)),
        _ => false,
    }
}

/// A `<profile>@<machine>` value is parsed where it is written, not found when the seat is first used.
fn names_the_answering_seat(key: &str) -> bool {
    key == "radio.answerer_profile" || key == "role_profiles.radio-host" || key == FLEET_DEFAULT_SEAT_KEY
}

/// Value checks beyond the field's type, before it is written.
fn check_value(key: &str, value: &str) -> Result<()> {
    check_answering_seat(key, value)?;
    check_role_binding(key, value)?;
    check_default_engine(key, value)?;
    check_container_user(key, value)?;
    check_sandbox_memory(key, value)?;
    check_lmstudio_url(key, value)?;
    check_skills_dir(key, value)?;
    check_json_keys(key, value)
}

/// A JSON value carries keys of its own, judged alone and as typed: a parsed one hides a key written twice.
/// Why: #3723.
fn check_json_keys(key: &str, value: &str) -> Result<()> {
    use darkmux_types::user_files::{config_check_text, Problem};
    if !matches!(key_type(key), Some(Ty::Json)) {
        return Ok(());
    }
    let alone = key.rsplit('.').fold(value.to_string(), |inner, part| format!("{{\"{part}\":{inner}}}"));
    match config_check_text(Path::new("config.json"), &alone).refusal.map(|r| r.problem) {
        Some(Problem::Keys(issues)) => {
            let lines: Vec<String> = issues.iter().map(ToString::to_string).collect();
            Err(anyhow!("invalid value for `{key}`: {}", lines.join("; ")))
        }
        _ => Ok(()),
    }
}

/// Without a `scheme://` no model call can dial it. Why: #3827.
fn check_lmstudio_url(key: &str, value: &str) -> Result<()> {
    if key != "lmstudio_url" {
        return Ok(());
    }
    match darkmux_types::config_access::lmstudio_url_problem_of(value, darkmux_types::config_access::Source::Config) {
        Some(p) => Err(anyhow!("invalid value for `{key}`: {}; the form is {}", p.problem, p.valid)),
        None => Ok(()),
    }
}

/// A relative path names a different skills source in every directory. Why: #3795.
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

fn check_sandbox_memory(key: &str, value: &str) -> Result<()> {
    if key != "sandbox.memory" {
        return Ok(());
    }
    darkmux_types::size::sandbox_memory_bytes(value)
        .map(|_| ())
        .map_err(|why| anyhow!("invalid value for `{key}`: {why}; the form is {}", darkmux_types::size::SANDBOX_MEMORY_FORM))
}

/// Refused before it is written, naming the closest (contract 9). A peer seat skips the registry check;
/// a blank value always clears a binding, since no `config` verb removes one.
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

/// A role of the operator's own exists once its manifest is in the user roles directory.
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

fn closest_hint<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> String {
    darkmux_types::user_files::closest(name, candidates).map(|c| format!("; the closest is `{c}`")).unwrap_or_default()
}

fn is_peer_seat(role: &str, value: &str) -> bool {
    role == "radio-host"
        && darkmux_types::profile_address::ProfileAddress::parse(value).is_ok_and(|a| a.machine.is_some())
}

/// `darkmux machine trust` writes it; the remedy names that command, never a near-miss key.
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

/// Unlike the machine's own seat, it must carry a machine: it is read on other machines. Why: #3022.
const FLEET_DEFAULT_SEAT_KEY: &str = "fleet.defaults.radio.answerer_profile";

/// Config is a process-wide `OnceLock`: a write is invisible to running processes. Stated for every key,
/// as a mechanism, on purpose. Why: #2782.
const RESTART_CLAUSE: &str = "  note: config is read once per process at start. Anything already \
running — the `darkmux serve` daemon, an in-flight `mission launch` — keeps the old value until it \
restarts.";

fn get_at(path: &Path, key: &str) -> Result<String> {
    if let Some((_, item)) = SECRET_KEYS.iter().find(|(k, _)| *k == key) {
        // Actually look: a hand-added secret survives every `config set` through `extras`. Why: #1845.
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
        return Err(unknown_key(key));
    }
    let root = load_object(path)?;
    Ok(match shown_at(&root, key) {
        Some(v) => format!("{v}"),
        None => format!(
            "(unset — falls through to env/built-in default; `darkmux doctor` shows the resolved value for `{key}`)"
        ),
    })
}

/// Also the radio answering seat's live config grounding. Why: #1698.
pub(crate) fn list_at(path: &Path) -> Result<String> {
    list_for(path, false)
}

/// With `remote`, a value `panel_audience::config_verdict` hides reads "(shown on this machine only)".
fn list_for(path: &Path, remote: bool) -> Result<String> {
    if !path.exists() {
        return Ok(format!(
            "(no config.json at {} — run `darkmux init` to write the full default config)",
            path.display()
        ));
    }
    let mut root = load_object(path)?;
    withhold_credentials(&mut root);
    if remote {
        darkmux_types::panel_audience::shape_config_json(&mut root);
    }
    serde_json::to_string_pretty(&root).context("serializing config.json")
}

/// A malformed file is an error here, unlike the lenient load: `config set` must not clobber what it cannot read.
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

/// Other problems are doctor's and the preflights'.
fn duplicate_lines_at(path: &Path) -> Option<String> {
    use darkmux_types::user_files::{Issue, Problem};
    let refusal = darkmux_types::user_files::config_check_at(path).refusal?;
    let Problem::Keys(keys) = &refusal.problem else { return None };
    let lines: Vec<String> = keys.iter().filter(|k| matches!(k.issue, Issue::Duplicate(_))).map(ToString::to_string).collect();
    (!lines.is_empty()).then(|| lines.join("; "))
}

/// They read a `Value`, which holds only the last copy, while the runtime may be on defaults.
fn duplicate_warning_at(path: &Path) -> Option<String> {
    duplicate_lines_at(path).map(|lines| {
        format!(
            "{}: {lines}\n  `config get` and `config list` show the last copy of each; fix the file by hand (`darkmux doctor` names the fix)",
            path.display()
        )
    })
}

/// A file written by a newer darkmux is refused instead of rewritten by a binary that cannot place its keys.
pub(crate) fn load_object_for_write(path: &Path) -> Result<Value> {
    let root = load_object(path)?;
    let known = darkmux_types::config::CONFIG_SCHEMA_VERSION;
    if let Some(found) = darkmux_types::data_version::newer(&root, known) {
        bail!("{}: {}", path.display(), darkmux_types::data_version::newer_refusal("config", &found, known));
    }
    // A rewrite keeps only the last copy of a repeated key, `_comment` included: the operator chooses. Why: #3642.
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

fn write_failed(path: &Path, e: WriteError) -> anyhow::Error {
    match e {
        WriteError::Changed => anyhow!("{} changed since it was read; nothing was written. Run it again", path.display()),
        WriteError::Failed(why) => anyhow!(why),
    }
}

fn config_text(root: &Value) -> Result<String> {
    Ok(serde_json::to_string_pretty(root).context("serializing config.json")? + "\n")
}

/// One hold of the file's lock from the read to the write; `mutate` returning `None` writes nothing. Why: #3722.
pub(crate) fn update_config<T>(path: &Path, mutate: impl FnOnce(&mut Value) -> Result<Option<T>>) -> Result<Option<T>> {
    create_private_parent(path)?;
    let _held = registry_write::lock(path).map_err(|e| write_failed(path, e))?;
    let before = registry_write::read_now(path).map_err(|e| write_failed(path, e))?;
    let mut root = load_object_for_write(path)?;
    let Some(out) = mutate(&mut root)? else { return Ok(None) };
    registry_write::replace_locked(path, before.as_deref(), &config_text(&root)?).map_err(|e| write_failed(path, e))?;
    Ok(Some(out))
}

/// `false`, and nothing written, when the file no longer holds `expected` (`None`: no file). Why: #3722.
pub(crate) fn replace_config(path: &Path, expected: Option<&str>, value: &Value) -> Result<bool> {
    match registry_write::replace(path, expected, &config_text(value)?) {
        Ok(()) => Ok(true),
        Err(WriteError::Changed) => Ok(false),
        Err(e) => Err(write_failed(path, e)),
    }
}

fn parse_value(ty: Ty, raw: &str) -> Result<Value> {
    Ok(match ty {
        Ty::Str => Value::String(raw.to_string()),
        // The env tier's vocabulary, but strict: a typo is refused by name. Why: #2774.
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
        Ty::Enum(setting) => match setting.canonical(raw) {
            Some(token) => Value::String(token.to_string()),
            None => {
                let list = setting
                    .values
                    .iter()
                    .map(|(t, m)| format!("  {t}  {m}"))
                    .collect::<Vec<_>>()
                    .join("\n");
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

/// Replaces a non-object intermediate (a stray scalar where a block belongs).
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

fn get_path<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    let mut cur = root;
    for seg in key.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// A retired key names what replaced it, never a near miss. Why: #3724.
fn unknown_key(key: &str) -> anyhow::Error {
    match darkmux_types::user_files::config_retired(key) {
        Some(line) => anyhow!("`{key}`: {line}"),
        None => anyhow!("unknown config key `{key}`{}", suggestion(key)),
    }
}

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
    use darkmux_types::url_authority::REDACTED;
    use tempfile::NamedTempFile;

    fn tmp() -> NamedTempFile {
        NamedTempFile::new().unwrap()
    }

    #[test]
    fn config_set_refuses_a_config_written_by_a_newer_darkmux() {
        let f = tmp();
        let original = "{\"schema_version\": \"99.0\", \"from_the_future\": true}\n";
        std::fs::write(f.path(), original).unwrap();
        let err = set_at(f.path(), "serve.port", "8799").unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux") && err.contains("Upgrade darkmux"), "{err}");
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), original);
    }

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

    #[test]
    fn config_set_refuses_a_config_with_a_repeated_comment_note() {
        let f = tmp();
        let original = r#"{"runtime": {"_comment": "note one", "max_turns": 5, "_comment": "note two"}}"#;
        std::fs::write(f.path(), original).unwrap();
        let err = set_at(f.path(), "serve.port", "8799").unwrap_err().to_string();
        assert!(err.contains("`runtime._comment`") && err.contains("by hand"), "{err}");
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), original);
    }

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

    /// Why: #2765.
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

    #[test]
    fn a_serve_port_outside_the_u16_range_is_refused() {
        let f = tmp();
        assert!(set_at(f.path(), "serve.port", "70000").is_err());
        assert!(set_at(f.path(), "serve.port", "not-a-port").is_err());
    }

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

    /// Pinned as general: keys from unrelated families. Why: #2782.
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
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.redis.unwrap().port, Some(6380));
        assert_eq!(cfg.runtime.unwrap().turn_delay_ms, Some(3000));
    }

    /// Why: #3276.
    #[test]
    fn container_user_refuses_a_value_that_does_not_parse() {
        let f = tmp();
        let err = set_at(f.path(), "runtime.container_user", "garbage").unwrap_err().to_string();
        assert!(err.contains("runtime.container_user") && err.contains("`garbage`"), "{err}");
        assert!(!std::fs::read_to_string(f.path()).unwrap_or_default().contains("garbage"), "nothing written");
    }

    /// Why: #3112.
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

    /// Why: #3827.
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

    /// Why: #3276.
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

    /// Why: #2094.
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

    /// Why: #2190.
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

    /// Why: #2653.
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

    /// Why: #2914.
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
        set_at(p, "role_profiles.radio-host", "deep").unwrap();
        set_at(p, "radio.answerer_profile", "deep").unwrap();
    }

    /// Why: #3022.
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

    /// The registry is pinned through `DARKMUX_PROFILES`, never the machine's own. Why: #316.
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

    /// An isolated home whose registry defines `deep`, `qwen35b` and `qwen27b`, never the machine's own.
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

        assert!(get_at(p, "role_profiles.code-reviewer").unwrap().contains("qwen35b"));
        assert!(get_at(p, "role_profiles.reviewer").unwrap().contains("qwen27b"));
        assert!(get_at(p, "role_profiles.analyst").unwrap().contains("unset"));

        let listed = list_at(p).unwrap();
        assert!(listed.contains("role_profiles"));

        let cfg: DarkmuxConfig =
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        let map = cfg.role_profiles.unwrap();
        assert_eq!(map.get("code-reviewer").map(String::as_str), Some("qwen35b"));
        assert_eq!(map.get("test-designer").map(String::as_str), Some("qwen35b"), "many roles -> one profile");
    }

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
        set_at(p, "role_profiles.radio-host", "elsewhere@studio").unwrap();
        let err = set_at(p, "role_profiles.radio-host", "elsewhere").unwrap_err().to_string();
        assert!(err.contains("names no profile"), "a bare name is this machine's: {err}");
        set_at(p, "role_profiles.code-reviewer", "").expect("a blank value binds nothing, so there is no profile to check");
    }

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

    #[test]
    fn role_profiles_rejects_malformed_keys() {
        let f = tmp();
        assert!(set_at(f.path(), "role_profiles", "x").is_err(), "bare map key not settable");
        assert!(set_at(f.path(), "role_profiles.", "x").is_err(), "blank role rejected");
        assert!(set_at(f.path(), "role_profiles.a.b", "x").is_err(), "deeper path rejected");
    }

    /// Why: #1685.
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
        set_at(p, "cmd.allowed", "pr-approve").unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.cmd.unwrap().allowed, Some(vec!["pr-approve".to_string()]));
        set_at(p, "cmd.allowed", "").unwrap();
        let cfg: DarkmuxConfig = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(cfg.cmd.unwrap().allowed, Some(Vec::<String>::new()));
    }

    /// Why: #2093.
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

    /// Shape-mismatched JSON is accepted at this layer; semantic checks are doctor's. Why: #2093.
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
        assert!(err.contains("-s darkmux-redis -w\n") && err.contains("128 characters"), "`security` asks for the value, never on the command line: {err}");
        // And nothing was written.
        assert!(std::fs::read_to_string(f.path()).unwrap_or_default().trim().is_empty());
    }

    #[test]
    fn bad_value_type_is_rejected() {
        let f = tmp();
        assert!(set_at(f.path(), "redis.port", "not-a-number").is_err());
        // `yes` is accepted: the env tier always took it. Why: #2774.
        assert!(set_at(f.path(), "redis.enabled", "yes").is_ok());
        assert!(set_at(f.path(), "redis.enabled", "maybe").is_err(), "an unrecognized token is refused");
        let err = set_at(f.path(), "fleet.mode", "hubb").unwrap_err().to_string();
        assert!(err.contains("fleet.mode") && err.contains("`hubb`") && err.contains("standalone"), "{err}");
    }

    #[test]
    fn thermal_state_typo_is_rejected_not_silently_stored() {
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

    /// Iterates the registry, so a new setting is covered by registering it. Why: #2947.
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

    /// Iterates `ENUM_SETTINGS`; that the entry points call `preflight` is proven by spawning them in `tests/cli.rs`.
    /// A listed scope refuses even when a run through it never reads the setting. Why: #2947.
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
            for (t, m) in s.values {
                assert!(help.contains(t) && help.contains(m), "{}: help lacks `{t}`", s.key);
            }
            for scope in Scope::ALL {
                assert!(preflight(scope).is_ok(), "{}: {scope:?} still refusing after cleanup", s.key);
            }
        }
    }

    /// Why: #2988.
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

    /// Why: #3036.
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

    /// Why: #3795.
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

    #[test]
    fn config_set_refuses_a_retired_key_naming_the_replacement() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let err = set_at(&path, "dirs.crew", "/x").unwrap_err().to_string();
        assert!(err.contains("`dirs.crew`") && err.contains("DARKMUX_HOME"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}", "nothing was written");
    }

    /// Why: #3035.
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

    /// Why: #2947.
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

    /// Why: #2947.
    #[test]
    fn describe_names_a_stored_invalid_value_as_invalid() {
        let f = tmp();
        std::fs::write(f.path(), r#"{"fleet":{"mode":"hubb"}}"#).unwrap();
        let out = describe_key_at(f.path(), "fleet.mode").unwrap();
        assert!(out.contains("\"hubb\" - not a valid value"), "{out}");
        std::fs::write(f.path(), r#"{"fleet":{"mode":"hub"}}"#).unwrap();
        let out = describe_key_at(f.path(), "fleet.mode").unwrap();
        assert!(!out.contains("not a valid value"), "{out}");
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

    /// Why: #2947.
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

    /// A `Ty::Str` key whose values are an enum in meaning is caught only if it has a Rust enum. Why: #2947.
    #[test]
    fn no_static_key_shadows_an_enum_setting() {
        for (k, _) in KEYS {
            assert!(config_enum::setting(k).is_none(), "`{k}` is in KEYS AND the enum registry");
        }
    }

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

    /// A registry typo would land in `extras` and pass the lenient re-parse silently.
    #[test]
    fn every_keys_entry_resolves_to_a_typed_field() {
        for (key, ty) in all_keys() {
            let sentinel = match ty {
                Ty::Bool => Value::Bool(true),
                Ty::Uint => serde_json::json!(1),
                Ty::Float => serde_json::json!(0.5),
                Ty::Str => Value::String("standalone".into()),
                Ty::Enum(s) => Value::String(s.shipped().expect("a scalar enum setting has a shipped value").into()),
                Ty::StrList => serde_json::json!(["sentinel"]),
                // An empty array parses to an empty `Vec<HookRule>`, enough to prove the key is typed.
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

    /// Why: #3722.
    #[test]
    fn concurrent_config_set_preserves_both_keys() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..15 {
            let path = dir.path().join(format!("config-{round}.json"));
            std::fs::write(&path, "{}\n").unwrap();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let (p1, b1) = (path.clone(), barrier.clone());
            let (p2, b2) = (path.clone(), barrier.clone());
            let t1 = std::thread::spawn(move || {
                b1.wait();
                set_at(&p1, "machine_id", "box-a").unwrap();
            });
            let t2 = std::thread::spawn(move || {
                b2.wait();
                set_at(&p2, "lmstudio_url", "http://127.0.0.1:1234").unwrap();
            });
            t1.join().unwrap();
            t2.join().unwrap();
            let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(parsed["machine_id"], "box-a", "round {round} lost machine_id: {parsed}");
            assert_eq!(parsed["lmstudio_url"], "http://127.0.0.1:1234", "round {round} lost lmstudio_url: {parsed}");
        }
    }

    /// The write goes through the link, and the file keeps its mode. Why: #3722.
    #[test]
    fn config_set_writes_the_file_a_link_points_at_and_refuses_one_that_points_nowhere() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("dotfiles.json"), dir.path().join("config.json"));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let refused = set_at(&link, "machine_id", "box").unwrap_err().to_string();
        assert!(refused.contains("is a symlink to") && refused.contains("dotfiles.json"), "{refused}");
        assert!(!real.exists(), "nothing is made at the far end");

        std::fs::write(&real, "{}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        set_at(&link, "machine_id", "box").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "still a link");
        assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(&real).unwrap()).unwrap()["machine_id"], "box");
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// An editor takes no lock, so the write also compares with what it read. Why: #3722.
    #[test]
    fn an_edit_made_during_an_update_is_kept_and_the_update_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let by_hand = r#"{"machine_id":"by-hand"}"#;
        let refused = update_config(&path, |root| {
            std::fs::write(&path, by_hand)?;
            set_path(root, "machine_id", Value::from("ours"));
            Ok(Some(()))
        });
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("config.json changed since it was read; nothing was written"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), by_hand);
    }

    /// Why: #3723.
    #[test]
    fn config_set_refuses_a_bad_key_inside_a_json_value_and_writes_nothing() {
        let f = tmp();
        std::fs::write(f.path(), "{}").unwrap();
        for (rules, says) in [
            (r#"[{"htpp":"http://127.0.0.1:9/h","match":{"action":"dispatch.complete"}}]"#, "unknown key `hooks.rules[0].htpp`: did you mean `hooks.rules[0].http`"),
            (r#"[{"http":"http://127.0.0.1:9/h","match":{"acton":"dispatch.complete"}}]"#, "`hooks.rules[0].match.acton`"),
            (r#"[{"http":"http://127.0.0.1:9/a","http":"http://127.0.0.1:9/b","match":{"action":"x"}}]"#, "duplicate key `hooks.rules[0].http`"),
        ] {
            let err = set_at(f.path(), "hooks.rules", rules).expect_err(rules).to_string();
            assert!(err.contains(says), "{err}");
            assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "{}", "nothing was written");
        }
    }

    /// A key already wrong in the file is doctor's, not this write's. Why: #3723.
    #[test]
    fn config_set_still_writes_beside_a_key_the_file_already_had_wrong() {
        let f = tmp();
        std::fs::write(f.path(), r#"{"redis": {"hots": "h"}}"#).unwrap();
        set_at(f.path(), "hooks.rules", r#"[{"http":"http://127.0.0.1:9/h","match":{"action":"dispatch.complete"}}]"#).unwrap();
        set_at(f.path(), "runtime.verbose", "true").unwrap();
    }

    /// Why: #3724.
    #[test]
    fn asking_about_a_retired_key_names_what_replaced_it() {
        let f = tmp();
        std::fs::write(f.path(), r#"{"dirs":{"audit":"/vol/audit"}}"#).unwrap();
        for err in [get_at(f.path(), "dirs.audit").unwrap_err(), describe_key_at(f.path(), "dirs.audit").unwrap_err()] {
            let err = err.to_string();
            assert!(err.contains("`dirs.audit`") && err.contains("darkmux config set audit.dir"), "{err}");
            assert!(!err.contains("did you mean") && !err.contains("unknown config key"), "{err}");
        }
        let err = get_at(f.path(), "dirs.mosd").unwrap_err().to_string();
        assert!(err.contains("unknown config key") && err.contains("did you mean `dirs.mods`"), "{err}");
    }

    #[test]
    fn config_set_refuses_dirs_audit_with_the_command_that_works() {
        let from_init = serde_json::to_string(&DarkmuxConfig::with_defaults()).unwrap();
        for before in [from_init.as_str(), "{}"] {
            let f = tmp();
            std::fs::write(f.path(), before).unwrap();
            let err = set_at(f.path(), "dirs.audit", "/vol/audit").unwrap_err().to_string();
            assert!(err.contains("`darkmux config set audit.dir '/vol/audit'`"), "{err}");
            assert_eq!(std::fs::read_to_string(f.path()).unwrap(), before, "nothing was written");
            set_at(f.path(), "audit.dir", "/vol/audit").unwrap();
        }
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

    /// Why: #1845.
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

    #[test]
    fn get_on_a_secret_key_absent_from_the_file_says_so_without_overclaiming() {
        let f = tmp();
        std::fs::write(f.path(), r#"{"schema_version":"1.2"}"#).unwrap();
        let out = get_at(f.path(), "redis.password").unwrap();
        assert!(out.contains("darkmux-redis"), "still names the Keychain item: {out}");
        assert!(!out.contains("never stores"), "no universal claim: {out}");
    }

    /// Why: #1845.
    #[test]
    fn list_redacts_a_secret_that_was_hand_added_to_the_file() {
        let f = tmp();
        write_cfg_with_secret(f.path());
        let out = list_at(f.path()).unwrap();
        assert!(!out.contains(CANARY), "the value must never reach stdout: {out}");
        assert!(out.contains("redacted"), "the key is still shown, marked: {out}");
        assert!(out.contains("machine_id"), "the rest of the config still renders: {out}");
    }

    /// A header typed as text, one from the Keychain, and an endpoint and a receiver whose URLs carry a credential.
    fn write_cfg_with_credentials(p: &Path) -> String {
        let rules = format!(
            r#"[{{"match":{{"action":"run.*"}},"http":"http://127.0.0.1:8790/e?room=5&token={CANARY}","headers":{{"Authorization":"Bearer {CANARY}","X-Jira":{{"keychain_item":"darkmux-hook-jira"}}}},"signing_secret_keychain_item":"darkmux-hook-sign"}}]"#
        );
        std::fs::write(
            p,
            format!(r#"{{"machine_id":"testbox","lmstudio_url":"http://kain:{CANARY}@10.0.0.2:1234","hooks":{{"enabled":true,"rules":{rules}}}}}"#),
        )
        .unwrap();
        rules
    }

    fn names_the_credentials_and_prints_none(view: &str, out: &str) {
        assert!(!out.contains(CANARY), "{view} printed it: {out}");
        for kept in ["Authorization", REDACTED, "X-Jira", "darkmux-hook-jira", "darkmux-hook-sign", "http://127.0.0.1:8790/e?room=5&token=redacted-by-darkmux"] {
            assert!(out.contains(kept), "{view} still says {kept}: {out}");
        }
    }

    /// Why: #3726.
    #[test]
    fn a_credential_in_a_hook_rule_or_a_url_is_printed_by_no_config_command() {
        let f = tmp();
        let rules = write_cfg_with_credentials(f.path());
        names_the_credentials_and_prints_none("list", &list_at(f.path()).unwrap());
        names_the_credentials_and_prints_none("get", &get_at(f.path(), "hooks.rules").unwrap());
        names_the_credentials_and_prints_none("set with no value", &describe_key_at(f.path(), "hooks.rules").unwrap());
        names_the_credentials_and_prints_none("set", &set_at(f.path(), "hooks.rules", &rules).unwrap());
        assert!(std::fs::read_to_string(f.path()).unwrap().contains(&format!("Bearer {CANARY}")), "the file holds the value as given");
        assert!(!list_for(f.path(), true).unwrap().contains(CANARY));

        let url = format!("http://kain:{CANARY}@10.0.0.2:1234");
        for out in [
            list_at(f.path()).unwrap(),
            get_at(f.path(), "lmstudio_url").unwrap(),
            describe_key_at(f.path(), "lmstudio_url").unwrap(),
            set_at(f.path(), "lmstudio_url", &url).unwrap(),
        ] {
            assert!(!out.contains(CANARY) && out.contains("http://redacted-by-darkmux@10.0.0.2:1234"), "{out}");
        }
    }

    /// A shape the schema refuses is still printed by `list`, so anything but a Keychain reference is withheld.
    #[test]
    fn a_malformed_headers_block_is_redacted_whole() {
        let f = tmp();
        for headers in [
            format!(r#""Bearer {CANARY}""#),
            format!(r#"["Authorization: {CANARY}"]"#),
            format!(r#"{{"Authorization":{{"keychain_itm":"{CANARY}"}}}}"#),
            format!(r#"{{"Authorization":{{"keychain_item":"x","value":"{CANARY}"}}}}"#),
            format!(r#"{{"Authorization":["{CANARY}"]}}"#),
        ] {
            for rules in [format!(r#"[{{"headers":{headers}}}]"#), format!(r#"{{"headers":{headers}}}"#)] {
                std::fs::write(f.path(), format!(r#"{{"hooks":{{"rules":{rules}}}}}"#)).unwrap();
                let out = list_at(f.path()).unwrap();
                assert!(!out.contains(CANARY) && out.contains(REDACTED), "{out}");
            }
        }
    }

    /// `config get hooks.rules`, an edit, `config set`: the placeholder would replace the real value. Copied
    /// back unedited, it says to change nothing.
    #[test]
    fn config_set_refuses_an_edited_value_it_printed_and_leaves_an_unedited_one_alone() {
        let f = tmp();
        write_cfg_with_credentials(f.path());
        let before = std::fs::read_to_string(f.path()).unwrap();
        for (key, from, to) in [("hooks.rules", "8790", "8791"), ("lmstudio_url", ":1234", ":1235")] {
            let printed = get_at(f.path(), key).unwrap();
            let printed = printed.trim_matches('"');
            let said = set_at(f.path(), key, printed).unwrap();
            assert!(said.contains("left as it is") && said.contains(key) && !said.contains(CANARY), "{said}");
            assert_eq!(std::fs::read_to_string(f.path()).unwrap(), before);
            let edited = printed.replace(from, to);
            assert_ne!(edited, printed);
            let err = set_at(f.path(), key, &edited).unwrap_err().to_string();
            assert!(err.contains("redacted") && err.contains(key), "{err}");
        }
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), before);
    }

    /// A `/` before an `@` can be part of a password, so the address is hidden, but the rule can be set again.
    #[test]
    fn an_address_hidden_for_an_at_in_its_path_can_be_copied_back() {
        let f = tmp();
        let rules = r#"[{"match":{"action":"run.*"},"http":"http://127.0.0.1:1/models@q4"}]"#;
        set_at(f.path(), "hooks.rules", rules).unwrap();
        let before = std::fs::read_to_string(f.path()).unwrap();
        let printed = get_at(f.path(), "hooks.rules").unwrap();
        assert!(printed.contains(REDACTED), "{printed}");
        set_at(f.path(), "hooks.rules", &printed).unwrap();
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), before);
    }

    /// A tool between `get` and `set` may escape or percent-encode what it was given.
    #[test]
    fn a_redacted_value_is_known_again_after_another_encoder() {
        let f = tmp();
        write_cfg_with_credentials(f.path());
        let before = std::fs::read_to_string(f.path()).unwrap();
        let ascii = |s: &str| s.bytes().map(|b| format!("\\u{b:04x}")).collect::<String>();
        let percent = |s: &str| s.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
        let rule = |http: &str, name: &str, value: &str| format!(r#"[{{"match":{{"action":"run.*"}},"http":"{http}","headers":{{"{name}":"{value}"}}}}]"#);
        for rules in [
            rule("http://h/e", "Authorization", &ascii(REDACTED)),
            rule("http://h/e", &ascii(REDACTED), "x"),
            rule(&format!("http://h/e?token={}", percent(REDACTED)), "X-A", "x"),
            rule(&format!("http://{}@h/e", percent(&percent(REDACTED))), "X-A", "x"),
        ] {
            let err = set_at(f.path(), "hooks.rules", &rules).unwrap_err().to_string();
            assert!(err.contains("printed as redacted"), "{rules}: {err}");
        }
        assert!(set_at(f.path(), "lmstudio_url", &format!("http://{}@h:1", percent(REDACTED))).is_err());
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), before);
        set_at(f.path(), "hooks.rules", &rule("http://h/e?token=real", "Authorization", "Bearer real")).unwrap();
    }

    /// When darkmux cannot tell what a value is, it hides it. Why: #3726.
    #[test]
    fn a_value_under_a_key_darkmux_does_not_know_is_hidden() {
        let f = tmp();
        for (doc, kept) in [
            (format!(r#"{{"hooks":{{"rules":[{{"Headers":{{"Authorization":"{CANARY}"}}}}]}}}}"#), "Headers"),
            (format!(r#"{{"hooks":{{"rules":[{{"header":"{CANARY}"}}]}}}}"#), "header"),
            (format!(r#"{{"redis":{{"Password":"{CANARY}"}}}}"#), "Password"),
            (format!(r#"{{"redis":{{"port":"{CANARY}"}}}}"#), "port"),
            (format!(r#"{{"redis":"{CANARY}"}}"#), "redis"),
            (format!(r#"{{"my_token":["{CANARY}"]}}"#), "my_token"),
            (format!(r#"{{"fleet":{{"accept_work":{{"studio":{{"token":"{CANARY}"}}}}}}}}"#), "studio"),
            (format!(r#"{{"lmstudio_url":"kain:{CANARY}@10.0.0.2:1234"}}"#), "@10.0.0.2:1234"),
            (format!(r#"{{"redis":{{"host":"{CANARY}@10.0.0.2"}}}}"#), "@10.0.0.2"),
            (format!(r#"{{"_comment":"see https://h/x?private_token={CANARY}"}}"#), "see https://h/x?private_token="),
        ] {
            std::fs::write(f.path(), &doc).unwrap();
            let out = list_at(f.path()).unwrap();
            assert!(!out.contains(CANARY) && out.contains(REDACTED) && out.contains(kept), "{doc}: {out}");
        }
        for loose in ["5", "true"] {
            std::fs::write(f.path(), format!(r#"{{"redis":{{"port":{loose},"db":{loose},"pin":{loose}}}}}"#)).unwrap();
            let out = list_at(f.path()).unwrap();
            assert_eq!((out.matches(loose).count(), out.matches(REDACTED).count()), (2, 1), "{out}");
        }
    }

    #[test]
    fn a_config_with_no_credential_is_printed_as_it_is() {
        let f = tmp();
        let doc = r#"{"_comment":"mine, me@example.com","machine_id":"laptop","lmstudio_url":"http://127.0.0.1:1234",
            "role_profiles":{"coder":"flint@studio"},"redis":{"enabled":true,"host":"127.0.0.1","port":6379},
            "fleet":{"accept_work":{"studio":{"node_id":"n1","repos":["git@github.com:o/r.git","https://github.com/o/r"]}}},
            "hooks":{"rules":[{"match":{"action":"run.*","payload.count":2},"http":"http://h/e?room=5","headers":{"X-A":{"keychain_item":"i"}}}]}}"#;
        std::fs::write(f.path(), doc).unwrap();
        let shown: Value = serde_json::from_str(&list_at(f.path()).unwrap()).unwrap();
        assert_eq!(shown, serde_json::from_str::<Value>(doc).unwrap());
    }

    /// Why: #2774.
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
        assert_eq!(parse_bool_token("maybe"), None);
        let err = parse_value(Ty::Bool, "maybe").unwrap_err();
        assert!(format!("{err:#}").contains("maybe"), "got: {err:#}");
    }

    /// Why: #3837.
    #[test]
    fn set_at_creates_missing_parent_directory_private_to_the_user() {
        let root = tempfile::TempDir::new().unwrap();
        let outer = root.path().join("fresh");
        let dir = outer.join(".darkmux");
        let cfg = dir.join("config.json");
        assert!(!outer.exists());
        let out = set_at(&cfg, "runtime.turn_delay_ms", "250").unwrap();
        assert!(out.contains("runtime.turn_delay_ms"), "{out}");
        assert!(cfg.is_file());
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed["runtime"]["turn_delay_ms"], serde_json::json!(250));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for created in [&outer, &dir] {
                let mode = std::fs::metadata(created).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "expected 0700 on {}, got {:o}", created.display(), mode);
            }
        }
    }
}
