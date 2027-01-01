//! Config accessors: the one place `env(DARKMUX_*) > config.json > built-in default` lives. The file loads once;
//! the env tier is read live per access, so a later `set_var` or export still wins. Why: #661.

use crate::config::DarkmuxConfig;
use std::str::FromStr;
use std::sync::OnceLock;

// The loaded `config.json`, production only: a test build's `config()` is empty (#811).
#[cfg(not(any(test, feature = "test-support")))]
static CONFIG: OnceLock<(DarkmuxConfig, Option<String>)> = OnceLock::new();

// (#811) The empty config a test or test-support build returns.
#[cfg(any(test, feature = "test-support"))]
static EMPTY_CONFIG: OnceLock<DarkmuxConfig> = OnceLock::new();

// (#2498) The test seam `set_config_for_test` installs; an `AtomicPtr` because `config()` returns `&'static` and a test
// must be able to reset it. Each install leaks one config, test-only. Null falls through to `EMPTY_CONFIG`.
#[cfg(any(test, feature = "test-support"))]
static CONFIG_OVERRIDE: std::sync::atomic::AtomicPtr<DarkmuxConfig> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

// (#2498) Per-thread install depth: above zero, a nested install on this thread (legal); zero with an override live,
// another test thread's (the setter panics).
#[cfg(feature = "test-support")]
thread_local! {
    static OVERRIDE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The config tier: the real `~/.darkmux/config.json` in production, empty in a test build (#811), or the
/// [`set_config_for_test`] override while its guard lives (#2498).
pub(crate) fn config() -> &'static DarkmuxConfig {
    #[cfg(any(test, feature = "test-support"))]
    {
        let ptr = CONFIG_OVERRIDE.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(cfg) = unsafe { ptr.as_ref() } {
            return cfg;
        }
        EMPTY_CONFIG.get_or_init(DarkmuxConfig::default)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    &loaded_config_json().0
}

#[cfg(not(any(test, feature = "test-support")))]
fn loaded_config_json() -> &'static (DarkmuxConfig, Option<String>) {
    CONFIG.get_or_init(read_config_json)
}

#[cfg(not(any(test, feature = "test-support")))]
fn read_config_json() -> (DarkmuxConfig, Option<String>) {
    DarkmuxConfig::load_with_text(&crate::paths::resolve(crate::paths::ResolveScope::ForceUser).config)
}

/// [`config`], and whether its file was usable when this process read it. Why: #3770.
pub(crate) fn config_json_at_load() -> (&'static DarkmuxConfig, bool) {
    #[cfg(any(test, feature = "test-support"))]
    return (config(), true);
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let (cfg, text) = loaded_config_json();
        (cfg, DarkmuxConfig::text_is_usable(text.as_deref()))
    }
}

/// The resolved `config.json` as it is on disk now; this process keeps running on [`config`].
pub(crate) fn config_json_now() -> (DarkmuxConfig, bool) {
    #[cfg(any(test, feature = "test-support"))]
    return (config().clone(), true);
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let (cfg, text) = read_config_json();
        (cfg, DarkmuxConfig::text_is_usable(text.as_deref()))
    }
}

/// (#2498) Restores the config tier this guard displaced, on unwind too. Bind it to a named variable; the test and every
/// test reading what it sets need `#[serial_test::serial]`.
#[cfg(feature = "test-support")]
pub struct ConfigOverrideGuard {
    /// The pointer this guard displaced; restored on drop so an inner guard cannot clobber an outer override.
    prev: *mut DarkmuxConfig,
}

#[cfg(feature = "test-support")]
impl Drop for ConfigOverrideGuard {
    fn drop(&mut self) {
        CONFIG_OVERRIDE.store(self.prev, std::sync::atomic::Ordering::SeqCst);
        // `try_with`: a guard dropped during thread teardown must not panic on a destroyed TLS slot.
        let _ = OVERRIDE_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// (#2498) Test seam: redirect the config tier to `cfg` while the guard lives (test-support only, so dependents can use
/// it). Panics if another thread's override is installed; nested installs on one thread are legal.
#[cfg(feature = "test-support")]
#[must_use = "the returned guard IS the override: dropping it immediately — a \
              bare `set_config_for_test(cfg);` statement, or binding to `_` — \
              restores the previous config before any assertion runs, so the \
              test proves nothing (a NEGATIVE assertion in particular then \
              passes vacuously). Bind it: `let _guard = set_config_for_test(cfg);`"]
pub fn set_config_for_test(cfg: DarkmuxConfig) -> ConfigOverrideGuard {
    let depth = OVERRIDE_DEPTH.with(|d| d.get());
    assert!(
        depth > 0 || CONFIG_OVERRIDE.load(std::sync::atomic::Ordering::SeqCst).is_null(),
        "set_config_for_test: another test thread's config override is already \
         installed. This seam is PROCESS-GLOBAL, and `#[serial_test::serial]` \
         only serializes tests that carry it — so every test that installs an \
         override, and every test that reads a field one of them sets, must be \
         serial. (Nested guards on a single thread are fine and never reach \
         this check.)"
    );
    // The deliberate, test-only leak: `config()` hands out `&'static`.
    let leaked: *mut DarkmuxConfig = Box::into_raw(Box::new(cfg));
    let prev = CONFIG_OVERRIDE.swap(leaked, std::sync::atomic::Ordering::SeqCst);
    OVERRIDE_DEPTH.with(|d| d.set(depth + 1));
    ConfigOverrideGuard { prev }
}

/// A bad value set for one registered setting, in its env var, or in config.json when it has none, until dropped.
#[cfg(feature = "test-support")]
pub struct EnumSetForTest {
    /// How a refusal names where the value was set.
    pub named: &'static str,
    env: Option<(&'static str, Option<String>)>,
    _config: Option<ConfigOverrideGuard>,
}

#[cfg(feature = "test-support")]
pub fn set_enum_for_test(setting: &crate::config_enum::EnumSetting, raw: &str) -> EnumSetForTest {
    let env = setting.env.map(|var| (var, std::env::var(var).ok()));
    if let Some((var, _)) = &env {
        unsafe { std::env::set_var(var, raw) };
    }
    let config = setting.env.is_none().then(|| set_config_for_test(crate::config_enum::config_with_value(setting, raw)));
    EnumSetForTest { named: setting.env.unwrap_or(setting.key), env, _config: config }
}

#[cfg(feature = "test-support")]
impl Drop for EnumSetForTest {
    fn drop(&mut self) {
        match &self.env {
            Some((var, Some(prev))) => unsafe { std::env::set_var(var, prev) },
            Some((var, None)) => unsafe { std::env::remove_var(var) },
            None => {}
        }
    }
}

/// Read an env var, trimmed; `None` when unset or blank. The single env-read idiom.
pub(crate) fn env_str(key: &str) -> Option<String> {
    #[cfg(any(test, feature = "test-support"))]
    crate::env_audit::audit_env_read(key);
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `env > config.json field > built-in default` for a string; a blank config string is unset.
fn pick_string(env_key: &str, cfg: Option<&str>, default: Option<&str>) -> Option<String> {
    env_str(env_key)
        .or_else(|| cfg.filter(|s| !s.trim().is_empty()).map(str::to_string))
        .or_else(|| default.map(str::to_string))
}

/// `env > config > default` for a number; a set but unparseable env var falls through here and is refused
/// by every preflight (`crate::numeric_env`).
fn pick_parsed<T: FromStr + Copy>(env_key: &str, cfg: Option<T>, default: Option<T>) -> Option<T> {
    env_str(env_key)
        .and_then(|s| s.parse::<T>().ok())
        .or(cfg)
        .or(default)
}

/// (#2165) Which tier a resolved setting came from; every accessor has a `<accessor>_with_source()` sibling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    Config,
    Env,
}

impl Source {
    /// The wire string: `"built-in"`, `"config"` or `"env"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::BuiltIn => "built-in",
            Source::Config => "config",
            Source::Env => "env",
        }
    }
}

fn pick_string_with_source(
    env_key: &str,
    cfg: Option<&str>,
    default: Option<&str>,
) -> (Option<String>, Source) {
    if let Some(v) = env_str(env_key) {
        return (Some(v), Source::Env);
    }
    if let Some(v) = cfg.filter(|s| !s.trim().is_empty()) {
        return (Some(v.to_string()), Source::Config);
    }
    (default.map(str::to_string), Source::BuiltIn)
}

fn pick_parsed_with_source<T: FromStr + Copy>(
    env_key: &str,
    cfg: Option<T>,
    default: Option<T>,
) -> (Option<T>, Source) {
    if let Some(v) = env_str(env_key).and_then(|s| s.parse::<T>().ok()) {
        return (Some(v), Source::Env);
    }
    if let Some(v) = cfg {
        return (Some(v), Source::Config);
    }
    (default, Source::BuiltIn)
}

/// The override tier for a directory: `env` (raw) over the config value (tilde-expanded, blank is unset), or `None`.
fn pick_dir_override(env: Option<String>, cfg: Option<&str>) -> Option<std::path::PathBuf> {
    if let Some(s) = env {
        return Some(std::path::PathBuf::from(s));
    }
    cfg.filter(|s| !s.trim().is_empty())
        .map(crate::paths::expand_tilde)
}

/// `env > config (tilde-expanded) > built-in default` for a directory; the default is lazy.
fn pick_dir(
    env: Option<String>,
    cfg: Option<&str>,
    default: impl FnOnce() -> std::path::PathBuf,
) -> std::path::PathBuf {
    pick_dir_override(env, cfg).unwrap_or_else(default)
}

/// `DARKMUX_MACHINE_ID > config.machine_id`; the hostname fallback is `resolve_machine_id`'s.
pub fn machine_id() -> Option<String> {
    machine_id_with_source().0
}

/// (#2924) `Source::BuiltIn` with `None` means neither tier is set and the caller's hostname fallback applies.
pub fn machine_id_with_source() -> (Option<String>, Source) {
    pick_string_with_source("DARKMUX_MACHINE_ID", config().machine_id.as_deref(), None)
}

/// Resolve a registered enum setting through `env > config.json > shipped`; an unregistered value is a
/// [`BadEnumValue`](crate::config_enum::BadEnumValue), never a fallback. Why: #2947.
pub fn resolve_enum_token(
    setting: &crate::config_enum::EnumSetting,
) -> Result<(&'static str, Source), crate::config_enum::BadEnumValue> {
    crate::config_enum::resolve_in(setting, config(), env_str)
}

/// Every bad value of one registered setting (scalar or per-item) through
/// the live tiers. What preflight and doctor use.
pub fn enum_bad_values(setting: &crate::config_enum::EnumSetting) -> Vec<crate::config_enum::BadEnumValue> {
    crate::config_enum::bad_in(setting, config(), env_str)
}

/// [`resolve_enum_token`], typed: `T` must be the enum the entry was registered with.
pub fn resolve_enum<T: crate::config_enum::ConfigEnum>(
    key: &str,
) -> Result<(T, Source), crate::config_enum::BadEnumValue> {
    let setting = crate::config_enum::setting(key)
        .unwrap_or_else(|| panic!("`{key}` is not in config_enum::ENUM_SETTINGS (#2947)"));
    assert_eq!(setting.rust_name, T::RUST_NAME, "`{key}` is registered as {}, not {}", setting.rust_name, T::RUST_NAME);
    let (token, source) = resolve_enum_token(setting)?;
    let value = T::from_token(token).expect("a resolved token is a token of the registered enum");
    Ok((value, source))
}

/// `env(DARKMUX_FLEET_MODE) > config.fleet.mode > standalone`; an unrecognized token is an error (#2947).
pub fn fleet_mode() -> Result<crate::config::FleetMode, crate::config_enum::BadEnumValue> {
    fleet_mode_with_source().map(|(v, _)| v)
}

pub fn fleet_mode_with_source(
) -> Result<(crate::config::FleetMode, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("fleet.mode")
}

/// The declared fleet position the wire surfaces state: a bad `fleet.mode` is `Unknown`, not an error.
pub fn declared_fleet_mode() -> crate::config::DeclaredFleetMode {
    fleet_mode().map_or(crate::config::DeclaredFleetMode::Unknown, Into::into)
}

/// (#3022) The `<profile>@<machine>` a fleet hub hands out. Config only; read only when this machine declares `hub`.
pub fn fleet_defaults_radio_answerer_profile() -> Option<String> {
    config()
        .fleet
        .as_ref()
        .and_then(|f| f.defaults.as_ref())
        .and_then(|d| d.radio.as_ref())
        .and_then(|r| r.answerer_profile.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The identity provider `init` writes and an absent `fleet.identity.provider`
/// resolves to.
pub const FLEET_IDENTITY_PROVIDER_DEFAULT: &str = "tailscale";
/// (#2916 stage 2) The busy policy `init` writes and an absent
/// `fleet.busy_policy` resolves to.
pub const FLEET_BUSY_POLICY_DEFAULT: &str = "refuse";

/// (#2916) `env(DARKMUX_FLEET_BUSY_POLICY) > config.fleet.busy_policy > "refuse"`; unregistered is an error (#2947).
pub fn fleet_busy_policy() -> Result<crate::config::BusyPolicy, crate::config_enum::BadEnumValue> {
    resolve_enum("fleet.busy_policy").map(|(v, _)| v)
}

/// The work-submission listener's port: one above the viewer's 8765, which `tailscale serve` owns on a hub.
pub const FLEET_LISTENER_PORT_DEFAULT: u16 = 8766;

/// `config.fleet.identity.provider > "tailscale"`. No env tier: which network vouches for a peer is security-bearing.
/// Unrecognized is an error (#2947).
pub fn fleet_identity_provider(
) -> Result<crate::config::IdentityProvider, crate::config_enum::BadEnumValue> {
    resolve_enum("fleet.identity.provider").map(|(v, _)| v)
}

/// The provider's command-line tool, `config.fleet.identity.bin`, when set; a path as in [`lms_bin_with_source`].
pub fn fleet_identity_bin() -> Option<String> {
    config()
        .fleet
        .as_ref()
        .and_then(|f| f.identity.as_ref())
        .and_then(|i| i.bin.clone())
        .filter(|s| !s.trim().is_empty())
        .map(|bin| anchor_program_path(bin, std::env::current_dir().ok().as_deref()))
}

/// Whether `darkmux serve` opens the work-submission listener,
/// `env(DARKMUX_FLEET_LISTENER_ENABLED) > config.fleet.listener.enabled > false`.
pub fn fleet_listener_enabled() -> bool {
    fleet_listener_enabled_with_source().0
}

pub fn fleet_listener_enabled_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_FLEET_LISTENER_ENABLED") {
        return (parse_bool_token(&s).unwrap_or(false), Source::Env);
    }
    match config().fleet.as_ref().and_then(|f| f.listener.as_ref()).and_then(|l| l.enabled) {
        Some(v) => (v, Source::Config),
        None => (false, Source::BuiltIn),
    }
}

/// The port `darkmux client serve` listens on (loopback) and publishes on
/// the overlay network when `--port` names none.
pub const CLIENT_SERVE_PORT: u16 = 8767;

/// `env(DARKMUX_FLEET_LISTENER_PORT) > config.fleet.listener.port > 8766`; a sender dials the target on this same port.
pub fn fleet_listener_port() -> u16 {
    fleet_listener_port_with_source().0
}

pub fn fleet_listener_port_with_source() -> (u16, Source) {
    let cfg = config().fleet.as_ref().and_then(|f| f.listener.as_ref()).and_then(|l| l.port);
    let (v, src) = pick_parsed_with_source("DARKMUX_FLEET_LISTENER_PORT", cfg, Some(FLEET_LISTENER_PORT_DEFAULT));
    (v.unwrap_or(FLEET_LISTENER_PORT_DEFAULT), src)
}

pub fn lms_bin() -> String {
    lms_bin_with_source().0
}
/// (#2149) `lms_bin` and its tier. (#2533) A relative path is anchored to the cwd, since every `lms` spawn pins
/// its cwd to `/`; a bare name stays a `PATH` lookup.
pub fn lms_bin_with_source() -> (String, Source) {
    let (v, s) = pick_string_with_source("DARKMUX_LMS_BIN", config().lms_bin.as_deref(), Some(LMS));
    // (#3266) The bare name is looked up whichever tier set it; a path is used as given.
    let v = v.filter(|v| v != LMS).unwrap_or_else(|| default_lms_bin(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref()));
    let cwd = std::env::current_dir().ok();
    (anchor_program_path(v, cwd.as_deref()), s)
}

const LMS: &str = "lms";

/// (#3448) `env(DARKMUX_TENSORFOLD_BIN) > config.engines.tensorfold.bin > "tensorfold-native"` and its tier, anchored
/// like [`lms_bin_with_source`].
pub fn tensorfold_bin_with_source() -> (String, Source) {
    let cfg = config().engines.as_ref().and_then(|e| e.tensorfold.as_ref()).and_then(|t| t.bin.as_deref());
    let (v, s) = pick_string_with_source("DARKMUX_TENSORFOLD_BIN", cfg, Some(TENSORFOLD_BIN));
    let cwd = std::env::current_dir().ok();
    (anchor_program_path(v.unwrap_or_else(|| TENSORFOLD_BIN.to_string()), cwd.as_deref()), s)
}

pub fn tensorfold_bin() -> String {
    tensorfold_bin_with_source().0
}

const TENSORFOLD_BIN: &str = "tensorfold-native";

/// (#3453) The `rec` command for the Flint engine: `env(DARKMUX_FLINT_BIN) > config.engines.flint.bin > "rec"`,
/// looked up with rec's install as fallback (#3706). Anchored like [`tensorfold_bin_with_source`].
pub fn flint_bin_with_source() -> (String, Source) {
    let cfg = config().engines.as_ref().and_then(|e| e.flint.as_ref()).and_then(|t| t.bin.as_deref());
    let (v, s) = pick_string_with_source("DARKMUX_FLINT_BIN", cfg, Some(FLINT_BIN));
    // Bare name looked up, path used as given (#3266).
    let v = v.filter(|v| v != FLINT_BIN).unwrap_or_else(|| default_flint_bin(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref()));
    let cwd = std::env::current_dir().ok();
    (anchor_program_path(v, cwd.as_deref()), s)
}

pub fn flint_bin() -> String {
    flint_bin_with_source().0
}

const FLINT_BIN: &str = "rec";

/// (#3706) The bare `rec`, with `~/.local/bin/rec` as fallback: a launchd daemon has no `~/.local/bin` on `PATH`.
fn default_flint_bin(path_var: Option<&std::ffi::OsStr>, home: Option<&std::path::Path>) -> String {
    bare_or_installed(FLINT_BIN, ".local/bin/rec", path_var, home)
}

/// A tool's bare name when it is on `path_var`, else `home/<installed>` when
/// that file exists, else the bare name so the failure names the tool.
fn bare_or_installed(name: &str, installed: &str, path_var: Option<&std::ffi::OsStr>, home: Option<&std::path::Path>) -> String {
    let on_path = path_var.is_some_and(|p| std::env::split_paths(p).any(|dir| dir.join(name).is_file()));
    if !on_path {
        if let Some(found) = home.map(|h| h.join(installed)).filter(|p| p.is_file()) {
            return found.to_string_lossy().into_owned();
        }
    }
    name.to_string()
}

/// (#3266) The bare `lms`, with `~/.lmstudio/bin/lms` as fallback: a launchd daemon or login shell never reads the
/// `PATH` line LM Studio adds to `~/.zshrc`.
fn default_lms_bin(path_var: Option<&std::ffi::OsStr>, home: Option<&std::path::Path>) -> String {
    bare_or_installed(LMS, ".lmstudio/bin/lms", path_var, home)
}

/// Expands `~` (#3726) and joins a relative, path-bearing program value onto `cwd`; anything else passes through.
fn anchor_program_path(value: String, cwd: Option<&std::path::Path>) -> String {
    let path = crate::paths::expand_tilde(&value);
    // `Path::join` with an absolute argument returns it.
    let path = match cwd {
        Some(cwd) if value.contains('/') => cwd.join(path),
        _ => path,
    };
    path.to_string_lossy().into_owned()
}
/// (#316) The raw `default_engine` and its tier: `env(DARKMUX_DEFAULT_ENGINE) > config.default_engine > lmstudio`.
/// [`crate::default_engine::resolve`] decides whether it names a real engine.
pub fn default_engine() -> String {
    default_engine_with_source().0
}
pub fn default_engine_with_source() -> (String, Source) {
    let (v, s) = pick_string_with_source(
        "DARKMUX_DEFAULT_ENGINE",
        config().default_engine.as_deref(),
        Some(crate::default_engine::LMSTUDIO),
    );
    (v.unwrap(), s)
}

/// LM Studio's base URL: `env(DARKMUX_LMSTUDIO_URL) > config.lmstudio_url > http://localhost:1234`. Callers
/// append their path (#661).
pub fn lmstudio_url() -> String {
    lmstudio_url_with_source().0
}
pub fn lmstudio_url_with_source() -> (String, Source) {
    lmstudio_url_in(config())
}
fn lmstudio_url_in(cfg: &DarkmuxConfig) -> (String, Source) {
    // A trailing `/` is trimmed so a caller's `/v1/...` cannot double up.
    let (value, source) = pick_string_with_source(LMSTUDIO_URL_ENV, cfg.lmstudio_url.as_deref(), Some(LMSTUDIO_URL_DEFAULT));
    (value.unwrap_or_else(|| LMSTUDIO_URL_DEFAULT.to_string()).trim_end_matches('/').to_string(), source)
}

pub const LMSTUDIO_URL_ENV: &str = "DARKMUX_LMSTUDIO_URL";

/// The built-in `lmstudio_url`: LM Studio's own default server address.
pub const LMSTUDIO_URL_DEFAULT: &str = "http://localhost:1234";

/// (#3827) `lmstudio_url` as an operator problem when it cannot be dialed as written.
pub fn lmstudio_url_problem() -> Option<crate::config_enum::InvalidSetting> {
    lmstudio_url_problem_in(config())
}
pub(crate) fn lmstudio_url_problem_in(cfg: &DarkmuxConfig) -> Option<crate::config_enum::InvalidSetting> {
    let (value, source) = lmstudio_url_in(cfg);
    lmstudio_url_problem_of(&value, source)
}
/// A problem unless `value` is `scheme://host[:port]` ([`crate::endpoint::url_host`]). Never quotes the value: a URL
/// may carry credentials.
pub fn lmstudio_url_problem_of(value: &str, source: Source) -> Option<crate::config_enum::InvalidSetting> {
    use crate::config_enum::{InvalidSetting, SetIn};
    if is_dialable_base_url(value) {
        return None;
    }
    let set_in = if source == Source::Env { SetIn::Env(LMSTUDIO_URL_ENV) } else { SetIn::Config("lmstudio_url".to_string()) };
    Some(InvalidSetting {
        set_in,
        problem: "it is not a scheme and a host (`scheme://host[:port]`), so no model call can dial it".to_string(),
        valid: format!("`scheme://host:port`, e.g. `{LMSTUDIO_URL_DEFAULT}` (`darkmux config set lmstudio_url {LMSTUDIO_URL_DEFAULT}`)"),
    })
}

fn is_dialable_base_url(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| !scheme.is_empty()) && crate::endpoint::url_host(url).is_some()
}

pub fn redis_stream() -> String {
    let cfg = config().redis.as_ref().and_then(|r| r.stream.as_deref());
    pick_string("DARKMUX_REDIS_STREAM", cfg, Some("darkmux:flow")).unwrap()
}
/// `XADD MAXLEN ~ N` retention; `0` is unbounded. The built-in is [`crate::config::DEFAULT_REDIS_MAXLEN`] (#1715).
pub fn redis_maxlen() -> usize {
    let cfg = config().redis.as_ref().and_then(|r| r.maxlen);
    pick_parsed("DARKMUX_REDIS_MAXLEN", cfg, Some(crate::config::DEFAULT_REDIS_MAXLEN)).unwrap()
}

/// (#2101) The hub's telemetry stream: the work stream's name plus `:telemetry`.
pub fn redis_telemetry_stream() -> String {
    format!("{}{REDIS_TELEMETRY_STREAM_SUFFIX}", redis_stream())
}

pub const REDIS_TELEMETRY_STREAM_SUFFIX: &str = ":telemetry";

/// (#2101) Retention of [`redis_telemetry_stream`]; `0` is unbounded.
pub fn redis_telemetry_maxlen() -> usize {
    let cfg = config().redis.as_ref().and_then(|r| r.telemetry_maxlen);
    pick_parsed(
        "DARKMUX_REDIS_TELEMETRY_MAXLEN",
        cfg,
        Some(crate::config::DEFAULT_REDIS_TELEMETRY_MAXLEN),
    )
    .unwrap()
}

// Config-only connection bits; the env path is the full `DARKMUX_REDIS_URL`, the password the Keychain. Why: #661.

/// `config.redis.enabled`; `DARKMUX_REDIS_URL` can still enable Redis.
pub fn redis_enabled() -> bool {
    config().redis.as_ref().and_then(|r| r.enabled).unwrap_or(false)
}
/// Redis host (`config.redis.host`). `None` → nothing to assemble.
pub fn redis_host() -> Option<String> {
    config()
        .redis
        .as_ref()
        .and_then(|r| r.host.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}
/// Redis port (`config.redis.port`), default `6379`.
pub fn redis_port() -> u16 {
    config().redis.as_ref().and_then(|r| r.port).unwrap_or(6379)
}
/// Redis logical DB index (`config.redis.db`). `None` → omit the `/<db>` suffix.
pub fn redis_db() -> Option<u8> {
    config().redis.as_ref().and_then(|r| r.db)
}

/// Built-in default for `runtime.max_tokens_per_call`, shared by doctor and dispatch budget. Why: #2836, #3991.
pub const DEFAULT_MAX_TOKENS_PER_CALL: u32 = 32_000;

/// `env(DARKMUX_AUDIT_DIR) > config.audit.dir` (tilde-expanded), or `None`; the caller defaults it.
pub fn audit_dir_override() -> Option<std::path::PathBuf> {
    pick_dir_override(
        env_str("DARKMUX_AUDIT_DIR"),
        config().audit.as_ref().and_then(|a| a.dir.as_deref()),
    )
}
/// `DARKMUX_AUDIT_DIR` set, or `config.audit.enabled`. No `DARKMUX_AUDIT_ENABLED`: setting the dir is the env path.
pub fn audit_enabled() -> bool {
    env_str("DARKMUX_AUDIT_DIR").is_some()
        || config().audit.as_ref().and_then(|a| a.enabled).unwrap_or(false)
}

/// (#1685) `env(DARKMUX_CMD_ENABLED) > config.cmd.enabled > false`, fail closed.
pub fn cmd_enabled() -> bool {
    cmd_enabled_with_source().0
}
pub fn cmd_enabled_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_CMD_ENABLED") {
        // One boolean vocabulary (`parse_bool_token`); `unwrap_or(false)` fails closed. Why: #2774.
        return (parse_bool_token(&s).unwrap_or(false), Source::Env);
    }
    match config().cmd.as_ref().and_then(|g| g.enabled) {
        Some(on) => (on, Source::Config),
        None => (false, Source::BuiltIn),
    }
}
/// `env(DARKMUX_CMD_ALLOWED)` (comma-separated) `> config.cmd.allowed > []`.
pub fn cmd_allowed_verbs() -> Vec<String> {
    cmd_allowed_verbs_with_source().0
}
pub fn cmd_allowed_verbs_with_source() -> (Vec<String>, Source) {
    if let Some(s) = env_str("DARKMUX_CMD_ALLOWED") {
        return (s.split(',').map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect(), Source::Env);
    }
    match config().cmd.as_ref().and_then(|g| g.allowed.clone()) {
        Some(verbs) => (verbs, Source::Config),
        None => (Vec::new(), Source::BuiltIn),
    }
}
/// The gate is on and `verb` is listed.
pub fn cmd_allowed(verb: &str) -> bool {
    cmd_enabled() && cmd_allowed_verbs().iter().any(|v| v == verb)
}

/// `env(DARKMUX_CLIENTS_PROFILES) > cfg.clients.profiles > None` (any local profile). The `_in` form exists because
/// the listener reads `config.json` fresh on every request.
pub fn clients_profiles_in(cfg: &DarkmuxConfig) -> Option<Vec<String>> {
    clients_profiles_with_source_in(cfg).0
}
fn clients_profiles_with_source_in(cfg: &DarkmuxConfig) -> (Option<Vec<String>>, Source) {
    if let Some(s) = env_str("DARKMUX_CLIENTS_PROFILES") {
        let list = s.split(',').map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect();
        return (Some(list), Source::Env);
    }
    match cfg.clients.as_ref().and_then(|c| c.profiles.clone()) {
        Some(list) => (Some(list), Source::Config),
        None => (None, Source::BuiltIn),
    }
}
/// `env(DARKMUX_CLIENTS_PREVIEW_ENABLED) > cfg.clients.preview.enabled > false`, fail closed (#3456).
pub fn clients_preview_enabled_in(cfg: &DarkmuxConfig) -> bool {
    clients_preview_enabled_with_source_in(cfg).0
}
fn clients_preview_enabled_with_source_in(cfg: &DarkmuxConfig) -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_CLIENTS_PREVIEW_ENABLED") {
        return (parse_bool_token(&s).unwrap_or(false), Source::Env);
    }
    match cfg.clients.as_ref().and_then(|c| c.preview.as_ref()).and_then(|p| p.enabled) {
        Some(on) => (on, Source::Config),
        None => (false, Source::BuiltIn),
    }
}
/// (#3560) `env(DARKMUX_CLIENTS_REMOTE) > config > off` against a fresh `cfg`; unregistered is refused (contract 9).
pub fn clients_remote_with_source_in(
    cfg: &DarkmuxConfig,
) -> Result<(crate::config::ClientsRemote, Source), crate::config_enum::BadEnumValue> {
    let setting = crate::config_enum::setting("clients.remote").expect("clients.remote is registered");
    let (token, source) = crate::config_enum::resolve_in(setting, cfg, env_str)?;
    let value = <crate::config::ClientsRemote as crate::config_enum::ConfigEnum>::from_token(token)
        .expect("a resolved token is a token of the registered enum");
    Ok((value, source))
}

pub fn clients_remote() -> Result<crate::config::ClientsRemote, crate::config_enum::BadEnumValue> {
    clients_remote_with_source().map(|(v, _)| v)
}

pub fn clients_remote_with_source(
) -> Result<(crate::config::ClientsRemote, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("clients.remote")
}

pub const CLIENTS_PREVIEW_IDLE_MINUTES_DEFAULT: u64 = 15;
/// (#3459) `env(DARKMUX_CLIENTS_PREVIEW_IDLE_MINUTES) > cfg.clients.preview.idle_minutes > 15`; `0` is never.
pub fn clients_preview_idle_minutes_in(cfg: &DarkmuxConfig) -> u64 {
    clients_preview_idle_minutes_with_source_in(cfg).0
}
fn clients_preview_idle_minutes_with_source_in(cfg: &DarkmuxConfig) -> (u64, Source) {
    let written = cfg
        .clients
        .as_ref()
        .and_then(|c| c.preview.as_ref())
        .and_then(|p| p.idle_minutes);
    let (v, s) = pick_parsed_with_source(
        "DARKMUX_CLIENTS_PREVIEW_IDLE_MINUTES",
        written,
        Some(CLIENTS_PREVIEW_IDLE_MINUTES_DEFAULT),
    );
    (v.unwrap_or(CLIENTS_PREVIEW_IDLE_MINUTES_DEFAULT), s)
}
/// (#3544) The team that signs Mux Bot.
pub const CLIENTS_PAIRING_VERIFIED_TEAMS_DEFAULT: &[&str] = &["5LDXYW8B6T"];
/// (#3544) `env(DARKMUX_CLIENTS_PAIRING_VERIFIED_TEAMS) > cfg.clients.pairing.verified_teams > Mux Bot's team`.
pub fn clients_pairing_verified_teams_in(cfg: &DarkmuxConfig) -> Vec<String> {
    clients_pairing_verified_teams_with_source_in(cfg).0
}
fn clients_pairing_verified_teams_with_source_in(cfg: &DarkmuxConfig) -> (Vec<String>, Source) {
    if let Some(s) = env_str("DARKMUX_CLIENTS_PAIRING_VERIFIED_TEAMS") {
        return (s.split(',').map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect(), Source::Env);
    }
    match cfg.clients.as_ref().and_then(|c| c.pairing.as_ref()).and_then(|p| p.verified_teams.clone()) {
        Some(list) => (list, Source::Config),
        None => (CLIENTS_PAIRING_VERIFIED_TEAMS_DEFAULT.iter().map(|t| t.to_string()).collect(), Source::BuiltIn),
    }
}
/// (#3544) `env(DARKMUX_CLIENTS_PAIRING_DIALOG) > cfg.clients.pairing.dialog > true`.
pub fn clients_pairing_dialog_in(cfg: &DarkmuxConfig) -> bool {
    clients_pairing_dialog_with_source_in(cfg).0
}
fn clients_pairing_dialog_with_source_in(cfg: &DarkmuxConfig) -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_CLIENTS_PAIRING_DIALOG") {
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match cfg.clients.as_ref().and_then(|c| c.pairing.as_ref()).and_then(|p| p.dialog) {
        Some(on) => (on, Source::Config),
        None => (true, Source::BuiltIn),
    }
}
pub fn clients_pairing_verified_teams() -> Vec<String> {
    clients_pairing_verified_teams_in(config())
}
pub fn clients_pairing_verified_teams_with_source() -> (Vec<String>, Source) {
    clients_pairing_verified_teams_with_source_in(config())
}
pub fn clients_pairing_dialog_with_source() -> (bool, Source) {
    clients_pairing_dialog_with_source_in(config())
}
pub fn clients_profiles() -> Option<Vec<String>> {
    clients_profiles_in(config())
}
pub fn clients_profiles_with_source() -> (Option<Vec<String>>, Source) {
    clients_profiles_with_source_in(config())
}
pub fn clients_preview_enabled_with_source() -> (bool, Source) {
    clients_preview_enabled_with_source_in(config())
}
pub fn clients_preview_idle_minutes_with_source() -> (u64, Source) {
    clients_preview_idle_minutes_with_source_in(config())
}

/// (#2093) `env(DARKMUX_HOOKS_ENABLED) > config.hooks.enabled > false`, fail closed. Rules have no env tier.
pub fn hooks_enabled() -> bool {
    if let Some(s) = env_str("DARKMUX_HOOKS_ENABLED") {
        // One boolean vocabulary (`parse_bool_token`); `unwrap_or(false)` fails closed. Why: #2774.
        return parse_bool_token(&s).unwrap_or(false);
    }
    config().hooks.as_ref().and_then(|h| h.enabled).unwrap_or(false)
}
/// `<root>/hooks` under `paths::resolve(ForceUser)`, so `DARKMUX_HOME` is honored. Why: #2093.
#[cfg(not(any(test, feature = "test-support")))]
fn hooks_outbox_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("hooks")
}

/// A test build never defaults onto the real `~/.darkmux/hooks`; a test's own `DARKMUX_HOME` is honored (#994).
#[cfg(any(test, feature = "test-support"))]
fn hooks_outbox_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("hooks");
    }
    resolved.root.join("hooks")
}

/// `config.hooks.outbox_dir` (tilde-expanded) or `<root>/hooks`. Config only.
pub fn hooks_outbox_dir() -> std::path::PathBuf {
    pick_dir(None, config().hooks.as_ref().and_then(|h| h.outbox_dir.as_deref()), hooks_outbox_dir_default)
}
/// (#2450) Which tier `hooks_enabled` came from, through `config()`, so doctor never reads the real config in a test.
pub fn hooks_enabled_provenance() -> &'static str {
    if env_str("DARKMUX_HOOKS_ENABLED").is_some() {
        "env"
    } else if config().hooks.as_ref().and_then(|h| h.enabled).is_some() {
        "config.json"
    } else {
        "default"
    }
}

/// The configured hook rules, verbatim; validated at `HookSink` construction. Config only.
pub fn hooks_rules() -> Vec<crate::config::HookRule> {
    config().hooks.as_ref().and_then(|h| h.rules.clone()).unwrap_or_default()
}
/// (#2093) `env(DARKMUX_HOOKS_MAX_OUTBOX_MB) > config.hooks.max_outbox_mb > 256`: the cap on a rule's undelivered bytes.
pub fn hooks_max_outbox_mb() -> u64 {
    let cfg = config().hooks.as_ref().and_then(|h| h.max_outbox_mb);
    pick_parsed("DARKMUX_HOOKS_MAX_OUTBOX_MB", cfg, Some(256)).unwrap()
}
/// (#2183) Always `<hooks_outbox_dir>/adapters`, so relocating the outbox relocates the adapters.
pub fn hooks_adapters_dir() -> std::path::PathBuf {
    hooks_outbox_dir().join("adapters")
}
/// (#2183) `env(DARKMUX_HOOKS_JQ_TIMEOUT_MS) > config.hooks.jq_timeout_ms > 5000`.
pub fn hooks_jq_timeout_ms() -> u64 {
    let cfg = config().hooks.as_ref().and_then(|h| h.jq_timeout_ms);
    pick_parsed("DARKMUX_HOOKS_JQ_TIMEOUT_MS", cfg, Some(5_000)).unwrap()
}
/// (#2183) `env(DARKMUX_HOOKS_JQ_MAX_OUTPUT_BYTES) > config.hooks.jq_max_output_bytes > 1048576`.
pub fn hooks_jq_max_output_bytes() -> u64 {
    let cfg = config().hooks.as_ref().and_then(|h| h.jq_max_output_bytes);
    pick_parsed("DARKMUX_HOOKS_JQ_MAX_OUTPUT_BYTES", cfg, Some(1_048_576)).unwrap()
}

// The daemon's port and bind: `env > config.serve.* > built-in`, `--port`/`--bind` above all. The server and
// every client resolve through these. Why: #2765.

/// The built-in daemon port, also what `with_defaults` writes.
pub const SERVE_PORT_DEFAULT: u16 = 8765;

/// Loopback only; a non-loopback bind needs `serve.read_auth` and a token.
pub const SERVE_BIND_DEFAULT: &str = "127.0.0.1";

/// `env(DARKMUX_SERVE_PORT) > config.serve.port > 8765`.
pub fn serve_port() -> u16 {
    serve_port_with_source().0
}

/// [`serve_port`] and its tier in one call, for doctor.
pub fn serve_port_with_source() -> (u16, Source) {
    let cfg = config().serve.as_ref().and_then(|s| s.port);
    let (v, src) = pick_parsed_with_source("DARKMUX_SERVE_PORT", cfg, Some(SERVE_PORT_DEFAULT));
    (v.unwrap_or(SERVE_PORT_DEFAULT), src)
}

/// `env(DARKMUX_SERVE_BIND) > config.serve.bind > 127.0.0.1`.
pub fn serve_bind() -> String {
    serve_bind_with_source().0
}

pub fn serve_bind_with_source() -> (String, Source) {
    let cfg = config().serve.as_ref().and_then(|s| s.bind.as_deref());
    let (v, src) = pick_string_with_source("DARKMUX_SERVE_BIND", cfg, Some(SERVE_BIND_DEFAULT));
    (v.unwrap_or_else(|| SERVE_BIND_DEFAULT.to_string()), src)
}

/// Where a client on this machine probes the local daemon: [`serve_bind`]:[`serve_port`], with a wildcard bind
/// collapsed to loopback (a bind directive is not a destination) and IPv6 bracketed.
pub fn serve_client_addr() -> String {
    serve_client_endpoint().addr
}

/// The port a client here connects to; code deciding what to bind keeps [`serve_port`].
pub fn serve_client_port() -> u16 {
    serve_client_endpoint().port
}

/// Where a client on this machine found the daemon's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAddrSource {
    /// The running daemon's own record (`daemon_record`), which knows a
    /// `--port` / `--bind` given on its command line.
    RunningDaemon { pid: u32 },
    Env,
    Config,
    BuiltIn,
}

impl ClientAddrSource {
    pub fn describe(&self) -> String {
        match self {
            ClientAddrSource::RunningDaemon { pid } => format!("from the running daemon's record, pid {pid}"),
            ClientAddrSource::Env => "from DARKMUX_SERVE_* env".into(),
            ClientAddrSource::Config => "from config.json".into(),
            ClientAddrSource::BuiltIn => "built-in default".into(),
        }
    }
}

/// Where a client on this machine should reach the daemon, and which tier
/// said so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientEndpoint {
    /// `<host>:<port>`, a wildcard bind collapsed to loopback.
    pub addr: String,
    pub port: u16,
    pub source: ClientAddrSource,
}

/// The client-side resolver: a live daemon record first (it knows a `--port`), else `env > config.serve.* > built-in`.
pub fn serve_client_endpoint() -> ClientEndpoint {
    match crate::daemon_record::live() {
        Some(rec) => ClientEndpoint {
            addr: format_client_addr(&rec.host, rec.port),
            port: rec.port,
            source: ClientAddrSource::RunningDaemon { pid: rec.pid },
        },
        None => configured_client_endpoint(),
    }
}

fn configured_client_endpoint() -> ClientEndpoint {
    let (port, port_src) = serve_port_with_source();
    let (bind, bind_src) = serve_bind_with_source();
    let source = match (port_src, bind_src) {
        (Source::Env, _) | (_, Source::Env) => ClientAddrSource::Env,
        (Source::Config, _) | (_, Source::Config) => ClientAddrSource::Config,
        (Source::BuiltIn, Source::BuiltIn) => ClientAddrSource::BuiltIn,
    };
    ClientEndpoint { addr: format_client_addr(&bind, port), port, source }
}

/// The address the daemon listens on, a wildcard kept as a wildcard. Separate from [`serve_client_addr`]: the two
/// differ exactly when bind is a wildcard (#2765).
pub fn serve_listen_addr() -> String {
    format_listen_addr(&serve_bind(), serve_port())
}

/// Pure core of [`serve_listen_addr`]; `pub` so `darkmux_serve::run` brackets IPv6 the same way (#2782).
pub fn format_listen_addr(bind: &str, port: u16) -> String {
    let host = bind.trim();
    let host = if host.is_empty() {
        SERVE_BIND_DEFAULT
    } else {
        host
    };
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(_)) => format!("[{host}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

/// Pure core of [`serve_client_addr`]; `pub` for `darkmux_doctor::viewer_link_base` (#2782).
pub fn format_client_addr(bind: &str, port: u16) -> String {
    let host = bind.trim();
    let host = if host.is_empty() {
        SERVE_BIND_DEFAULT
    } else {
        host
    };
    // A wildcard bind is not an address to connect TO.
    let host = match host.parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_unspecified() => SERVE_BIND_DEFAULT,
        _ => host,
    };
    // Bracket a bare IPv6 literal; anything else is used as-is.
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(_)) => format!("[{host}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

/// Seconds without proof of work before the host watchdog kills a dispatch (default 600). `0` is unbounded (#3074).
pub fn inactivity_timeout_seconds() -> u64 {
    inactivity_timeout_seconds_with_source().0
}
/// (#2165) The host forwards the value and this tier into the sandbox, so the runtime can name it.
pub fn inactivity_timeout_seconds_with_source() -> (u64, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.inactivity_timeout_seconds);
    let (v, s) = pick_parsed_with_source("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", cfg, Some(600));
    (v.unwrap(), s)
}
/// (#1276) Bound on a model load or unload, for `gestalt_host::resolved_load_deadline`.
pub fn model_load_timeout_seconds() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.model_load_timeout_seconds);
    pick_parsed("DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS", cfg, Some(600)).unwrap()
}
/// (#2361) Bound on one shell command a step runs, for `bounded_command::configured_timeout`. `0` is unbounded.
pub fn step_command_timeout_seconds() -> u64 {
    step_command_timeout_seconds_with_source().0
}
pub fn step_command_timeout_seconds_with_source() -> (u64, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.step_command_timeout_seconds);
    let (v, s) = pick_parsed_with_source("DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS", cfg, Some(600));
    (v.unwrap(), s)
}
/// (#2678) Wall-clock bound on one `mission launch` run; `0` (default) is unbounded and starts no watchdog.
pub fn mission_wall_clock_timeout_seconds() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.mission_wall_clock_timeout_seconds);
    pick_parsed("DARKMUX_MISSION_WALL_CLOCK_TIMEOUT_SECONDS", cfg, Some(0)).unwrap()
}
/// (#2394) How many dispatch-free steps run at once: `env(DARKMUX_DISPATCH_FREE_CONCURRENCY) > config > 8`, clamped
/// to at least 1. Separate from an endpoint's `limits.concurrent_calls`.
pub fn dispatch_free_concurrency() -> u32 {
    dispatch_free_concurrency_with_source().0
}
pub fn dispatch_free_concurrency_with_source() -> (u32, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.dispatch_free_concurrency);
    let (v, s) = pick_parsed_with_source("DARKMUX_DISPATCH_FREE_CONCURRENCY", cfg, Some(8));
    (v.unwrap().max(1), s)
}
/// (#2772) How many local-model dispatches run at once on one instance: `env > config > declared_parallel` (its
/// `PARALLEL` from `lms ps`), clamped to at least 1, so an unknown `PARALLEL` is 1.
pub fn local_dispatch_concurrency(declared_parallel: u32) -> u32 {
    let cfg = config().runtime.as_ref().and_then(|r| r.local_dispatch_concurrency);
    pick_parsed("DARKMUX_LOCAL_DISPATCH_CONCURRENCY", cfg, Some(declared_parallel))
        .unwrap()
        .max(1)
}
pub fn max_turns() -> Option<u32> {
    max_turns_with_source().0
}
pub fn max_turns_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_turns);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_TURNS", cfg, None)
}
pub fn max_tokens() -> Option<u32> {
    max_tokens_with_source().0
}
pub fn max_tokens_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_tokens);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_TOKENS", cfg, None)
}
/// (#1221) Per-call completion-token cap; `None` is the runtime's `MAX_TOKENS_PER_CALL`.
pub fn max_tokens_per_call() -> Option<u32> {
    max_tokens_per_call_with_source().0
}
pub fn max_tokens_per_call_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_tokens_per_call);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", cfg, None)
}

/// (#1221) How far the model reasons between check-ins; `None` is the runtime's `REASONING_CHECKPOINT_INTERVAL`.
/// Separate from the per-call cap: one bounds an answer, the other samples a thought.
pub fn reasoning_checkpoint_interval_tokens() -> Option<u32> {
    reasoning_checkpoint_interval_tokens_with_source().0
}
pub fn reasoning_checkpoint_interval_tokens_with_source() -> (Option<u32>, Source) {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.reasoning_checkpoint_interval_tokens);
    pick_parsed_with_source("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL", cfg, None)
}

/// (#2171) The generation check-in for calls the reasoning bound does not cover; `None` is the runtime's default.
pub fn generation_checkpoint_interval_tokens() -> Option<u32> {
    generation_checkpoint_interval_tokens_with_source().0
}
pub fn generation_checkpoint_interval_tokens_with_source() -> (Option<u32>, Source) {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.generation_checkpoint_interval_tokens);
    pick_parsed_with_source("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", cfg, None)
}

/// (#2190) Stall recoveries before a dispatch escalates; `None` is the runtime's `MAX_STALL_RECOVERIES`.
pub fn max_stall_recoveries() -> Option<u32> {
    max_stall_recoveries_with_source().0
}
pub fn max_stall_recoveries_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_stall_recoveries);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES", cfg, None)
}

/// Every retired setting whose env var is still set; refused once at CLI entry (`refuse_retired_env`), listed by doctor.
pub fn retired_env_leftovers() -> Vec<crate::config::RetiredLeftover> {
    crate::config::retired_env_leftovers(&env_str)
}

/// `Err` when any leftover env var's policy is to refuse; called at CLI entry for every command but `doctor` and `config`.
pub fn check_retired_env() -> Result<Vec<crate::config::RetiredLeftover>, crate::config::RetiredEnvRefusal> {
    let (refuse, warn): (Vec<_>, Vec<_>) =
        retired_env_leftovers().into_iter().partition(|l| l.policy == crate::config::LeftoverPolicy::Refuse);
    if refuse.is_empty() { Ok(warn) } else { Err(crate::config::RetiredEnvRefusal(refuse)) }
}

/// (#2916) A concurrency cap as jobs at once: `0` is unbounded. The one place that rule lives.
pub fn jobs_at_once(cap: usize) -> usize {
    if cap == 0 {
        usize::MAX
    } else {
        cap
    }
}
// (#2914) The routing seat runs on the utility model, so it has no accessor here.
/// `env(DARKMUX_RADIO_ANSWERER_PROFILE) > config.radio.answerer_profile > None` (the ordinary role precedence).
pub fn radio_answerer_profile() -> Option<String> {
    pick_string("DARKMUX_RADIO_ANSWERER_PROFILE", config().radio.as_ref().and_then(|r| r.answerer_profile.as_deref()), None)
}
/// The shipped humor default: the middle of the dial.
pub const RADIO_HUMOR_DEFAULT: u64 = 50;

/// `env(DARKMUX_RADIO_HUMOR) > config.radio.humor > RADIO_HUMOR_DEFAULT`, clamped to `0..=100`.
pub fn radio_humor() -> u8 {
    // Stored as `u64` (see `RadioConfig::humor`), narrowed here.
    let cfg = config().radio.as_ref().and_then(|r| r.humor);
    let n: u64 = pick_parsed("DARKMUX_RADIO_HUMOR", cfg, Some(RADIO_HUMOR_DEFAULT)).unwrap();
    n.min(100) as u8
}

/// `env(DARKMUX_ACP_IDLE_EXIT_MINUTES) > config > 30`; `0` disables self-exit. Once a session attached, the process
/// is reclaimed only at 48x this, never under 7 days (#1781).
pub fn acp_idle_exit_minutes() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.acp_idle_exit_minutes);
    pick_parsed("DARKMUX_ACP_IDLE_EXIT_MINUTES", cfg, Some(30)).unwrap()
}

/// (#2653) `env(DARKMUX_LIVENESS_RETENTION_HOURS) > config > 168`; `dispatch_liveness` resolves it by its own raw peek.
pub fn liveness_retention_hours() -> u64 {
    liveness_retention_hours_with_source().0
}

/// (#2653) With its tier; falls back to `dispatch_liveness`'s raw peek so doctor agrees with the prune pass when the
/// typed load dropped the whole document.
pub fn liveness_retention_hours_with_source() -> (u64, Source) {
    if let Some(v) =
        env_str("DARKMUX_LIVENESS_RETENTION_HOURS").and_then(|s| s.parse::<u64>().ok())
    {
        return (v, Source::Env);
    }
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.liveness_retention_hours)
        .or_else(crate::dispatch_liveness::raw_config_liveness_retention_hours);
    match cfg {
        Some(v) => (v, Source::Config),
        None => (168, Source::BuiltIn),
    }
}

/// (#1475) Trim keys and values and drop blank bindings: the one normalizer doctor and resolution share.
fn normalize_role_profiles(
    raw: Option<&std::collections::BTreeMap<String, String>>,
) -> std::collections::BTreeMap<String, String> {
    match raw {
        None => std::collections::BTreeMap::new(),
        Some(m) => m
            .iter()
            .filter_map(|(role, profile)| {
                let p = profile.trim();
                (!p.is_empty()).then(|| (role.trim().to_string(), p.to_string()))
            })
            .collect(),
    }
}

/// (#1475) A role's bound profile in a raw map, normalized; `None` when unmapped.
fn lookup_role_profile(
    raw: Option<&std::collections::BTreeMap<String, String>>,
    role_id: &str,
) -> Option<String> {
    normalize_role_profiles(raw).get(role_id.trim()).cloned()
}

/// (#1475) The role -> profile map from `config.json`, normalized. Config only.
pub fn role_profiles() -> std::collections::BTreeMap<String, String> {
    normalize_role_profiles(config().role_profiles.as_ref())
}

/// (#1475) The profile bound to `role_id`, or `None` (the caller falls back to `default_profile`).
pub fn role_profile(role_id: &str) -> Option<String> {
    lookup_role_profile(config().role_profiles.as_ref(), role_id)
}

pub fn default_role() -> Option<String> {
    let cfg = config().runtime.as_ref().and_then(|r| r.default_role.as_deref());
    pick_string("DARKMUX_DEFAULT_ROLE", cfg, None)
}
pub fn daemon_cors_origins() -> Option<String> {
    let cfg = config().runtime.as_ref().and_then(|r| r.daemon_cors_origins.as_deref());
    pick_string("DARKMUX_DAEMON_CORS_ORIGINS", cfg, None)
}
/// (#881) Whether the daemon may read the `darkmux-serve-token` Keychain item. Default `false`.
pub fn serve_token_keychain() -> bool {
    serve_token_keychain_from(config())
}

fn serve_token_keychain_from(cfg: &crate::config::DarkmuxConfig) -> bool {
    cfg.serve.as_ref().and_then(|s| s.token_keychain).unwrap_or(false)
}

/// (#2988) `env(DARKMUX_SERVE_READ_AUTH) > serve.read_auth > false`; execution always needs the token.
pub fn serve_read_auth() -> bool {
    serve_read_auth_with_source().0
}

pub fn serve_read_auth_with_source() -> (bool, Source) {
    resolve_serve_read_auth(env_str("DARKMUX_SERVE_READ_AUTH"), config().serve.as_ref().and_then(|s| s.read_auth))
}

/// An env value that is not a boolean word resolves on: a typo in a security switch requires the token.
fn resolve_serve_read_auth(env: Option<String>, cfg: Option<bool>) -> (bool, Source) {
    if let Some(s) = env {
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match cfg {
        Some(v) => (v, Source::Config),
        None => (false, Source::BuiltIn),
    }
}
/// (#1011) `env(DARKMUX_INJECTED_CONTEXT_FRACTION) > config > 0.15`, clamped to `[0.0, 1.0]`.
pub fn injected_context_fraction() -> f64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.injected_context_fraction);
    let env = env_str("DARKMUX_INJECTED_CONTEXT_FRACTION").and_then(|s| s.parse::<f64>().ok());
    // `clamp` passes `NaN` through.
    env.into_iter().chain(cfg).find(|v| v.is_finite()).unwrap_or(0.15).clamp(0.0, 1.0)
}
/// `env(DARKMUX_STRICT_SELECTION) > config.runtime.strict_selection > false`.
pub fn strict_selection() -> bool {
    if let Some(s) = env_str("DARKMUX_STRICT_SELECTION") {
        // One boolean vocabulary (`parse_bool_token`); `unwrap_or(false)` fails closed. Why: #2774.
        return parse_bool_token(&s).unwrap_or(false);
    }
    config().runtime.as_ref().and_then(|r| r.strict_selection).unwrap_or(false)
}
/// (#2774) The one boolean-token vocabulary, shared with `darkmux config set`; case-insensitive and trimmed. `None`
/// for anything else: each caller decides.
#[must_use]
pub fn parse_bool_token(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// An opt-out: `env(DARKMUX_CHECK_UPDATES) > config.runtime.check_updates > true`.
pub fn check_updates() -> bool {
    if let Some(s) = env_str("DARKMUX_CHECK_UPDATES") {
        // (#2774) An unrecognized token reads `true`: these are opt-outs, so a typo must not turn one off.
        return parse_bool_token(&s).unwrap_or(true);
    }
    config().runtime.as_ref().and_then(|r| r.check_updates).unwrap_or(true)
}

/// (#1548) An opt-out: `env(DARKMUX_FEEDBACK_INJECTION) > config > true`; the dispatch forwards the resolved value
/// into the sandbox.
pub fn feedback_injection() -> bool {
    feedback_injection_with_source().0
}
pub fn feedback_injection_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_FEEDBACK_INJECTION") {
        // (#2774) `parse_bool_token`, like every other boolean here.
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match config().runtime.as_ref().and_then(|r| r.feedback_injection) {
        Some(v) => (v, Source::Config),
        None => (true, Source::BuiltIn),
    }
}

/// (#2094) `env(DARKMUX_TURN_DELAY_MS) > config.runtime.turn_delay_ms > 0`; the runtime clamps it below the inactivity bound.
pub fn turn_delay_ms() -> u64 {
    turn_delay_ms_with_source().0
}
pub fn turn_delay_ms_with_source() -> (u64, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.turn_delay_ms);
    let (v, s) = pick_parsed_with_source("DARKMUX_TURN_DELAY_MS", cfg, Some(0));
    (v.unwrap(), s)
}

/// (#906) An opt-in: `env(DARKMUX_TESTS_ON_HOST) > config > false`; a typo keeps the tests in the sandbox.
pub fn tests_on_host_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_TESTS_ON_HOST") {
        return (parse_bool_token(&s).unwrap_or(false), Source::Env);
    }
    match config().runtime.as_ref().and_then(|r| r.tests_on_host) {
        Some(v) => (v, Source::Config),
        None => (false, Source::BuiltIn),
    }
}

/// (#3112) The default `sandbox.memory`.
pub const SANDBOX_MEMORY_DEFAULT: &str = "4g";

pub const SANDBOX_MEMORY_ENV: &str = "DARKMUX_SANDBOX_MEMORY";

/// (#3112) `env(DARKMUX_SANDBOX_MEMORY) > config.sandbox.memory > "4g"`; refused at every entry point when not a size.
pub fn sandbox_memory() -> String {
    sandbox_memory_with_source().0
}
pub fn sandbox_memory_with_source() -> (String, Source) {
    sandbox_memory_in(config())
}
fn sandbox_memory_in(cfg: &DarkmuxConfig) -> (String, Source) {
    let written = cfg.sandbox.as_ref().and_then(|s| s.memory.as_deref());
    let (value, source) = pick_string_with_source(SANDBOX_MEMORY_ENV, written, Some(SANDBOX_MEMORY_DEFAULT));
    (value.unwrap_or_else(|| SANDBOX_MEMORY_DEFAULT.to_string()), source)
}

/// (#3112) `sandbox.memory` as an operator problem when it is not a memory limit.
pub fn sandbox_memory_problem() -> Option<crate::config_enum::InvalidSetting> {
    sandbox_memory_problem_in(config())
}
pub(crate) fn sandbox_memory_problem_in(cfg: &DarkmuxConfig) -> Option<crate::config_enum::InvalidSetting> {
    let (value, source) = sandbox_memory_in(cfg);
    sandbox_memory_problem_of(&value, source)
}
pub fn sandbox_memory_problem_of(value: &str, source: Source) -> Option<crate::config_enum::InvalidSetting> {
    use crate::config_enum::{InvalidSetting, SetIn};
    let why = crate::size::sandbox_memory_bytes(value).err()?;
    let set_in = if source == Source::Env { SetIn::Env(SANDBOX_MEMORY_ENV) } else { SetIn::Config("sandbox.memory".to_string()) };
    Some(InvalidSetting {
        set_in,
        problem: why,
        valid: format!("{} (`darkmux config set sandbox.memory 16g`)", crate::size::SANDBOX_MEMORY_FORM),
    })
}

/// (#3275) `env(DARKMUX_CONTAINER_USER) > config.runtime.container_user > None`; with none, the platform answers.
pub fn container_user_override() -> Option<String> {
    container_user_override_with_source().0
}
pub fn container_user_override_with_source() -> (Option<String>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.container_user.as_deref());
    pick_string_with_source("DARKMUX_CONTAINER_USER", cfg, None)
}

/// (#2107) `env(DARKMUX_HOST_SAMPLER_INTERVAL_MS) > config > 5000`; `0` disables the sampler.
pub fn host_sampler_interval_ms() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.host_sampler_interval_ms);
    pick_parsed("DARKMUX_HOST_SAMPLER_INTERVAL_MS", cfg, Some(5000)).unwrap()
}

/// (#2928) `env(DARKMUX_LIVE_SAMPLE_MS) > config > 250`; `0` is off, else clamped, and the clamp is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveCadence {
    pub configured_ms: u64,
    pub effective_ms: u64,
    pub source: Source,
}

impl LiveCadence {
    pub fn enabled(&self) -> bool {
        self.effective_ms > 0
    }
    pub fn clamped(&self) -> bool {
        self.configured_ms != self.effective_ms
    }
}

/// (#2928) Below this, the host's 250 ms trajectory poll bounds latency, not the knob.
pub const LIVE_SAMPLE_MS_MIN: u64 = 100;
/// (#2928) The runtime's silence tick follows the knob and may never be slower than its old 1 s.
pub const LIVE_SAMPLE_MS_MAX: u64 = 1000;
const LIVE_SAMPLE_MS_DEFAULT: u64 = 250;

pub fn live_cadence() -> LiveCadence {
    let cfg = config().runtime.as_ref().and_then(|r| r.live_sample_ms);
    let (v, source) = pick_parsed_with_source("DARKMUX_LIVE_SAMPLE_MS", cfg, Some(LIVE_SAMPLE_MS_DEFAULT));
    let configured_ms = v.unwrap_or(LIVE_SAMPLE_MS_DEFAULT);
    let effective_ms = if configured_ms == 0 { 0 } else { configured_ms.clamp(LIVE_SAMPLE_MS_MIN, LIVE_SAMPLE_MS_MAX) };
    LiveCadence { configured_ms, effective_ms, source }
}

/// (#2928) [`live_cadence`]'s effective value: `0` when the channel is off.
pub fn live_sample_ms() -> u64 {
    live_cadence().effective_ms
}

// The one host sampler's lock file: internal coordination, no env or config tier. Why: #2413.

/// `<darkmux-home>/liveness/`, shared with `dispatch_liveness`'s heartbeat files.
pub fn liveness_dir() -> std::path::PathBuf {
    liveness_dir_default()
}

/// `dispatch_liveness::liveness_dir()`, so doctor and the sampler lock target where heartbeats land; it carries its
/// own test isolation (#2653).
fn liveness_dir_default() -> std::path::PathBuf {
    crate::dispatch_liveness::liveness_dir()
}

/// The singleton host sampler's lock file. See `darkmux_crew::host_sampler_lock`. Why: #2413.
pub fn host_sampler_lock_path() -> std::path::PathBuf {
    liveness_dir().join("host-sampler.lock")
}

// Thermal governor and breaker: `env(DARKMUX_THERMAL_*) > config.runtime.thermal.* > default`; on by default.
// Why: #2110, #2109.

pub fn thermal_enabled() -> bool {
    thermal_enabled_with_source().0
}

/// With its tier, so `dispatch start.bounds` can say whether thermal pacing was armed.
pub fn thermal_enabled_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_THERMAL_ENABLED") {
        // (#2774) An unrecognized token reads `true`: these are opt-outs, so a typo must not turn one off.
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.enabled) {
        Some(v) => (v, Source::Config),
        None => (true, Source::BuiltIn),
    }
}

/// (#2846) `env(DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY) > config > conclude`; unrecognized is an error (#2947).
pub fn detection_degeneracy_policy(
) -> Result<crate::config::DetectionPolicy, crate::config_enum::BadEnumValue> {
    detection_degeneracy_policy_with_source().map(|(v, _)| v)
}

/// With its tier, for doctor and the `dispatch start.bounds` stamp.
pub fn detection_degeneracy_policy_with_source(
) -> Result<(crate::config::DetectionPolicy, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.detection.degeneracy.policy")
}

pub const MEMORY_PRESSURE_GATE_DEFAULT: &str = "warning";

/// (#3538) `env(DARKMUX_MEMORY_PRESSURE_GATE) > config.runtime.memory.pressure_gate > warning`; unregistered is an error.
pub fn memory_pressure_gate() -> Result<crate::config::PressureGate, crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.memory.pressure_gate").map(|(v, _)| v)
}

/// (#3112) `env(DARKMUX_SANDBOX) > config.runtime.sandbox > this host's default`, with its tier; unregistered is
/// an error. Read elsewhere only through `darkmux_sandbox::selection` (`tests/sandbox_setting_reads.rs`).
pub fn sandbox_with_source(
) -> Result<(crate::config::SandboxKind, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.sandbox")
}

/// [`sandbox_with_source`] against a fresh `cfg`, for `darkmux client serve`.
pub fn sandbox_with_source_in(
    cfg: &DarkmuxConfig,
) -> Result<(crate::config::SandboxKind, Source), crate::config_enum::BadEnumValue> {
    let setting = crate::config_enum::setting("runtime.sandbox").expect("runtime.sandbox is registered");
    let (token, source) = crate::config_enum::resolve_in(setting, cfg, env_str)?;
    let kind = <crate::config::SandboxKind as crate::config_enum::ConfigEnum>::from_token(token)
        .expect("a resolved token is a token of the registered enum");
    Ok((kind, source))
}

/// This host's default sandbox; a test build gets Docker everywhere, so no test depends on its host.
pub fn sandbox_default() -> &'static str {
    sandbox_default_for(cfg!(feature = "test-support"), darkmux_platform::current())
}

fn sandbox_default_for(test_build: bool, platform: &dyn darkmux_platform::Platform) -> &'static str {
    if test_build {
        return crate::config::SandboxKind::Docker.as_str();
    }
    sandbox_default_on(platform)
}

fn sandbox_default_on(platform: &dyn darkmux_platform::Platform) -> &'static str {
    crate::config::SandboxKind::from(platform.default_sandbox()).as_str()
}

/// `env > config > serious`; an unrecognized state is an error (#2947), so a typo cannot disarm throttling.
pub fn thermal_pause_at() -> Result<crate::config::ThermalState, crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.thermal.pause_at").map(|(v, _)| v)
}

/// `env > config > fair`; an unrecognized state is an error, as for [`thermal_pause_at`].
pub fn thermal_resume_at() -> Result<crate::config::ThermalState, crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.thermal.resume_at").map(|(v, _)| v)
}

/// `env > config > 60000`.
pub fn thermal_resume_hold_ms() -> u64 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.resume_hold_ms);
    pick_parsed("DARKMUX_THERMAL_RESUME_HOLD_MS", cfg, Some(60_000)).unwrap()
}

/// The built-in `max_pause_ms`, shared by [`thermal_max_pause_ms`] and [`thermal_pace_staleness_ceiling_ms`].
pub const THERMAL_MAX_PAUSE_MS_DEFAULT: u64 = 900_000;

/// Cap (ms) on one pause episode before the breaker takes over. Default `900000`; `0` is unbounded (#2774).
/// For a positive ceiling, use [`thermal_pace_staleness_ceiling_ms`].
pub fn thermal_max_pause_ms() -> u64 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.max_pause_ms);
    pick_parsed("DARKMUX_THERMAL_MAX_PAUSE_MS", cfg, Some(THERMAL_MAX_PAUSE_MS_DEFAULT)).unwrap()
}

/// (#2774) The pace file's staleness ceiling: `max_pause_ms` with `0` read as the default, since a `0` freshness
/// window would ignore every pause, and a never-expiring one would let a dead writer's pause hold forever (#2114).
pub fn thermal_pace_staleness_ceiling_ms() -> u64 {
    match thermal_max_pause_ms() {
        0 => THERMAL_MAX_PAUSE_MS_DEFAULT,
        n => n,
    }
}

/// `env > config > 50`.
pub fn thermal_min_cpu_speed_limit_pct() -> u64 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.min_cpu_speed_limit_pct);
    pick_parsed("DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT", cfg, Some(50)).unwrap()
}

/// (#2109) Consecutive samples below the floor before the breaker trips on it. Default `3`, clamped to at least 1
/// (`0` would trip on every sample); doctor warns via [`thermal_speed_limit_hold_samples_raw`].
pub fn thermal_speed_limit_hold_samples() -> u32 {
    thermal_speed_limit_hold_samples_raw().max(1)
}

/// Without the floor, so doctor can say an explicit `0` was read as `1`.
pub fn thermal_speed_limit_hold_samples_raw() -> u32 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.speed_limit_hold_samples);
    pick_parsed("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES", cfg, Some(3)).unwrap()
}

// Tiers 2-4 of the thermal ladder, added around the governor and breaker. Why: #2774.

/// (#2774) `env > config > 15000`.
pub fn thermal_duty_delay_ms() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.duty_delay_ms);
    pick_parsed("DARKMUX_THERMAL_DUTY_DELAY_MS", cfg, Some(15_000)).unwrap()
}

/// (#2774) The ratchet multiplier on each `serious` recovery. Default `2`, clamped to at least 1 (`0` would zero the delay).
pub fn thermal_ratchet_factor() -> u32 {
    thermal_ratchet_factor_raw().max(1)
}

/// Without the floor, for doctor.
pub fn thermal_ratchet_factor_raw() -> u32 {
    let cfg = config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.ratchet_factor);
    pick_parsed("DARKMUX_THERMAL_RATCHET_FACTOR", cfg, Some(2)).unwrap()
}

/// (#2774) `serious` episodes before the next escalates to an operator-gated pause. Default `2`; `0` is unbounded,
/// so it is not clamped.
pub fn thermal_episode_threshold() -> u32 {
    let cfg = config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.episode_threshold);
    pick_parsed("DARKMUX_THERMAL_EPISODE_THRESHOLD", cfg, Some(2)).unwrap()
}

/// (#2774) `env > config > true`.
pub fn thermal_tier4_enabled() -> bool {
    if let Some(s) = env_str("DARKMUX_THERMAL_TIER4_ENABLED") {
        // (#2774) An unrecognized token reads `true`: these are opt-outs, so a typo must not turn one off.
        return parse_bool_token(&s).unwrap_or(true);
    }
    config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.tier4_enabled)
        .unwrap_or(true)
}

/// (#2779) A scenario file that simulates this machine's thermal and battery readings. Env only: a simulation must
/// not persist in `config.json`. Resolved in `darkmux_crew::host_source`.
pub fn host_source_script() -> Option<std::path::PathBuf> {
    env_str("DARKMUX_HOST_SOURCE_SCRIPT").map(std::path::PathBuf::from)
}

// Battery-charge policy: `env(DARKMUX_POWER_*) > config.power.* > default`; a machine with no battery is never
// gated (`darkmux_crew::power_policy`). Why: #2706.

/// `env > config > 50`, clamped to `0..=100`; `0` disables the floor.
pub fn power_min_battery_pct() -> u8 {
    power_min_battery_pct_with_source().0
}

/// With its tier, for the `dispatch start.bounds` stamp.
pub fn power_min_battery_pct_with_source() -> (u8, Source) {
    let cfg = config().power.as_ref().and_then(|p| p.min_battery_pct);
    let (v, s) = pick_parsed_with_source::<u64>("DARKMUX_POWER_MIN_BATTERY_PCT", cfg, Some(50));
    (v.unwrap().min(100) as u8, s)
}

/// `env > config > true`.
pub fn power_refuse_start_below_min() -> bool {
    if let Some(s) = env_str("DARKMUX_POWER_REFUSE_START_BELOW_MIN") {
        // (#2774) An unrecognized token reads `true`: these are opt-outs, so a typo must not turn one off.
        return parse_bool_token(&s).unwrap_or(true);
    }
    config().power.as_ref().and_then(|p| p.refuse_start_below_min).unwrap_or(true)
}

/// `env > config > true`.
pub fn power_pause_running_below_min() -> bool {
    power_pause_running_below_min_with_source().0
}

/// With its tier, for the `dispatch start.bounds` stamp.
pub fn power_pause_running_below_min_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN") {
        // (#2774) An unrecognized token reads `true`: these are opt-outs, so a typo must not turn one off.
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match config().power.as_ref().and_then(|p| p.pause_running_below_min) {
        Some(v) => (v, Source::Config),
        None => (true, Source::BuiltIn),
    }
}

/// (#1230) `env(DARKMUX_MISSION_STALE_ACTIVE_DAYS) > config.mission.stale_active_days > 14`.
pub fn mission_stale_active_days() -> u64 {
    let cfg = config().mission.as_ref().and_then(|m| m.stale_active_days);
    pick_parsed("DARKMUX_MISSION_STALE_ACTIVE_DAYS", cfg, Some(14)).unwrap()
}

// Directories: `env(DARKMUX_*_DIR) > config.dirs.X (tilde-expanded) > built-in`, each in its own accessor. Why: #661.

/// `env(DARKMUX_FLOWS_DIR) > config.dirs.flows > <darkmux root>/flows`.
pub fn flows_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_FLOWS_DIR"),
        config().dirs.as_ref().and_then(|d| d.flows.as_deref()),
        flows_dir_default,
    )
}

/// Under `paths::resolve`, so `DARKMUX_HOME` is honored. Why: #2359.
#[cfg(not(any(test, feature = "test-support")))]
fn flows_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("flows")
}

/// (#994) A test build never defaults onto the real flows dir; a test's own `DARKMUX_HOME` is honored (#2359).
#[cfg(any(test, feature = "test-support"))]
fn flows_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    // (#2717) A root the leak sentinel pinned is treated like the real root.
    let sentinel_root = std::env::var_os(crate::test_isolation::SENTINEL_ROOT_VAR)
        .map(std::path::PathBuf::from);
    if real_user_root.as_ref() == Some(&resolved.root)
        || sentinel_root.as_ref() == Some(&resolved.root)
    {
        return crate::paths::test_isolated_dir("flows");
    }
    resolved.root.join("flows")
}

/// (#2265) `env(DARKMUX_FINDINGS_DIR) > config.dirs.findings > <darkmux root>/findings`.
pub fn findings_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_FINDINGS_DIR"),
        config().dirs.as_ref().and_then(|d| d.findings.as_deref()),
        findings_dir_default,
    )
}

/// Under `paths::resolve`, so `DARKMUX_HOME` is honored. Why: #2265.
#[cfg(not(any(test, feature = "test-support")))]
fn findings_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("findings")
}

/// A test build never defaults onto the real findings dir; a test's own `DARKMUX_HOME` is honored (#994).
#[cfg(any(test, feature = "test-support"))]
fn findings_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("findings");
    }
    resolved.root.join("findings")
}

/// (#2265) `env(DARKMUX_MODS_DIR) > config.dirs.mods > <darkmux root>/mods`.
pub fn mods_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_MODS_DIR"),
        config().dirs.as_ref().and_then(|d| d.mods.as_deref()),
        mods_dir_default,
    )
}

/// Under `paths::resolve`, so `DARKMUX_HOME` is honored.
#[cfg(not(any(test, feature = "test-support")))]
fn mods_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("mods")
}

/// A test build never defaults onto the real mods dir; a test's own `DARKMUX_HOME` is honored.
#[cfg(any(test, feature = "test-support"))]
fn mods_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("mods");
    }
    resolved.root.join("mods")
}

/// (#1585) `env(DARKMUX_LAB_DIR) > config.dirs.lab > <darkmux root>/lab`. Unset must not mean absent.
pub fn lab_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_LAB_DIR"),
        config().dirs.as_ref().and_then(|d| d.lab.as_deref()),
        lab_dir_default,
    )
}

/// The resolver lab runs are written through, so read and write cannot disagree. Why: #1585.
#[cfg(not(any(test, feature = "test-support")))]
fn lab_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).lab
}

/// A test build never defaults onto the real lab dir; a test's own `DARKMUX_HOME` is honored (#994).
#[cfg(any(test, feature = "test-support"))]
fn lab_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    // The throwaway only when resolution landed on the real user root.
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("lab");
    }
    resolved.lab
}

/// (#703) Host cache for the extracted `darkmux-runtime` binary: `<darkmux root>/runtime`, no override tier. Under
/// `paths::resolve` with the test-build redirect, since dispatch writes here (#2450).
#[cfg(not(any(test, feature = "test-support")))]
pub fn runtime_cache_dir() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("runtime")
}

#[cfg(any(test, feature = "test-support"))]
pub fn runtime_cache_dir() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("runtime");
    }
    resolved.root.join("runtime")
}

/// (#703) Host toolchain cache bind-mounted at `/darkmux-cache`: `<darkmux root>/cache`, no override tier.
/// Same root and redirect as [`runtime_cache_dir`] (#2450).
#[cfg(not(any(test, feature = "test-support")))]
pub fn cache_dir() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("cache")
}

#[cfg(any(test, feature = "test-support"))]
pub fn cache_dir() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("cache");
    }
    resolved.root.join("cache")
}

/// (#3561) The toolchains darkmux fetches and verifies for a host sandbox: `<darkmux root>/toolchains`.
#[cfg(not(any(test, feature = "test-support")))]
pub fn toolchains_dir() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("toolchains")
}

/// In a test build, always the isolated scratch folder: a test installs a fake verified toolchain (#3575).
#[cfg(any(test, feature = "test-support"))]
pub fn toolchains_dir() -> std::path::PathBuf {
    crate::paths::test_isolated_dir("toolchains")
}

/// `env(DARKMUX_FLEET_FILE) > config.dirs.fleet_file > <darkmux root>/fleet.json`.
pub fn fleet_file() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_FLEET_FILE"),
        config().dirs.as_ref().and_then(|d| d.fleet_file.as_deref()),
        fleet_file_default,
    )
}

/// Under `paths::resolve`, so `DARKMUX_HOME` is honored. Why: #2450.
fn fleet_file_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("fleet.json")
}

// No test-build guard: a test that isolates by moving `HOME` would be hijacked by it. Why: #2450.

// Override-only (`env > config.dirs.X`, else `None`): each caller applies its own default.

/// `env(DARKMUX_IDENTITY_PATH) > config.dirs.identity`; the caller defaults to `~/.darkmux/identity.md`.
pub fn identity_path_override() -> Option<std::path::PathBuf> {
    pick_dir_override(
        env_str("DARKMUX_IDENTITY_PATH"),
        config().dirs.as_ref().and_then(|d| d.identity.as_deref()),
    )
}

/// The override candidates for a search-path dir: env, then config, both tilde-expanded (#3795), for a caller to
/// prepend to its built-in list. Empty when neither is set.
fn override_dirs(env_value: Option<String>, cfg: Option<&str>) -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Some(s) = env_value {
        v.push(crate::paths::expand_tilde(&s));
    }
    if let Some(s) = cfg.filter(|s| !s.trim().is_empty()) {
        v.push(crate::paths::expand_tilde(s));
    }
    v
}

/// `env(DARKMUX_TEMPLATES_DIR)` then `config.dirs.templates`; no caller searches the cwd (#2432, #2553).
pub fn templates_override_dirs() -> Vec<std::path::PathBuf> {
    override_dirs(
        env_str("DARKMUX_TEMPLATES_DIR"),
        config().dirs.as_ref().and_then(|d| d.templates.as_deref()),
    )
}

/// `env(DARKMUX_SKILLS_DIR)` then `config.dirs.skills`; the cwd is never a candidate (#3795).
pub fn skills_override_dirs() -> Vec<std::path::PathBuf> {
    override_dirs(
        env_str("DARKMUX_SKILLS_DIR"),
        config().dirs.as_ref().and_then(|d| d.skills.as_deref()),
    )
}

/// (#3795) Why a set skills-source override cannot be used: a relative value names a different source in every
/// working directory (the #2664 rule).
pub fn relative_skills_dir_problem() -> Option<String> {
    relative_skills_dir_problem_for(
        env_str("DARKMUX_SKILLS_DIR").as_deref(),
        config().dirs.as_ref().and_then(|d| d.skills.as_deref()),
        std::env::current_dir().ok().as_deref(),
    )
}

/// [`relative_skills_dir_problem`] over given values.
pub fn relative_skills_dir_problem_for(env: Option<&str>, cfg: Option<&str>, cwd: Option<&std::path::Path>) -> Option<String> {
    let env_fix = |meant: &str| format!("export DARKMUX_SKILLS_DIR={meant}");
    let cfg_fix = |meant: &str| format!("darkmux config set dirs.skills {meant}");
    relative_dir_problem("DARKMUX_SKILLS_DIR", env, cwd, env_fix).or_else(|| relative_dir_problem("dirs.skills", cfg, cwd, cfg_fix))
}

fn relative_dir_problem(setting: &str, raw: Option<&str>, cwd: Option<&std::path::Path>, fix: impl Fn(&str) -> String) -> Option<String> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if crate::paths::expand_tilde(raw).is_absolute() {
        return None;
    }
    let meant = cwd.map(|c| c.join(raw).display().to_string()).unwrap_or_else(|| format!("/path/to/{raw}"));
    Some(format!(
        "{setting} is a relative path ({raw}), which names a different skills source in every directory, \
         so `darkmux init` would install the skills of whatever repository it runs in; \
         set it to an absolute path, e.g. {}",
        fix(&meant)
    ))
}

// (5.0) Every location the settings resolve to, withheld from a remote viewer (`panel_audience`).
// `every_accessor_that_can_name_a_location_is_read` keeps the table complete.

/// The locations a resolved setting's value names.
pub trait AsLocations {
    fn as_locations(&self) -> Vec<String>;
}

impl AsLocations for String {
    fn as_locations(&self) -> Vec<String> {
        vec![self.clone()]
    }
}

impl AsLocations for std::path::PathBuf {
    fn as_locations(&self) -> Vec<String> {
        vec![self.to_string_lossy().into_owned()]
    }
}

impl<T: AsLocations> AsLocations for Option<T> {
    fn as_locations(&self) -> Vec<String> {
        self.iter().flat_map(AsLocations::as_locations).collect()
    }
}

impl<T: AsLocations> AsLocations for Vec<T> {
    fn as_locations(&self) -> Vec<String> {
        self.iter().flat_map(AsLocations::as_locations).collect()
    }
}

impl AsLocations for crate::config::HookRule {
    fn as_locations(&self) -> Vec<String> {
        self.http.iter().chain(&self.file).cloned().collect()
    }
}

impl AsLocations for ClientEndpoint {
    fn as_locations(&self) -> Vec<String> {
        vec![self.addr.clone()]
    }
}

impl AsLocations for crate::config::RetiredLeftover {
    fn as_locations(&self) -> Vec<String> {
        vec![self.value.clone()]
    }
}

macro_rules! location_accessors {
    ($($accessor:ident),* $(,)?) => {
        /// Every accessor here whose value names an address, path or URL.
        pub const LOCATION_ACCESSORS: &[(&str, fn() -> Vec<String>)] =
            &[$((stringify!($accessor), || $accessor().as_locations())),*];
    };
}

location_accessors!(
    lms_bin,
    tensorfold_bin,
    flint_bin,
    lmstudio_url,
    fleet_identity_bin,
    redis_host,
    audit_dir_override,
    hooks_outbox_dir,
    hooks_rules,
    hooks_adapters_dir,
    serve_bind,
    serve_client_addr,
    serve_client_endpoint,
    serve_listen_addr,
    retired_env_leftovers,
    daemon_cors_origins,
    liveness_dir,
    host_sampler_lock_path,
    host_source_script,
    flows_dir,
    findings_dir,
    mods_dir,
    lab_dir,
    runtime_cache_dir,
    cache_dir,
    toolchains_dir,
    fleet_file,
    identity_path_override,
    templates_override_dirs,
    skills_override_dirs,
    // (#3795) The refusal names the absolute path the relative value meant.
    relative_skills_dir_problem,
);

/// Every address, path and URL the settings resolve to now, one entry per value.
pub fn resolved_locations() -> Vec<String> {
    LOCATION_ACCESSORS.iter().flat_map(|(_, read)| read()).collect()
}

#[cfg(test)]
mod location_guard {
    use super::*;

    /// Accessors that return text but name no location, each with why.
    const NOT_LOCATIONS: &[(&str, &str)] = &[
        ("config_json_at_load", "the whole config, for a preflight; every value in it is read through its own accessor"),
        ("config_json_now", "the whole config as the file has it now, for the same preflight"),
        ("SERVE_BIND_DEFAULT", "the default bind, public in the source; the bind in effect is read through `serve_bind`"),
        ("FLEET_BUSY_POLICY_DEFAULT", "the default busy policy token, public in the source (the policy in effect is withheld where printed)"),
        ("FLEET_IDENTITY_PROVIDER_DEFAULT", "the default provider's name"),
        ("REDIS_TELEMETRY_STREAM_SUFFIX", "a stream name's suffix"),
        ("LOCATION_ACCESSORS", "this table itself: accessor names and functions, no value"),
        ("machine_id", "this machine's public name, which every viewer reads"),
        ("default_engine", "an engine's name: `lmstudio` or an endpoint id, which viewers read"),
        ("container_user_override", "a numeric user and group id, or `image`"),
        ("SANDBOX_MEMORY_DEFAULT", "the default memory size, public in the source"),
        ("SANDBOX_MEMORY_ENV", "an env var's name"),
        ("sandbox_memory", "a memory size"),
        ("sandbox_memory_with_source", "a memory size and its tier"),
        ("sandbox_memory_problem", "a bad memory size, where it was set and the accepted form"),
        ("sandbox_memory_problem_in", "a bad memory size, where it was set and the accepted form"),
        ("sandbox_memory_problem_of", "a bad memory size, where it was set and the accepted form"),
        ("LMSTUDIO_URL_DEFAULT", "the default LM Studio address, public in the source; the address in effect is read through `lmstudio_url`"),
        ("LMSTUDIO_URL_ENV", "an env var's name"),
        ("lmstudio_url_problem", "where `lmstudio_url` was set and the accepted form, never the value"),
        ("lmstudio_url_problem_in", "where `lmstudio_url` was set and the accepted form, never the value"),
        ("lmstudio_url_problem_of", "where `lmstudio_url` was set and the accepted form, never the value"),
        ("relative_skills_dir_problem_for", "the same check over values it is given; the message for the values in effect is read through `relative_skills_dir_problem`"),
        ("fleet_mode", "an enum value"),
        ("declared_fleet_mode", "an enum value"),
        ("fleet_busy_policy", "an enum value (withheld where printed, as the execution surface)"),
        ("fleet_identity_provider", "an enum value"),
        ("fleet_defaults_radio_answerer_profile", "a profile name"),
        ("radio_answerer_profile", "a profile name"),
        ("redis_stream", "a stream name"),
        ("redis_telemetry_stream", "a stream name"),
        ("cmd_allowed_verbs", "CLI verb names"),
        ("clients_profiles", "profile names a paired client app may run on"),
        ("clients_profiles_in", "profile names a paired client app may run on, against a given config"),
        ("CLIENTS_PAIRING_VERIFIED_TEAMS_DEFAULT", "developer team ids, public in the source"),
        ("clients_pairing_verified_teams_in", "developer team ids, against a given config"),
        ("clients_pairing_verified_teams", "developer team ids"),
        ("hooks_enabled_provenance", "which tier set a switch"),
        ("check_retired_env", "the same leftovers as `retired_env_leftovers`, split by policy"),
        ("role_profiles", "role and profile names"),
        ("default_role", "a role name"),
        ("live_cadence", "milliseconds and a tier"),
        ("detection_degeneracy_policy", "an enum value"),
        ("thermal_pause_at", "an enum value"),
        ("memory_pressure_gate", "an enum value"),
        ("sandbox_with_source", "an enum value and its tier"),
        ("sandbox_default", "an enum token"),
        ("sandbox_with_source_in", "an enum value and its tier"),
        ("clients_remote", "an enum value"),
        ("clients_remote_with_source", "an enum value and its tier"),
        ("clients_remote_with_source_in", "an enum value and its tier"),
        ("MEMORY_PRESSURE_GATE_DEFAULT", "the default memory pressure gate token, public in the source"),
        ("thermal_resume_at", "an enum value"),
        ("resolved_locations", "the union of LOCATION_ACCESSORS itself"),
        ("config", "the whole config.json document: its locations are read by the accessors named here and `panel_audience::config_scrub_values`"),
        ("env_str", "the raw environment reader the accessors are built on; each location it reads is read through its accessor"),
        ("format_listen_addr", "formats its arguments; the resolved address is `serve_listen_addr`"),
        ("format_client_addr", "formats its arguments; the resolved address is `serve_client_addr`"),
        ("resolve_enum", "an enum value; one that is not a token is withheld as bad config (`config_enum::bad_values`)"),
        ("resolve_enum_token", "an enum value; one that is not a token is withheld as bad config (`config_enum::bad_values`)"),
        ("enum_bad_values", "bad enum values, withheld as bad config through `config_enum::bad_values`"),
        ("role_profile", "a profile name"),
        ("as_str", "a tier's name (env, config, default)"),
        ("describe", "where a client address came from (a tier, or the daemon's pid), never the address"),
        ("set_config_for_test", "a test hook that installs a config"),
        ("set_enum_for_test", "a test hook that installs one enum value"),
    ];

    /// `src` without its `#[cfg(test)] mod` blocks, wherever they sit, so
    /// production code after a test module is still scanned.
    fn production_of(src: &str) -> String {
        const MARK: &str = "\n#[cfg(test)]\nmod ";
        let mut out = String::new();
        let mut rest = src;
        while let Some(at) = rest.find(MARK) {
            out.push_str(&rest[..at]);
            let after = &rest[at + MARK.len()..];
            // `mod name;` (a file module) ends at its semicolon; an inline one
            // at the brace that closes its body.
            let end = match (after.find('{'), after.find(';')) {
                (Some(open), semi) if semi.is_none_or(|s| open < s) => {
                    let mut depth = 0usize;
                    after[open..].char_indices().find_map(|(i, c)| {
                        depth = if c == '{' { depth + 1 } else if c == '}' { depth - 1 } else { depth };
                        (c == '}' && depth == 0).then_some(open + i + 1)
                    })
                }
                (_, semi) => semi.map(|s| s + 1),
            };
            rest = &after[end.unwrap_or(after.len())..];
        }
        out.push_str(rest);
        out
    }

    /// `pub` or any `pub(...)`, ahead of `const`, `async`, `unsafe` or `extern "..."`.
    fn is_public(before: &str) -> bool {
        const QUALIFIERS: &[&str] = &["const", "async", "unsafe", "extern"];
        let mut b = before.trim_end();
        loop {
            let word_start = b.rfind(' ').map_or(0, |i| i + 1);
            let word = &b[word_start..];
            let abi = word.starts_with('"') && b[..word_start].trim_end().ends_with("extern");
            if !(QUALIFIERS.contains(&word) || abi) {
                break;
            }
            b = b[..word_start].trim_end();
        }
        if b == "pub" || b.ends_with(" pub") {
            return true;
        }
        // `pub(crate)`, `pub(super)`, `pub(in a::b)`: the last `pub(` whose
        // parentheses close exactly at the end.
        b.rfind("pub(").is_some_and(|i| {
            let tail = &b[i..];
            (i == 0 || b[..i].ends_with(' ')) && tail.ends_with(')') && tail.matches('(').count() == tail.matches(')').count()
        })
    }

    /// Every public `static` or `const` item in `production` (whitespace
    /// collapsed), as `(NAME, TYPE, false)`.
    fn items_in(production: &str) -> Vec<(String, String, bool)> {
        let mut out = Vec::new();
        for kw in [" static ", " const "] {
            for (at, _) in production.match_indices(kw) {
                if !is_public(&production[..at]) {
                    continue;
                }
                let rest = production[at + kw.len()..].trim_start_matches("mut ");
                let Some((name, ty)) = rest.split_once(':') else { continue };
                if name.contains(['(', ' ']) {
                    continue; // `const fn`, handled as a function
                }
                let ty = ty.split(['=', ';']).next().unwrap_or("").trim().to_string();
                out.push((name.trim().to_string(), ty, false));
            }
        }
        out
    }

    /// Every public item in production that hands out a value, as `(NAME, TYPE, TAKES_ARGUMENTS)`.
    fn accessors_in(src: &str) -> Vec<(String, String, bool)> {
        let production: String = production_of(src).split_whitespace().collect::<Vec<_>>().join(" ");
        // The index just past the bracket that closes the one at `open`.
        let close = |s: &str, open: usize, (o, c): (char, char)| -> Option<usize> {
            let mut depth = 0usize;
            for (i, ch) in s[open..].char_indices() {
                if ch == o {
                    depth += 1;
                } else if ch == c && !(c == '>' && s[..open + i].ends_with('-')) {
                    depth -= 1;
                    if depth == 0 {
                        return Some(open + i + 1);
                    }
                }
            }
            None
        };
        let mut out = Vec::new();
        for (at, _) in production.match_indices(" fn ") {
            let before = &production[..at];
            if !is_public(before) {
                continue;
            }
            let rest = &production[at + 4..];
            let name_end = rest.find(['<', '(']).unwrap_or(rest.len());
            let name = rest[..name_end].trim().to_string();
            let mut i = name_end;
            if rest[i..].starts_with('<') {
                let Some(end) = close(rest, i, ('<', '>')) else { continue };
                i = end;
            }
            let Some(open) = rest[i..].find('(').map(|o| i + o) else { continue };
            let Some(end) = close(rest, open, ('(', ')')) else { continue };
            let takes_args = !rest[open + 1..end - 1].trim().trim_end_matches(',').trim().is_empty();
            let Some(ty) = rest[end..].trim_start().strip_prefix("->") else { continue };
            let ty = ty.split(['{', ';']).next().unwrap_or("").split(" where ").next().unwrap_or("").trim().to_string();
            out.push((name, ty, takes_args));
        }
        out.extend(items_in(&production));
        out.sort();
        out.dedup();
        out
    }

    /// Whether a return type can carry text: anything but numbers, booleans,
    /// a tier and the wrappers around them.
    fn can_hold_text(ty: &str) -> bool {
        const SCALARS: &[&str] = &["bool", "u8", "u16", "u32", "u64", "usize", "f64", "Source", "Option"];
        ty.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|t| !t.is_empty()).any(|t| !SCALARS.contains(&t))
    }

    /// The accessors that could name a location and are neither read nor excused; a `_with_source` is covered by its
    /// plain sibling when one exists.
    fn unclassified(found: &[(String, String, bool)], read: &[&str], excused: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        for (name, ty, takes_args) in found {
            if !can_hold_text(ty) {
                continue;
            }
            if let Some(base) = name.strip_suffix("_with_source") {
                if !found.iter().any(|(f, _, _)| f == base) && !excused.contains(&name.as_str()) {
                    out.push(format!("{name} -> {ty} (a `_with_source` with no `{base}` beside it)"));
                }
                continue;
            }
            let (listed, is_excused) = (read.contains(&name.as_str()), excused.contains(&name.as_str()));
            if listed == is_excused || (*takes_args && !is_excused) {
                out.push(format!("{name} -> {ty}{}", if *takes_args { " (takes arguments)" } else { "" }));
            }
        }
        out
    }

    /// Every public accessor whose value could be text is read by [`resolved_locations`] or excused in `NOT_LOCATIONS`.
    #[test]
    fn every_accessor_that_can_name_a_location_is_read() {
        let found = accessors_in(include_str!("config_access.rs"));
        assert!(found.len() > 80, "the scan found the accessors: {found:?}");
        let read: Vec<&str> = LOCATION_ACCESSORS.iter().map(|(n, _)| *n).collect();
        let excused: Vec<&str> = NOT_LOCATIONS.iter().map(|(n, _)| *n).collect();
        let unclassified = unclassified(&found, &read, &excused);
        assert!(
            unclassified.is_empty(),
            "classify each accessor: add it to LOCATION_ACCESSORS (it names an address, a path or a URL a \
             remote console viewer must not read), or to NOT_LOCATIONS with the reason it does not: \
             {unclassified:?}"
        );
        for (n, _) in NOT_LOCATIONS {
            assert!(found.iter().any(|(f, _, _)| f == n), "NOT_LOCATIONS names `{n}`, which is not an accessor here");
        }
        // The scan sees what the guard must: a path-returning accessor, an
        // env-only one, and a signature spanning lines.
        for must in ["host_source_script", "findings_dir", "identity_path_override", "fleet_identity_provider"] {
            assert!(found.iter().any(|(f, _, _)| f == must), "the scan missed `{must}`");
        }
        assert!(!can_hold_text("(Option<u32>, Source)") && can_hold_text("Option<std::path::PathBuf>"));
    }

    /// The accessor shapes the scan must not miss: `pub(crate)`, one taking an argument, a `_with_source` with no sibling.
    #[test]
    fn the_scan_catches_every_shape_of_accessor() {
        for (src, name) in [
            ("pub(crate) fn hidden_dir() -> std::path::PathBuf {\n    x()\n}\n", "hidden_dir"),
            ("pub fn endpoint_for(name: &str) -> Option<String> {\n    x()\n}\n", "endpoint_for"),
            ("pub fn templated<T: Into<String>>(\n    t: T,\n) -> String {\n    x()\n}\n", "templated"),
            ("pub(super) fn method_url(&self) -> String {\n    x()\n}\n", "method_url"),
            ("pub fn orphan_with_source() -> (String, Source) {\n    x()\n}\n", "orphan_with_source"),
            // Qualifiers, a scoped visibility, and items that are not functions.
            ("pub const fn const_dir() -> &'static str {\n    \"/x\"\n}\n", "const_dir"),
            ("pub async fn async_url() -> String {\n    x()\n}\n", "async_url"),
            ("pub unsafe fn raw_path() -> String {\n    x()\n}\n", "raw_path"),
            ("pub(in crate::config_access) fn scoped_dir() -> String {\n    x()\n}\n", "scoped_dir"),
            ("pub static STATIC_DIR: &str = \"/x\";\n", "STATIC_DIR"),
            ("pub const CONST_URL: &str = \"http://x\";\n", "CONST_URL"),
            // Production code after a test module is still production code.
            ("pub fn early_dir() -> String {\n}\n\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n\npub fn late_dir() -> String {\n}\n", "late_dir"),
        ] {
            let found = accessors_in(src);
            let got = unclassified(&found, &[], &[]);
            assert!(got.iter().any(|u| u.starts_with(&format!("{name} "))), "{name} is unclassified in {src:?}: {got:?}");
        }
        // A `_with_source` beside its plain accessor is covered by it.
        let paired = "pub fn a_dir() -> String {\n}\npub fn a_dir_with_source() -> (String, Source) {\n}\n";
        assert_eq!(unclassified(&accessors_in(paired), &["a_dir"], &[]), Vec::<String>::new());
    }

    /// Each entry reads its own accessor, so an env-only setting is resolved too.
    #[test]
    #[serial_test::serial]
    fn an_env_only_location_is_resolved() {
        let keys = ["DARKMUX_HOST_SOURCE_SCRIPT", "DARKMUX_FINDINGS_DIR", "DARKMUX_IDENTITY_PATH"];
        let saved: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        std::env::set_var("DARKMUX_HOST_SOURCE_SCRIPT", "/opt/fake-host-script.json");
        std::env::set_var("DARKMUX_FINDINGS_DIR", "/opt/fake-findings");
        std::env::set_var("DARKMUX_IDENTITY_PATH", "/opt/fake-identity.md");
        let all = resolved_locations();
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        for want in ["/opt/fake-host-script.json", "/opt/fake-findings", "/opt/fake-identity.md"] {
            assert!(all.iter().any(|l| l == want), "{want} in {all:?}");
        }
    }
}


#[cfg(test)]
mod sandbox_setting {
    use super::*;
    use darkmux_platform::{DefaultSandbox, FakePlatform};

    /// Why: #3112.
    #[test]
    fn the_default_sandbox_is_the_platforms_answer() {
        let on = |d| sandbox_default_on(&FakePlatform { default_sandbox: d, ..FakePlatform::default() });
        assert_eq!(on(DefaultSandbox::Seatbelt), "seatbelt");
        assert_eq!(on(DefaultSandbox::Docker), "docker");
    }

    /// Why: #3112.
    #[test]
    fn a_release_build_takes_the_platforms_default_and_a_test_build_pins_docker() {
        let mac = FakePlatform { default_sandbox: DefaultSandbox::Seatbelt, ..FakePlatform::default() };
        assert_eq!(sandbox_default_for(false, &mac), "seatbelt");
        assert_eq!(sandbox_default_for(true, &mac), "docker");
        let linux = FakePlatform { default_sandbox: DefaultSandbox::Docker, ..FakePlatform::default() };
        assert_eq!(sandbox_default_for(false, &linux), "docker");
    }

    #[test]
    fn the_sandbox_resolves_env_over_config_over_the_default() {
        let s = crate::config_enum::setting("runtime.sandbox").unwrap();
        let cfg: crate::config::DarkmuxConfig =
            serde_json::from_value(serde_json::json!({"runtime": {"sandbox": "seatbelt"}})).unwrap();
        let none = |_: &str| None;
        let env_docker = |v: &str| (v == "DARKMUX_SANDBOX").then(|| "docker".to_string());
        assert_eq!(crate::config_enum::resolve_in(s, &cfg, none), Ok(("seatbelt", Source::Config)));
        assert_eq!(crate::config_enum::resolve_in(s, &cfg, env_docker), Ok(("docker", Source::Env)));
        assert_eq!(
            crate::config_enum::resolve_in(s, &crate::config::DarkmuxConfig::default(), none),
            Ok(("docker", Source::BuiltIn))
        );
        assert_eq!(sandbox_with_source().map(|(v, _)| v), Ok(crate::config::SandboxKind::Docker));
    }
}

#[cfg(test)]
mod detection_policy_regression {
    use crate::config::DarkmuxConfig;

    /// (#2846) A typo in one value must not discard the whole config (`load_from` ends in `unwrap_or_default()`);
    /// asserted on fields far from the typo.
    #[test]
    fn a_typod_policy_value_does_not_discard_the_rest_of_the_config() {
        for bad in ["obserev", "Observe", "", "true", "0"] {
            let raw = format!(
                r#"{{"machine_id":"laptop",
                     "runtime":{{"max_turns":42,
                       "detection":{{"degeneracy":{{"policy":"{bad}"}}}}}}}}"#
            );
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            std::fs::write(&path, &raw).unwrap();
            let cfg = DarkmuxConfig::load_from(&path);
            assert_eq!(
                cfg.machine_id.as_deref(),
                Some("laptop"),
                "a bad policy value `{bad}` discarded machine_id — the whole \
                 config was dropped by unwrap_or_default()"
            );
            assert_eq!(
                cfg.runtime.as_ref().and_then(|r| r.max_turns),
                Some(42),
                "a bad policy value `{bad}` discarded an unrelated runtime field"
            );
        }
    }

    /// A good value still round-trips, so the test above cannot pass by the parse being removed.
    #[test]
    fn a_valid_policy_value_is_preserved() {
        let raw = r#"{"machine_id":"laptop",
            "runtime":{"detection":{"degeneracy":{"policy":"record"}}}}"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, raw).unwrap();
        let cfg = DarkmuxConfig::load_from(&path);
        assert_eq!(
            cfg.runtime
                .as_ref()
                .and_then(|r| r.detection.as_ref())
                .and_then(|d| d.degeneracy.as_ref())
                .and_then(|g| g.policy.as_deref()),
            Some("record")
        );
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_str_skips_empty_and_unset() {
        assert!(env_str("DARKMUX_DEFINITELY_UNSET_XYZ").is_none());
    }

    #[serial_test::serial]
    #[test]
    fn audit_env_dir_forces_enabled_and_overrides() {
        // (#875) The env tier of the audit accessors.
        let k = "DARKMUX_AUDIT_DIR";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "/tmp/dm-audit-test"); }
        assert!(audit_enabled(), "env DARKMUX_AUDIT_DIR presence enables audit");
        assert_eq!(
            audit_dir_override(),
            Some(std::path::PathBuf::from("/tmp/dm-audit-test")),
            "env value wins the audit-dir override tier"
        );
        unsafe { std::env::set_var(k, "   "); }
        assert_ne!(
            audit_dir_override(),
            Some(std::path::PathBuf::from("   ")),
            "blank env must not become the audit dir"
        );
        match prev {
            Some(v) => unsafe { std::env::set_var(k, v) },
            None => unsafe { std::env::remove_var(k) },
        }
    }

    #[serial_test::serial]
    #[test]
    fn env_str_trims_value() {
        let k = "DARKMUX_TEST_ENV_TRIM";
        unsafe { std::env::set_var(k, "  /padded/path  "); }
        assert_eq!(env_str(k).as_deref(), Some("/padded/path"), "surrounding whitespace trimmed");
        unsafe { std::env::set_var(k, "   "); }
        assert_eq!(env_str(k), None, "whitespace-only → None");
        unsafe { std::env::remove_var(k); }
    }

    #[serial_test::serial]
    #[test]
    fn fleet_mode_env_overrides_and_defaults_standalone() {
        use crate::config::FleetMode;
        let k = "DARKMUX_FLEET_MODE";
        unsafe { std::env::remove_var(k); }
        assert_eq!(fleet_mode_with_source(), Ok((FleetMode::Standalone, Source::BuiltIn)));
        unsafe { std::env::set_var(k, "HUB"); }
        assert_eq!(fleet_mode_with_source(), Ok((FleetMode::Hub, Source::Env)));
        // (#2947) An unrecognized token is an error, never `standalone`.
        unsafe { std::env::set_var(k, "hubb"); }
        let err = fleet_mode().unwrap_err();
        assert_eq!(err.raw, "hubb");
        assert_eq!(err.set_in, crate::config_enum::SetIn::Env("DARKMUX_FLEET_MODE"));
        unsafe { std::env::remove_var(k); }
    }

    /// A bad `fleet.mode` is stated as `unknown`, never as a mode the operator did not write.
    #[serial_test::serial]
    #[test]
    fn declared_fleet_mode_states_the_value_and_unknown_for_a_bad_one() {
        use crate::config::DeclaredFleetMode;
        let k = "DARKMUX_FLEET_MODE";
        unsafe { std::env::remove_var(k); }
        assert_eq!(declared_fleet_mode(), DeclaredFleetMode::Standalone);
        for (set, want) in [("hub", DeclaredFleetMode::Hub), ("PEER", DeclaredFleetMode::Peer), ("hubb", DeclaredFleetMode::Unknown)] {
            unsafe { std::env::set_var(k, set); }
            assert_eq!(declared_fleet_mode(), want, "{set}");
        }
        unsafe { std::env::remove_var(k); }
    }

    #[serial_test::serial]
    #[test]
    fn pick_string_precedence() {
        let k = "DARKMUX_TEST_PICK_STRING";
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_string(k, None, Some("d")), Some("d".to_string()));
        assert_eq!(pick_string(k, Some("c"), Some("d")), Some("c".to_string()));
        unsafe { std::env::set_var(k, "e"); }
        assert_eq!(pick_string(k, Some("c"), Some("d")), Some("e".to_string()));
        unsafe { std::env::set_var(k, "   "); }
        assert_eq!(pick_string(k, Some("c"), Some("d")), Some("c".to_string()));
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_string(k, Some("   "), Some("d")), Some("d".to_string()));
        assert_eq!(pick_string(k, Some(""), None), None);
        assert_eq!(pick_string(k, None, None), None);
    }

    // Why: #2149.
    #[serial_test::serial]
    #[test]
    fn pick_string_with_source_names_the_winning_tier() {
        let k = "DARKMUX_TEST_PICK_STRING_SOURCE";
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_string_with_source(k, None, Some("d")), (Some("d".to_string()), Source::BuiltIn));
        assert_eq!(pick_string_with_source(k, Some("c"), Some("d")), (Some("c".to_string()), Source::Config));
        unsafe { std::env::set_var(k, "e"); }
        assert_eq!(pick_string_with_source(k, Some("c"), Some("d")), (Some("e".to_string()), Source::Env));
        unsafe { std::env::set_var(k, "   "); }
        assert_eq!(pick_string_with_source(k, Some("c"), Some("d")), (Some("c".to_string()), Source::Config));
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_string_with_source(k, None, None), (None, Source::BuiltIn));
    }

    // (#2533) A relative `lms_bin` is anchored to the resolving cwd once, so spawns and doctor see the same file.
    #[test]
    fn a_relative_lms_bin_is_anchored_to_the_resolving_cwd() {
        let cwd = std::path::Path::new("/work/tree");
        assert_eq!(anchor_program_path("./bin/lms".into(), Some(cwd)), "/work/tree/./bin/lms");
        assert_eq!(anchor_program_path("bin/lms".into(), Some(cwd)), "/work/tree/bin/lms");
        assert_eq!(anchor_program_path("/opt/lms".into(), Some(cwd)), "/opt/lms");
        assert_eq!(anchor_program_path("lms".into(), Some(cwd)), "lms");
        // (#3726) `~` is the home directory, as in every `dirs.*` value.
        let home = dirs::home_dir().expect("home dir");
        for cwd in [Some(cwd), None] {
            assert_eq!(anchor_program_path("~/.lmstudio/bin/lms".into(), cwd), home.join(".lmstudio/bin/lms").to_string_lossy());
        }
        // No readable cwd: the value passes through rather than being invented.
        assert_eq!(anchor_program_path("./bin/lms".into(), None), "./bin/lms");
    }

    // Why: #3266.
    #[test]
    fn the_default_lms_falls_back_to_lm_studios_install_when_not_on_path() {
        let home = tempfile::tempdir().unwrap();
        let on_path = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let installed = home.path().join(".lmstudio/bin/lms");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        std::fs::write(on_path.path().join("lms"), "").unwrap();
        let path = |d: &std::path::Path| std::ffi::OsString::from(d.as_os_str());

        assert_eq!(default_lms_bin(Some(&path(empty.path())), Some(home.path())), installed.to_string_lossy());
        assert_eq!(default_lms_bin(None, Some(home.path())), installed.to_string_lossy());
        assert_eq!(default_lms_bin(Some(&path(on_path.path())), Some(home.path())), "lms");
        assert_eq!(default_lms_bin(Some(&path(empty.path())), Some(empty.path())), "lms");
        assert_eq!(default_lms_bin(None, None), "lms");
    }

    // (#3266) `init` writes `"lms_bin": "lms"`, so a configured bare name still gets the fallback.
    #[test]
    #[serial_test::serial]
    fn a_bare_lms_from_any_tier_is_looked_up_and_a_path_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let installed = home.path().join(".lmstudio/bin/lms");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        let saved: Vec<_> = ["DARKMUX_LMS_BIN", "PATH", "HOME"].iter().map(|k| (*k, std::env::var_os(k))).collect();
        unsafe {
            std::env::set_var("PATH", empty.path());
            std::env::set_var("HOME", home.path());
            std::env::set_var("DARKMUX_LMS_BIN", "lms");
        }
        let bare = lms_bin_with_source();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/opt/lms") };
        let given = lms_bin_with_source();
        for (k, v) in saved {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(bare, (installed.to_string_lossy().into_owned(), Source::Env));
        assert_eq!(given, ("/opt/lms".to_string(), Source::Env));
    }

    // Why: #3706.
    #[test]
    fn the_default_rec_falls_back_to_recs_install_when_not_on_path() {
        let home = tempfile::tempdir().unwrap();
        let on_path = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let installed = home.path().join(".local/bin/rec");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        std::fs::write(on_path.path().join("rec"), "").unwrap();
        let path = |d: &std::path::Path| std::ffi::OsString::from(d.as_os_str());

        assert_eq!(default_flint_bin(Some(&path(empty.path())), Some(home.path())), installed.to_string_lossy());
        assert_eq!(default_flint_bin(None, Some(home.path())), installed.to_string_lossy());
        assert_eq!(default_flint_bin(Some(&path(on_path.path())), Some(home.path())), "rec");
        assert_eq!(default_flint_bin(Some(&path(empty.path())), Some(empty.path())), "rec");
        assert_eq!(default_flint_bin(None, None), "rec");
    }

    // Why: #3706.
    #[test]
    #[serial_test::serial]
    fn a_bare_rec_from_any_tier_is_looked_up_and_a_path_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let installed = home.path().join(".local/bin/rec");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        let saved: Vec<_> = ["DARKMUX_FLINT_BIN", "PATH", "HOME"].iter().map(|k| (*k, std::env::var_os(k))).collect();
        unsafe {
            std::env::set_var("PATH", empty.path());
            std::env::set_var("HOME", home.path());
            std::env::remove_var("DARKMUX_FLINT_BIN");
        }
        let built_in = flint_bin_with_source();
        unsafe { std::env::set_var("DARKMUX_FLINT_BIN", "rec") };
        let bare = flint_bin_with_source();
        unsafe { std::env::set_var("DARKMUX_FLINT_BIN", "/opt/rec") };
        let given = flint_bin_with_source();
        for (k, v) in saved {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(built_in, (installed.to_string_lossy().into_owned(), Source::BuiltIn));
        assert_eq!(bare, (installed.to_string_lossy().into_owned(), Source::Env));
        assert_eq!(given, ("/opt/rec".to_string(), Source::Env));
    }

    // Why: #3706.
    #[cfg(feature = "test-support")]
    #[test]
    #[serial_test::serial]
    fn a_bare_rec_in_config_is_looked_up() {
        let home = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let installed = home.path().join(".local/bin/rec");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        let saved: Vec<_> = ["DARKMUX_FLINT_BIN", "PATH", "HOME"].iter().map(|k| (*k, std::env::var_os(k))).collect();
        unsafe {
            std::env::set_var("PATH", empty.path());
            std::env::set_var("HOME", home.path());
            std::env::remove_var("DARKMUX_FLINT_BIN");
        }
        let cfg: DarkmuxConfig = serde_json::from_value(serde_json::json!({"engines": {"flint": {"bin": "rec"}}})).unwrap();
        let got = {
            let _guard = set_config_for_test(cfg);
            flint_bin_with_source()
        };
        for (k, v) in saved {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(got, (installed.to_string_lossy().into_owned(), Source::Config));
    }

    // (#2498) `pick_string` and `pick_string_with_source` are two implementations of one ladder; this walks all 18
    // cells of env x cfg x default to keep them agreeing.
    #[serial_test::serial]
    #[test]
    fn pick_string_and_pick_string_with_source_agree() {
        let k = "DARKMUX_TEST_PICK_STRING_AGREE";
        for env in [None, Some("   "), Some("e")] {
            unsafe {
                match env {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            for cfg in [None, Some("   "), Some("c")] {
                for default in [None, Some("d")] {
                    assert_eq!(
                        pick_string(k, cfg, default),
                        pick_string_with_source(k, cfg, default).0,
                        "ladders diverged at env={env:?} cfg={cfg:?} default={default:?}"
                    );
                }
            }
        }
        unsafe { std::env::remove_var(k); }
    }

    #[serial_test::serial]
    #[test]
    fn pick_parsed_precedence_and_unparseable() {
        let k = "DARKMUX_TEST_PICK_PARSED";
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_parsed::<u64>(k, None, Some(600)), Some(600));
        assert_eq!(pick_parsed::<u64>(k, Some(120), Some(600)), Some(120)); // cfg beats default
        unsafe { std::env::set_var(k, "90"); }
        assert_eq!(pick_parsed::<u64>(k, Some(120), Some(600)), Some(90));  // env beats cfg
        unsafe { std::env::set_var(k, "not-a-number"); }
        assert_eq!(pick_parsed::<u64>(k, Some(120), Some(600)), Some(120)); // unparseable env → cfg
        unsafe { std::env::remove_var(k); }
    }

    // Why: #2165.
    #[serial_test::serial]
    #[test]
    fn pick_parsed_with_source_names_the_winning_tier() {
        let k = "DARKMUX_TEST_PICK_PARSED_SOURCE";
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_parsed_with_source::<u64>(k, None, Some(600)), (Some(600), Source::BuiltIn));
        assert_eq!(pick_parsed_with_source::<u64>(k, Some(120), Some(600)), (Some(120), Source::Config));
        unsafe { std::env::set_var(k, "90"); }
        assert_eq!(pick_parsed_with_source::<u64>(k, Some(120), Some(600)), (Some(90), Source::Env));
        unsafe { std::env::set_var(k, "not-a-number"); }
        assert_eq!(pick_parsed_with_source::<u64>(k, Some(120), Some(600)), (Some(120), Source::Config));
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_parsed_with_source::<u64>(k, None, None), (None, Source::BuiltIn));
    }

    #[test]
    fn source_as_str_matches_the_spec_strings() {
        assert_eq!(Source::BuiltIn.as_str(), "built-in");
        assert_eq!(Source::Config.as_str(), "config");
        assert_eq!(Source::Env.as_str(), "env");
    }

    // (#2498) The seam's own self-test, test-support only; doctor's `check_lms_binary_resolves_from_config_tier_and_names_it`
    // is the always-run proof.
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn set_config_for_test_redirects_the_config_tier() {
        let k = "DARKMUX_LMS_BIN";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };

        assert_eq!(lms_bin_with_source(), ("lms".to_string(), Source::BuiltIn));

        {
            let cfg = DarkmuxConfig { lms_bin: Some("/opt/custom/lms".to_string()), ..Default::default() };
            let _guard = set_config_for_test(cfg);
            assert_eq!(
                lms_bin_with_source(),
                ("/opt/custom/lms".to_string(), Source::Config),
                "an accessor must see the config the guard installed"
            );
        }
        // Guard dropped: back to the empty default, so the seam cannot leak into the next test.
        assert_eq!(
            lms_bin_with_source(),
            ("lms".to_string(), Source::BuiltIn),
            "dropping the guard must restore EMPTY_CONFIG"
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // (#2498) An inner guard's drop restores the outer override, not the empty config.
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn nested_guards_restore_the_enclosing_override_not_the_empty_config() {
        let k = "DARKMUX_LMS_BIN";
        let prev_env = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };

        let outer = DarkmuxConfig { lms_bin: Some("OUTER".to_string()), ..Default::default() };
        let _outer_guard = set_config_for_test(outer);
        assert_eq!(config().lms_bin.as_deref(), Some("OUTER"));

        {
            let inner = DarkmuxConfig { lms_bin: Some("INNER".to_string()), ..Default::default() };
            let _inner_guard = set_config_for_test(inner);
            assert_eq!(
                config().lms_bin.as_deref(),
                Some("INNER"),
                "the inner guard must win while it is alive"
            );
        }

        assert_eq!(
            config().lms_bin.as_deref(),
            Some("OUTER"),
            "dropping the INNER guard must restore the enclosing override, \
             not clear the tier to EMPTY_CONFIG"
        );

        drop(_outer_guard);
        assert_eq!(
            config().lms_bin.as_deref(),
            None,
            "dropping the outermost guard restores the #811 empty config"
        );

        unsafe {
            match prev_env {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // (#2498) A second thread installing an override while one is live panics instead of sharing the tier.
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn a_second_thread_installing_an_override_panics_instead_of_sharing() {
        let outer = DarkmuxConfig { lms_bin: Some("OUTER".to_string()), ..Default::default() };
        let _outer_guard = set_config_for_test(outer);

        // The spawned thread's panic is expected; silence the hook meanwhile.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let joined = std::thread::spawn(|| {
            let other = DarkmuxConfig { lms_bin: Some("OTHER".to_string()), ..Default::default() };
            let _g = set_config_for_test(other);
        })
        .join();
        std::panic::set_hook(prev_hook);

        assert!(
            joined.is_err(),
            "a second THREAD installing an override must panic, not quietly \
             take over the process-global config tier"
        );
        assert_eq!(
            config().lms_bin.as_deref(),
            Some("OUTER"),
            "and this thread's override must survive the refused install"
        );
    }

    // (#2498) The tripwire: never opts in and asserts the whole config is the default. The `zz_` prefix runs it after
    // the seam's writers (libtest starts tests name-sorted); the writer-side panic is the guarantee.
    #[serial_test::serial]
    #[test]
    fn zz_config_tier_is_empty_for_a_test_that_never_opts_in() {
        let observed = serde_json::to_value(config()).expect("config serializes");
        let empty = serde_json::to_value(DarkmuxConfig::default()).expect("default serializes");
        assert_eq!(
            observed, empty,
            "a test that never called set_config_for_test must see the #811 \
             EMPTY config — a non-empty document here means either the \
             production config file leaked into a test build, or another \
             test's override is still installed"
        );
    }

    // Representative `_with_source` accessors honor the env layer live. Why: #2165.
    #[serial_test::serial]
    #[test]
    fn inactivity_timeout_seconds_with_source_env_overrides_then_built_in() {
        let k = "DARKMUX_INACTIVITY_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }
        assert_eq!(
            inactivity_timeout_seconds_with_source(),
            (600, Source::BuiltIn),
            "no env, empty test config → the built-in default, tagged built-in"
        );
        unsafe { std::env::set_var(k, "120"); }
        assert_eq!(
            inactivity_timeout_seconds_with_source(),
            (120, Source::Env),
            "env override wins the value AND the source"
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[test]
    fn the_shared_call_cap_is_the_runtimes_own_constant() {
        let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../runtime/src/loop_runner.rs")).unwrap();
        let declared = source.lines().find_map(|l| l.strip_prefix("const MAX_TOKENS_PER_CALL: u32 = ")?.strip_suffix(';'));
        let declared: u32 = declared.expect("the runtime declares MAX_TOKENS_PER_CALL").replace('_', "").parse().unwrap();
        assert_eq!(DEFAULT_MAX_TOKENS_PER_CALL, declared, "the runtime crate cannot import it: #3991");
    }

    #[serial_test::serial]
    #[test]
    fn max_tokens_per_call_with_source_env_overrides_then_built_in() {
        let k = "DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }
        assert_eq!(
            max_tokens_per_call_with_source(),
            (None, Source::BuiltIn),
            "unset everywhere → None, tagged built-in (the runtime's own literal default)"
        );
        unsafe { std::env::set_var(k, "4000"); }
        assert_eq!(max_tokens_per_call_with_source(), (Some(4000), Source::Env));
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn generation_checkpoint_interval_tokens_with_source_env_overrides_then_built_in() {
        let k = "DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }
        assert_eq!(
            generation_checkpoint_interval_tokens_with_source(),
            (None, Source::BuiltIn),
            "unset everywhere → None, tagged built-in (the runtime's own literal default, 4000)"
        );
        unsafe { std::env::set_var(k, "2500"); }
        assert_eq!(generation_checkpoint_interval_tokens_with_source(), (Some(2500), Source::Env));
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn feedback_injection_with_source_env_overrides_then_built_in() {
        let k = "DARKMUX_FEEDBACK_INJECTION";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }
        assert_eq!(feedback_injection_with_source(), (true, Source::BuiltIn));
        unsafe { std::env::set_var(k, "0"); }
        assert_eq!(feedback_injection_with_source(), (false, Source::Env));
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn redis_stream_env_override_wins_live() {
        let prev = std::env::var("DARKMUX_REDIS_STREAM").ok();
        unsafe { std::env::set_var("DARKMUX_REDIS_STREAM", "darkmux:test-override"); }
        assert_eq!(redis_stream(), "darkmux:test-override");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_REDIS_STREAM", v),
                None => std::env::remove_var("DARKMUX_REDIS_STREAM"),
            }
        }
    }

    // Why: #1276.
    #[serial_test::serial]
    #[test]
    fn model_load_timeout_env_overrides_then_default() {
        let k = "DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(model_load_timeout_seconds(), 600);
        unsafe { std::env::set_var(k, "45") };
        assert_eq!(model_load_timeout_seconds(), 45, "env wins live");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(model_load_timeout_seconds(), 600);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #2361.
    #[serial_test::serial]
    #[test]
    fn step_command_timeout_env_overrides_then_default() {
        let k = "DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(step_command_timeout_seconds(), 600);
        unsafe { std::env::set_var(k, "2") };
        assert_eq!(step_command_timeout_seconds(), 2, "env wins live");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(step_command_timeout_seconds(), 600);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // (#2678) Defaults to unbounded, never a new limit on an existing mission.
    #[serial_test::serial]
    #[test]
    fn mission_wall_clock_timeout_env_overrides_then_unbounded_default() {
        let k = "DARKMUX_MISSION_WALL_CLOCK_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(mission_wall_clock_timeout_seconds(), 0, "no env + no config = unbounded");
        unsafe { std::env::set_var(k, "3600") };
        assert_eq!(mission_wall_clock_timeout_seconds(), 3600, "env wins live");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(mission_wall_clock_timeout_seconds(), 0, "an unparseable env value falls through to unbounded");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #2394.
    #[serial_test::serial]
    #[test]
    fn dispatch_free_concurrency_env_overrides_then_default() {
        let k = "DARKMUX_DISPATCH_FREE_CONCURRENCY";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(dispatch_free_concurrency(), 8);
        unsafe { std::env::set_var(k, "3") };
        assert_eq!(dispatch_free_concurrency(), 3, "env wins live");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(dispatch_free_concurrency(), 8, "an unparseable env value falls through, never panics");
        // A `0` is clamped, never honored.
        unsafe { std::env::set_var(k, "0") };
        assert_eq!(dispatch_free_concurrency(), 1, "0 is clamped to 1, not taken literally");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // (#2772) The default is the caller's `declared_parallel`, not a literal.
    #[serial_test::serial]
    #[test]
    fn local_dispatch_concurrency_defaults_to_the_declared_parallel_argument() {
        let k = "DARKMUX_LOCAL_DISPATCH_CONCURRENCY";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(local_dispatch_concurrency(1), 1, "PARALLEL: 1 stays 1");
        assert_eq!(local_dispatch_concurrency(4), 4, "a different declared value passes straight through");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn local_dispatch_concurrency_env_overrides_the_declared_value() {
        let k = "DARKMUX_LOCAL_DISPATCH_CONCURRENCY";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "3") };
        assert_eq!(local_dispatch_concurrency(1), 3, "env wins live, even over a resident declaring 1");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(
            local_dispatch_concurrency(1),
            1,
            "an unparseable env value falls through to the declared default, never panics"
        );
        // An unknown (`0`) declaration clamps to 1, never unbounded (#2772).
        unsafe { std::env::remove_var(k) };
        assert_eq!(local_dispatch_concurrency(0), 1, "an unknown (0) declared parallel clamps to 1, never 0");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #2094.
    #[serial_test::serial]
    #[test]
    fn turn_delay_ms_env_overrides_then_default() {
        let k = "DARKMUX_TURN_DELAY_MS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(turn_delay_ms(), 0);
        unsafe { std::env::set_var(k, "3000") };
        assert_eq!(turn_delay_ms(), 3000, "env wins live");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(turn_delay_ms(), 0);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #3112.
    #[serial_test::serial]
    #[test]
    fn sandbox_memory_env_then_config_then_4g_and_a_bad_value_is_refused() {
        let k = SANDBOX_MEMORY_ENV;
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(sandbox_memory_with_source(), ("4g".to_string(), Source::BuiltIn), "the default");
        assert!(sandbox_memory_problem().is_none());
        let with = |memory: &str| DarkmuxConfig {
            sandbox: Some(crate::config::SandboxConfig { memory: Some(memory.into()), ..Default::default() }),
            ..Default::default()
        };
        let guard = set_config_for_test(with("16g"));
        assert_eq!(sandbox_memory_with_source(), ("16g".to_string(), Source::Config));
        unsafe { std::env::set_var(k, "32g") };
        assert_eq!(sandbox_memory_with_source(), ("32g".to_string(), Source::Env), "env wins live");
        unsafe { std::env::set_var(k, "lots") };
        let env_bad = sandbox_memory_problem().expect("`lots` is refused").to_string();
        assert!(env_bad.contains("DARKMUX_SANDBOX_MEMORY") && env_bad.contains("`lots` is not a size"), "{env_bad}");
        unsafe { std::env::remove_var(k) };
        drop(guard);
        for bad in ["0", "-1g", "lots", "262145g"] {
            let _guard = set_config_for_test(with(bad));
            let problem = sandbox_memory_problem().unwrap_or_else(|| panic!("{bad} was accepted")).to_string();
            assert!(problem.contains("config.json key `sandbox.memory`"), "{problem}");
            assert!(problem.contains("a whole number followed by k, m or g"), "the accepted form is named: {problem}");
            assert!(problem.contains("darkmux config set sandbox.memory 16g"), "{problem}");
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    /// (#3112) A bad `sandbox.memory` refuses every scope's preflight.
    #[serial_test::serial]
    #[test]
    fn a_bad_sandbox_memory_refuses_every_preflight() {
        let prev = std::env::var(SANDBOX_MEMORY_ENV).ok();
        unsafe { std::env::set_var(SANDBOX_MEMORY_ENV, "0") };
        let refused: Vec<_> = crate::config_enum::Scope::ALL.iter().map(|s| crate::config_enum::preflight(*s)).collect();
        unsafe { std::env::set_var(SANDBOX_MEMORY_ENV, "8g") };
        let accepted = crate::config_enum::preflight(crate::config_enum::Scope::Dispatch);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(SANDBOX_MEMORY_ENV, v),
                None => std::env::remove_var(SANDBOX_MEMORY_ENV),
            }
        }
        for r in &refused {
            let e = r.as_ref().expect_err("`0` is refused");
            assert!(e.to_string().contains("DARKMUX_SANDBOX_MEMORY"), "{e}");
        }
        assert!(accepted.is_ok(), "{accepted:?}");
    }

    // Why: #3275.
    #[serial_test::serial]
    #[test]
    fn container_user_override_env_then_config_then_none() {
        let k = "DARKMUX_CONTAINER_USER";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(container_user_override_with_source(), (None, Source::BuiltIn), "unset: the platform decides");
        let cfg = DarkmuxConfig {
            runtime: Some(crate::config::RuntimeBehaviorConfig { container_user: Some("1001:1001".into()), ..Default::default() }),
            ..Default::default()
        };
        let _guard = set_config_for_test(cfg);
        assert_eq!(container_user_override_with_source(), (Some("1001:1001".to_string()), Source::Config));
        unsafe { std::env::set_var(k, "image") };
        assert_eq!(container_user_override(), Some("image".to_string()), "env wins live");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #2653.
    #[serial_test::serial]
    #[test]
    fn liveness_retention_hours_env_overrides_then_default() {
        let k = "DARKMUX_LIVENESS_RETENTION_HOURS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(liveness_retention_hours(), 168);
        unsafe { std::env::set_var(k, "24") };
        assert_eq!(liveness_retention_hours(), 24, "env wins live");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(liveness_retention_hours(), 168);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #2107.
    #[serial_test::serial]
    #[test]
    fn host_sampler_interval_ms_env_overrides_then_default() {
        let k = "DARKMUX_HOST_SAMPLER_INTERVAL_MS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(host_sampler_interval_ms(), 5000);
        unsafe { std::env::set_var(k, "2000") };
        assert_eq!(host_sampler_interval_ms(), 2000, "env wins live");
        // `0` is honored: the explicit disable.
        unsafe { std::env::set_var(k, "0") };
        assert_eq!(host_sampler_interval_ms(), 0, "0 disables the sampler");
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(host_sampler_interval_ms(), 5000);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #2928.
    #[serial_test::serial]
    #[test]
    fn live_cadence_resolves_clamps_and_reports_the_clamp() {
        let k = "DARKMUX_LIVE_SAMPLE_MS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        let c = live_cadence();
        assert_eq!((c.configured_ms, c.effective_ms, c.source), (250, 250, Source::BuiltIn));
        assert!(c.enabled() && !c.clamped());
        unsafe { std::env::set_var(k, "500") };
        assert_eq!(live_cadence().effective_ms, 500, "env wins live");
        assert_eq!(live_cadence().source, Source::Env);
        unsafe { std::env::set_var(k, "0") };
        let off = live_cadence();
        assert_eq!(off.effective_ms, 0, "0 turns the live channel off");
        assert!(!off.enabled() && !off.clamped(), "off is not a clamp");
        unsafe { std::env::set_var(k, "10") };
        let fast = live_cadence();
        assert_eq!((fast.configured_ms, fast.effective_ms), (10, LIVE_SAMPLE_MS_MIN));
        assert!(fast.clamped() && fast.enabled());
        unsafe { std::env::set_var(k, "5000") };
        let slow = live_cadence();
        assert_eq!(slow.effective_ms, LIVE_SAMPLE_MS_MAX, "never slower than the runtime's 1 s tick");
        assert!(slow.clamped());
        assert_eq!(live_sample_ms(), LIVE_SAMPLE_MS_MAX);
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(live_cadence().effective_ms, 250);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }


    // (#2632) Serial with `DARKMUX_HOME` scoped explicitly: `liveness_dir()` reads it live, and an unguarded reader
    // raced the tests that set it.
    #[serial_test::serial]
    #[test]
    fn liveness_dir_and_host_sampler_lock_path_are_test_isolated() {
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::remove_var("DARKMUX_HOME") };
        let real = dirs::home_dir().map(|h| h.join(".darkmux").join("liveness"));
        assert_ne!(Some(liveness_dir()), real, "must not resolve to the real ~/.darkmux/liveness");
        assert_eq!(host_sampler_lock_path(), liveness_dir().join("host-sampler.lock"));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    /// The default humor is the middle of the dial, one constant for every copy.
    #[serial_test::serial]
    #[test]
    fn radio_humor_default_when_unset_is_the_middle_of_the_dial() {
        let prev = std::env::var("DARKMUX_RADIO_HUMOR").ok();
        unsafe { std::env::remove_var("DARKMUX_RADIO_HUMOR"); }
        assert_eq!(u64::from(radio_humor()), RADIO_HUMOR_DEFAULT);
        assert_eq!(RADIO_HUMOR_DEFAULT, 50);
        if let Some(v) = prev { unsafe { std::env::set_var("DARKMUX_RADIO_HUMOR", v); } }
    }

    #[serial_test::serial]
    #[test]
    fn redis_stream_default_when_unset() {
        let prev = std::env::var("DARKMUX_REDIS_STREAM").ok();
        unsafe { std::env::remove_var("DARKMUX_REDIS_STREAM"); }
        assert_eq!(redis_stream(), "darkmux:flow");
        if let Some(v) = prev { unsafe { std::env::set_var("DARKMUX_REDIS_STREAM", v); } }
    }

    #[test]
    fn pick_dir_precedence_and_tilde() {
        use std::path::PathBuf;
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(pick_dir(None, None, || PathBuf::from("/d")), PathBuf::from("/d"));
        assert_eq!(pick_dir(None, Some("~/cfg"), || PathBuf::from("/d")), home.join("cfg"));
        assert_eq!(pick_dir(None, Some("   "), || PathBuf::from("/d")), PathBuf::from("/d"));
        // env beats cfg and is used raw (the shell already expanded `~`).
        assert_eq!(
            pick_dir(Some("/env".to_string()), Some("~/cfg"), || PathBuf::from("/d")),
            PathBuf::from("/env")
        );
    }

    #[serial_test::serial]
    #[test]
    fn flows_dir_env_override_wins() {
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", "/custom/flows"); }
        assert_eq!(flows_dir(), std::path::PathBuf::from("/custom/flows"));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn flows_dir_default_when_unset() {
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::remove_var("DARKMUX_FLOWS_DIR"); }
        assert!(flows_dir().ends_with("flows"), "resolves to a flows dir");
        if let Some(v) = prev { unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", v); } }
    }

    /// Why: #2717.
    #[serial_test::serial]
    #[test]
    fn flows_dir_ignores_a_root_the_leak_sentinel_pinned() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev: Vec<_> = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", crate::test_isolation::SENTINEL_ROOT_VAR]
            .iter()
            .map(|v| (*v, std::env::var_os(v)))
            .collect();
        unsafe {
            std::env::remove_var("DARKMUX_FLOWS_DIR");
            std::env::set_var("DARKMUX_HOME", tmp.path());
            std::env::set_var(crate::test_isolation::SENTINEL_ROOT_VAR, tmp.path());
        }
        let dir = flows_dir();
        for (v, old) in prev {
            unsafe {
                match old {
                    Some(o) => std::env::set_var(v, o),
                    None => std::env::remove_var(v),
                }
            }
        }
        assert!(!dir.starts_with(tmp.path()), "{} is under the sentinel root", dir.display());
    }

    /// `flows_dir` scopes under `DARKMUX_HOME`, as its sibling dirs do. Why: #2359.
    #[serial_test::serial]
    #[test]
    fn flows_dir_honors_darkmux_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_FLOWS_DIR");
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let dir = flows_dir();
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
        assert_eq!(
            dir,
            tmp.path().join("flows"),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    /// Why: #3724.
    #[cfg(feature = "test-support")]
    #[test]
    #[serial_test::serial]
    fn a_leftover_dirs_audit_never_moves_the_audit_folder() {
        let k = "DARKMUX_AUDIT_DIR";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        let with_leftover = |mut doc: serde_json::Value| -> DarkmuxConfig {
            doc["dirs"]["audit"] = "/tmp/from-dirs-audit".into();
            serde_json::from_value(doc).unwrap()
        };
        let resolved = |cfg: DarkmuxConfig| {
            let _guard = set_config_for_test(cfg);
            audit_dir_override()
        };
        let from_init = serde_json::to_value(DarkmuxConfig::with_defaults()).unwrap();
        let shipped = resolved(serde_json::from_value(from_init.clone()).unwrap());
        assert!(shipped.is_some(), "init writes `audit.dir`");
        assert_eq!(resolved(with_leftover(from_init)), shipped, "a config `init` wrote");
        assert_eq!(resolved(with_leftover(serde_json::json!({}))), None, "a config with no `audit` block");
        if let Some(v) = prev {
            unsafe { std::env::set_var(k, v) };
        }
    }

    /// (#2101) The root scopes every `dirs.*` default.
    #[serial_test::serial]
    #[test]
    fn every_dir_default_is_scoped_by_darkmux_home() {
        const OVERRIDES: &[&str] = &[
            "DARKMUX_FLOWS_DIR", "DARKMUX_FINDINGS_DIR", "DARKMUX_MODS_DIR", "DARKMUX_LAB_DIR",
            "DARKMUX_FLEET_FILE", "DARKMUX_AUDIT_DIR",
        ];
        let tmp = tempfile::TempDir::new().unwrap();
        let saved: Vec<_> = OVERRIDES.iter().chain(&["DARKMUX_HOME"]).map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            for k in OVERRIDES {
                std::env::remove_var(k);
            }
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let got = [
            ("flows", flows_dir()),
            ("findings", findings_dir()),
            ("mods", mods_dir()),
            ("lab", lab_dir()),
            ("hooks outbox", hooks_outbox_dir()),
            ("hooks adapters", hooks_adapters_dir()),
            ("liveness", liveness_dir()),
            ("runtime cache", runtime_cache_dir()),
            ("cache", cache_dir()),
            ("toolchains", toolchains_dir()),
            ("fleet file", fleet_file()),
        ];
        unsafe {
            for (k, v) in saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        for (name, path) in got {
            // A test build's toolchains are fixtures, never under any real root.
            if name == "toolchains" {
                assert!(path.starts_with(crate::paths::test_isolated_root()), "{}", path.display());
                continue;
            }
            assert!(path.starts_with(tmp.path()), "{name} default {} escapes DARKMUX_HOME {}", path.display(), tmp.path().display());
        }
    }

    /// (#2265) The config tier goes through `pick_dir` directly: `config()` is empty in a test build.
    #[serial_test::serial]
    #[test]
    fn findings_dir_env_then_config_then_default() {
        let prev = std::env::var("DARKMUX_FINDINGS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_FINDINGS_DIR", "/custom/findings");
        }
        assert_eq!(findings_dir(), std::path::PathBuf::from("/custom/findings"));

        unsafe {
            std::env::remove_var("DARKMUX_FINDINGS_DIR");
        }
        assert_eq!(
            pick_dir(None, Some("/cfg/findings"), findings_dir_default),
            std::path::PathBuf::from("/cfg/findings")
        );
        assert!(
            findings_dir().ends_with("findings"),
            "unset must resolve to a findings dir, not nothing"
        );
        if let Some(v) = prev {
            unsafe {
                std::env::set_var("DARKMUX_FINDINGS_DIR", v);
            }
        }
    }

    /// Why: #2265.
    #[serial_test::serial]
    #[test]
    fn mods_dir_env_then_config_then_default() {
        let prev = std::env::var("DARKMUX_MODS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_MODS_DIR", "/custom/mods");
        }
        assert_eq!(mods_dir(), std::path::PathBuf::from("/custom/mods"));

        unsafe {
            std::env::remove_var("DARKMUX_MODS_DIR");
        }
        assert_eq!(
            pick_dir(None, Some("/cfg/mods"), mods_dir_default),
            std::path::PathBuf::from("/cfg/mods")
        );
        assert!(
            mods_dir().ends_with("mods"),
            "unset must resolve to a mods dir, not nothing"
        );
        if let Some(v) = prev {
            unsafe {
                std::env::set_var("DARKMUX_MODS_DIR", v);
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn lab_dir_defaults_when_unset_rather_than_resolving_to_nothing() {
        // (#1585) Unset must yield a real path.
        let prev = std::env::var("DARKMUX_LAB_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_LAB_DIR");
        }
        assert!(lab_dir().ends_with("lab"), "unset must resolve to the lab dir, not nothing");
        if let Some(v) = prev {
            unsafe {
                std::env::set_var("DARKMUX_LAB_DIR", v);
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn lab_dir_env_overrides_the_default() {
        let prev = std::env::var("DARKMUX_LAB_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_LAB_DIR", "/custom/lab");
        }
        assert_eq!(lab_dir(), std::path::PathBuf::from("/custom/lab"));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LAB_DIR", v),
                None => std::env::remove_var("DARKMUX_LAB_DIR"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn fleet_file_env_override_and_default() {
        let prev = std::env::var("DARKMUX_FLEET_FILE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_FILE", "/custom/fleet.json"); }
        assert_eq!(fleet_file(), std::path::PathBuf::from("/custom/fleet.json"));
        unsafe { std::env::remove_var("DARKMUX_FLEET_FILE"); }
        assert!(fleet_file().ends_with("fleet.json"), "default ends in fleet.json");
        if let Some(v) = prev { unsafe { std::env::set_var("DARKMUX_FLEET_FILE", v); } }
    }

    /// Why: #2450.
    #[serial_test::serial]
    #[test]
    fn fleet_file_honors_darkmux_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_fleet = std::env::var("DARKMUX_FLEET_FILE").ok();
        unsafe {
            std::env::remove_var("DARKMUX_FLEET_FILE");
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let file = fleet_file();
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_fleet {
                Some(v) => std::env::set_var("DARKMUX_FLEET_FILE", v),
                None => std::env::remove_var("DARKMUX_FLEET_FILE"),
            }
        }
        assert_eq!(
            file,
            tmp.path().join("fleet.json"),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    #[serial_test::serial]
    #[test]
    fn override_only_dir_accessors_env_then_none() {
        let key = "DARKMUX_IDENTITY_PATH";
        let prev = std::env::var(key).ok();
        unsafe { std::env::set_var(key, "/custom/x"); }
        assert_eq!(identity_path_override(), Some(std::path::PathBuf::from("/custom/x")), "{key} env override");
        // Unset is `None`; the caller applies its own default.
        unsafe { std::env::remove_var(key); }
        assert_eq!(identity_path_override(), None, "{key} unset → None");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn override_dirs_orders_env_before_config_and_tilde_expands() {
        use std::path::PathBuf;
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(
            override_dirs(Some("/env".to_string()), Some("~/cfg")),
            vec![PathBuf::from("/env"), home.join("cfg")]
        );
        assert_eq!(override_dirs(None, Some("~/cfg")), vec![home.join("cfg")]);
        assert_eq!(override_dirs(None, Some("  ")), Vec::<PathBuf>::new());
        assert_eq!(override_dirs(None, None), Vec::<PathBuf>::new());
        // (#3795) A quoted `~/...` env value the shell did not expand.
        assert_eq!(override_dirs(Some("~/env".to_string()), None), vec![home.join("env")]);
    }

    /// Why: #3795.
    #[test]
    fn a_relative_skills_dir_is_a_problem_from_either_tier() {
        let cwd = std::path::Path::new("/work/repo");
        let env = relative_skills_dir_problem_for(Some("skills"), None, Some(cwd)).expect("relative env");
        assert!(env.contains("DARKMUX_SKILLS_DIR is a relative path (skills)"), "{env}");
        assert!(env.contains("export DARKMUX_SKILLS_DIR=/work/repo/skills"), "{env}");
        let cfg = relative_skills_dir_problem_for(None, Some("./skills"), Some(cwd)).expect("relative config");
        assert!(cfg.contains("dirs.skills is a relative path (./skills)"), "{cfg}");
        assert!(cfg.contains("darkmux config set dirs.skills /work/repo/./skills"), "{cfg}");
        for ok in [None, Some(""), Some("  "), Some("/abs/skills"), Some("~/skills"), Some("~")] {
            assert_eq!(relative_skills_dir_problem_for(ok, ok, Some(cwd)), None, "{ok:?}");
        }
    }

    #[serial_test::serial]
    #[test]
    fn search_path_override_dirs_env_then_empty() {
        type Acc = fn() -> Vec<std::path::PathBuf>;
        for (key, accessor) in [
            ("DARKMUX_TEMPLATES_DIR", templates_override_dirs as Acc),
            ("DARKMUX_SKILLS_DIR", skills_override_dirs),
        ] {
            let prev = std::env::var(key).ok();
            unsafe { std::env::set_var(key, "/custom/x"); }
            assert_eq!(accessor(), vec![std::path::PathBuf::from("/custom/x")], "{key} env candidate");
            unsafe { std::env::remove_var(key); }
            assert!(accessor().is_empty(), "{key} unset → no override candidates");
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn strict_selection_env_truthy_then_default_false() {
        let prev = std::env::var("DARKMUX_STRICT_SELECTION").ok();
        for truthy in ["1", "true", "YES", "On"] {
            unsafe { std::env::set_var("DARKMUX_STRICT_SELECTION", truthy); }
            assert!(strict_selection(), "{truthy} → true (case-insensitive)");
        }
        unsafe { std::env::set_var("DARKMUX_STRICT_SELECTION", "nope"); }
        assert!(!strict_selection(), "non-truthy → false");
        unsafe { std::env::remove_var("DARKMUX_STRICT_SELECTION"); }
        assert!(!strict_selection(), "unset → false default");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_STRICT_SELECTION", v),
                None => std::env::remove_var("DARKMUX_STRICT_SELECTION"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn cmd_enabled_env_truthy_then_default_false() {
        let prev = std::env::var("DARKMUX_CMD_ENABLED").ok();
        for truthy in ["1", "true", "YES", "On"] {
            unsafe { std::env::set_var("DARKMUX_CMD_ENABLED", truthy); }
            assert!(cmd_enabled(), "{truthy} → true (case-insensitive)");
        }
        unsafe { std::env::set_var("DARKMUX_CMD_ENABLED", "nope"); }
        assert!(!cmd_enabled(), "non-truthy → false");
        unsafe { std::env::remove_var("DARKMUX_CMD_ENABLED"); }
        assert!(!cmd_enabled(), "unset → false default (fail closed)");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn cmd_allowed_verbs_env_comma_separated_then_default_empty() {
        let prev = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe { std::env::set_var("DARKMUX_CMD_ALLOWED", " pr-list, pr-merge ,,pr-approve"); }
        assert_eq!(
            cmd_allowed_verbs(),
            vec!["pr-list".to_string(), "pr-merge".to_string(), "pr-approve".to_string()],
            "trimmed, empty entries dropped"
        );
        unsafe { std::env::remove_var("DARKMUX_CMD_ALLOWED"); }
        assert!(cmd_allowed_verbs().is_empty(), "unset → empty default");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }

    /// (#3459) `0` is kept as written (never), not read as unset.
    #[serial_test::serial]
    #[test]
    fn clients_preview_idle_minutes_is_env_then_config_then_15() {
        let key = "DARKMUX_CLIENTS_PREVIEW_IDLE_MINUTES";
        let prev = std::env::var(key).ok();
        let with = |m: u64| crate::config::DarkmuxConfig {
            clients: Some(crate::config::ClientsConfig {
                preview: Some(crate::config::ClientsPreviewConfig {
                    idle_minutes: Some(m),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        unsafe {
            std::env::remove_var(key);
        }
        let read = |cfg: &crate::config::DarkmuxConfig| clients_preview_idle_minutes_in(cfg);
        assert_eq!(read(&Default::default()), 15, "built-in default");
        assert_eq!(read(&with(40)), 40, "config tier");
        assert_eq!(read(&with(0)), 0, "0 is never, as written");
        unsafe {
            std::env::set_var(key, "5");
        }
        assert_eq!(read(&with(40)), 5, "env wins");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    /// (#3544) An empty team list is none, not the default.
    #[serial_test::serial]
    #[test]
    fn clients_pairing_settings_are_env_then_config_then_default() {
        let keys = ["DARKMUX_CLIENTS_PAIRING_VERIFIED_TEAMS", "DARKMUX_CLIENTS_PAIRING_DIALOG"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        for k in keys {
            unsafe { std::env::remove_var(k); }
        }
        let with = |teams: Option<Vec<String>>, dialog: Option<bool>| crate::config::DarkmuxConfig {
            clients: Some(crate::config::ClientsConfig {
                pairing: Some(crate::config::ClientsPairingConfig { verified_teams: teams, dialog, ..Default::default() }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let unset = crate::config::DarkmuxConfig::default();
        assert_eq!(clients_pairing_verified_teams_with_source_in(&unset), (vec!["5LDXYW8B6T".to_string()], Source::BuiltIn));
        assert_eq!(clients_pairing_dialog_with_source_in(&unset), (true, Source::BuiltIn));
        let empty = with(Some(vec![]), Some(false));
        assert_eq!(clients_pairing_verified_teams_with_source_in(&empty), (vec![], Source::Config), "empty is none");
        assert_eq!(clients_pairing_dialog_with_source_in(&empty), (false, Source::Config));
        unsafe {
            std::env::set_var(keys[0], " AAAAAAAAAA, ,BBBBBBBBBB ");
            std::env::set_var(keys[1], "off");
        }
        assert_eq!(
            clients_pairing_verified_teams_with_source_in(&empty),
            (vec!["AAAAAAAAAA".to_string(), "BBBBBBBBBB".to_string()], Source::Env)
        );
        assert_eq!(clients_pairing_dialog_with_source_in(&with(None, Some(true))), (false, Source::Env));
        for (k, v) in keys.iter().zip(prev) {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    /// (#3560) An unregistered value is refused, never read as off.
    #[serial_test::serial]
    #[test]
    fn clients_remote_is_env_then_config_then_off() {
        use crate::config::ClientsRemote;
        let key = "DARKMUX_CLIENTS_REMOTE";
        let prev = std::env::var(key).ok();
        unsafe { std::env::remove_var(key) };
        let with = |v: &str| crate::config::DarkmuxConfig {
            clients: Some(crate::config::ClientsConfig { remote: Some(v.to_string()), ..Default::default() }),
            ..Default::default()
        };
        let unset = crate::config::DarkmuxConfig::default();
        assert_eq!(clients_remote_with_source_in(&unset), Ok((ClientsRemote::Off, Source::BuiltIn)));
        assert_eq!(clients_remote_with_source_in(&with("tailscale")), Ok((ClientsRemote::Tailscale, Source::Config)));
        let bad = clients_remote_with_source_in(&with("lan")).unwrap_err();
        assert_eq!(bad.raw, "lan");
        unsafe { std::env::set_var(key, "off") };
        assert_eq!(clients_remote_with_source_in(&with("tailscale")), Ok((ClientsRemote::Off, Source::Env)));
        unsafe {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    /// Each `clients.*` setting names the tier its value came from: env,
    /// config.json, or the built-in default when neither is set.
    #[serial_test::serial]
    #[test]
    fn clients_settings_name_the_tier_that_set_them() {
        let keys = ["DARKMUX_CLIENTS_PROFILES", "DARKMUX_CLIENTS_PREVIEW_ENABLED", "DARKMUX_CLIENTS_PREVIEW_IDLE_MINUTES"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        for k in keys {
            unsafe { std::env::remove_var(k); }
        }
        let unset = crate::config::DarkmuxConfig::default();
        let written = crate::config::DarkmuxConfig {
            clients: Some(crate::config::ClientsConfig {
                profiles: Some(vec!["deep".into()]),
                preview: Some(crate::config::ClientsPreviewConfig {
                    enabled: Some(true),
                    idle_minutes: Some(40),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(clients_profiles_with_source_in(&unset), (None, Source::BuiltIn));
        assert_eq!(clients_preview_enabled_with_source_in(&unset), (false, Source::BuiltIn));
        assert_eq!(clients_preview_idle_minutes_with_source_in(&unset), (15, Source::BuiltIn));
        assert_eq!(clients_profiles_with_source_in(&written), (Some(vec!["deep".to_string()]), Source::Config));
        assert_eq!(clients_preview_enabled_with_source_in(&written), (true, Source::Config));
        assert_eq!(clients_preview_idle_minutes_with_source_in(&written), (40, Source::Config));
        unsafe {
            std::env::set_var(keys[0], "fast");
            std::env::set_var(keys[1], "false");
            std::env::set_var(keys[2], "5");
        }
        assert_eq!(clients_profiles_with_source_in(&written), (Some(vec!["fast".to_string()]), Source::Env));
        assert_eq!(clients_preview_enabled_with_source_in(&written), (false, Source::Env));
        assert_eq!(clients_preview_idle_minutes_with_source_in(&written), (5, Source::Env));
        for (k, v) in keys.iter().zip(prev) {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn clients_profiles_is_env_then_config_then_unset() {
        let prev = std::env::var("DARKMUX_CLIENTS_PROFILES").ok();
        let cfg = crate::config::DarkmuxConfig {
            clients: Some(crate::config::ClientsConfig { profiles: Some(vec!["deep".into()]), ..Default::default() }),
            ..Default::default()
        };
        unsafe { std::env::remove_var("DARKMUX_CLIENTS_PROFILES"); }
        assert_eq!(clients_profiles_in(&crate::config::DarkmuxConfig::default()), None, "unset: no list");
        assert_eq!(clients_profiles_in(&cfg), Some(vec!["deep".to_string()]), "config tier");
        unsafe { std::env::set_var("DARKMUX_CLIENTS_PROFILES", " fast, ,tiny "); }
        assert_eq!(clients_profiles_in(&cfg), Some(vec!["fast".to_string(), "tiny".to_string()]), "env wins, trimmed");
        {
            let _guard = set_config_for_test(cfg.clone());
            assert_eq!(clients_profiles(), Some(vec!["fast".to_string(), "tiny".to_string()]));
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_CLIENTS_PROFILES", v),
                None => std::env::remove_var("DARKMUX_CLIENTS_PROFILES"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn cmd_allowed_requires_both_enabled_and_named() {
        let prev_enabled = std::env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_allowed = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            std::env::remove_var("DARKMUX_CMD_ENABLED");
            std::env::remove_var("DARKMUX_CMD_ALLOWED");
        }
        assert!(!cmd_allowed("pr-merge"), "gate off entirely → refused");
        unsafe { std::env::set_var("DARKMUX_CMD_ALLOWED", "pr-merge"); }
        assert!(!cmd_allowed("pr-merge"), "enabled=false blocks regardless of allowed");
        unsafe { std::env::set_var("DARKMUX_CMD_ENABLED", "true"); }
        assert!(!cmd_allowed("pr-approve"), "named elsewhere in the allowlist, not this verb");
        assert!(cmd_allowed("pr-merge"), "enabled + named → allowed");
        unsafe {
            match prev_enabled {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_allowed {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_updates_env_optout_then_default_on() {
        let prev = std::env::var("DARKMUX_CHECK_UPDATES").ok();
        for off in ["0", "false", "no"] {
            unsafe { std::env::set_var("DARKMUX_CHECK_UPDATES", off); }
            assert!(!check_updates(), "{off} → disabled");
        }
        unsafe { std::env::set_var("DARKMUX_CHECK_UPDATES", "1"); }
        assert!(check_updates(), "non-falsy value → on");
        unsafe { std::env::remove_var("DARKMUX_CHECK_UPDATES"); }
        assert!(check_updates(), "unset → on (default)");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_CHECK_UPDATES", v),
                None => std::env::remove_var("DARKMUX_CHECK_UPDATES"),
            }
        }
    }

    /// Why: #1548.
    #[serial_test::serial]
    #[test]
    fn feedback_injection_env_optout_then_default_on() {
        let prev = std::env::var("DARKMUX_FEEDBACK_INJECTION").ok();
        for off in ["0", "off", "false", "no"] {
            unsafe { std::env::set_var("DARKMUX_FEEDBACK_INJECTION", off); }
            assert!(!feedback_injection(), "{off} → disabled");
        }
        unsafe { std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "1"); }
        assert!(feedback_injection(), "non-falsy value → on");
        unsafe { std::env::remove_var("DARKMUX_FEEDBACK_INJECTION"); }
        assert!(feedback_injection(), "unset → on (default)");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FEEDBACK_INJECTION", v),
                None => std::env::remove_var("DARKMUX_FEEDBACK_INJECTION"),
            }
        }
    }

    /// Why: #3726.
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn a_fraction_that_is_not_finite_reads_as_unset_and_an_identity_tool_path_is_a_program_path() {
        let cfg: DarkmuxConfig = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "runtime": {"injected_context_fraction": 0.3},
            "fleet": {"identity": {"bin": "~/bin/tailscale"}},
        }))
        .unwrap();
        let _guard = set_config_for_test(cfg);
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "nan") };
        let fraction = injected_context_fraction();
        unsafe { std::env::remove_var("DARKMUX_INJECTED_CONTEXT_FRACTION") };
        assert_eq!(fraction, 0.3, "config.json, as for any other unreadable env value");
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(fleet_identity_bin().unwrap(), home.join("bin/tailscale").to_string_lossy());
    }

    #[serial_test::serial]
    #[test]
    fn injected_context_fraction_env_then_default_and_clamped() {
        let prev = std::env::var("DARKMUX_INJECTED_CONTEXT_FRACTION").ok();
        unsafe { std::env::remove_var("DARKMUX_INJECTED_CONTEXT_FRACTION"); }
        assert!((injected_context_fraction() - 0.15).abs() < 1e-9, "unset → default 0.15");
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "0.30"); }
        assert!((injected_context_fraction() - 0.30).abs() < 1e-9, "env wins");
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "5.0"); }
        assert!((injected_context_fraction() - 1.0).abs() < 1e-9, ">1 clamps to 1.0");
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "-2.0"); }
        assert!(injected_context_fraction() == 0.0, "<0 clamps to 0.0");
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "NaN"); }
        assert!((injected_context_fraction() - 0.15).abs() < 1e-9, "NaN → default, not floor");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", v),
                None => std::env::remove_var("DARKMUX_INJECTED_CONTEXT_FRACTION"),
            }
        }
    }


    // `power.*` (#2706): the config tier goes through `pick_parsed`, since `config()` is empty in a test build;
    // `every_with_defaults_key_is_settable` covers the keys.

    #[serial_test::serial]
    #[test]
    fn power_min_battery_pct_env_beats_config_beats_default() {
        let k = "DARKMUX_POWER_MIN_BATTERY_PCT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }

        assert_eq!(power_min_battery_pct(), 50, "the built-in floor");
        assert_eq!(pick_parsed::<u64>(k, Some(70), Some(50)), Some(70), "config beats default");
        unsafe { std::env::set_var(k, "20"); }
        assert_eq!(power_min_battery_pct(), 20, "env wins live");
        assert_eq!(pick_parsed::<u64>(k, Some(70), Some(50)), Some(20), "env beats config too");
        unsafe { std::env::set_var(k, "half"); }
        assert_eq!(power_min_battery_pct(), 50);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn power_min_battery_pct_clamps_an_impossible_floor_instead_of_refusing_forever() {
        // Contract 7: out of range must not fail the parse or become an unsatisfiable floor.
        let k = "DARKMUX_POWER_MIN_BATTERY_PCT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "250"); }
        assert_eq!(power_min_battery_pct(), 100, "clamped at resolution, not rejected at parse");
        // `0` is not coerced: it disables the floor.
        unsafe { std::env::set_var(k, "0"); }
        assert_eq!(power_min_battery_pct(), 0);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn both_power_policies_default_on_and_take_their_own_env_override() {
        // Two knobs, independently overridable.
        let ks = ["DARKMUX_POWER_REFUSE_START_BELOW_MIN", "DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN"];
        let prev: Vec<_> = ks.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            for k in ks {
                std::env::remove_var(k);
            }
        }
        assert!(power_refuse_start_below_min(), "default on");
        assert!(power_pause_running_below_min(), "default on");

        unsafe { std::env::set_var(ks[0], "false"); }
        assert!(!power_refuse_start_below_min());
        assert!(power_pause_running_below_min(), "the in-flight policy is independent of the start policy");

        unsafe { std::env::set_var(ks[0], "true"); std::env::set_var(ks[1], "0"); }
        assert!(power_refuse_start_below_min());
        assert!(!power_pause_running_below_min());

        for off in ["0", "false", "no"] {
            unsafe { std::env::set_var(ks[1], off); }
            assert!(!power_pause_running_below_min(), "{off} must read as off");
        }

        unsafe {
            for (k, v) in prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn the_written_power_defaults_are_the_resolved_ones() {
        // What `init` writes is what an absent config resolves to.
        let written = crate::config::DarkmuxConfig::with_defaults().power.expect("init writes the block");
        assert_eq!(written.min_battery_pct, Some(50));
        assert_eq!(written.refuse_start_below_min, Some(true));
        assert_eq!(written.pause_running_below_min, Some(true));
    }

    #[test]
    fn an_out_of_range_power_floor_does_not_fail_the_whole_config_parse() {
        // Contract 7 at the type level: a `u8` would reject this and drop every other setting.
        let cfg: crate::config::DarkmuxConfig =
            serde_json::from_str(r#"{"power":{"min_battery_pct":300},"lms_bin":"lms"}"#)
                .expect("a hand-written out-of-range floor must not brick the config");
        assert_eq!(cfg.power.and_then(|p| p.min_battery_pct), Some(300));
        assert_eq!(cfg.lms_bin.as_deref(), Some("lms"), "the rest of the file still loaded");
    }

    // (#1475) Under the empty test config every role is unmapped; mapped resolution is tested in `darkmux_profiles`.
    #[test]
    fn role_profile_unset_is_empty_and_none() {
        assert!(role_profiles().is_empty(), "empty test config → no role bindings");
        assert_eq!(role_profile("judge"), None, "unmapped role → None (caller uses default_profile)");
    }

    #[test]
    fn padded_role_key_resolves_same_as_doctor_reports() {
        // (#1475) A padded key resolves to the same binding doctor validates.
        let mut raw = std::collections::BTreeMap::new();
        raw.insert(" judge".to_string(), "qwen35b".to_string());

        let doctor_view = normalize_role_profiles(Some(&raw));
        assert_eq!(
            doctor_view.get("judge"),
            Some(&"qwen35b".to_string()),
            "doctor validates the padded key under its trimmed name"
        );

        assert_eq!(
            lookup_role_profile(Some(&raw), "judge"),
            Some("qwen35b".to_string()),
            "resolution finds the binding doctor reported (not None → default fallback)"
        );

        for (role, profile) in &doctor_view {
            assert_eq!(
                lookup_role_profile(Some(&raw), role).as_ref(),
                Some(profile),
                "every doctor-visible binding resolves identically for role `{role}`"
            );
        }
    }

    #[serial_test::serial]
    #[test]
    fn lmstudio_url_is_base_and_trims_trailing_slash() {
        let prev = std::env::var("DARKMUX_LMSTUDIO_URL").ok();
        unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", "http://host:1234/"); }
        assert_eq!(lmstudio_url(), "http://host:1234");
        unsafe { std::env::remove_var("DARKMUX_LMSTUDIO_URL"); }
        assert_eq!(lmstudio_url(), "http://localhost:1234");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
    }

    /// (#3827) Named by where it was set and its form, never by the value (it may carry credentials).
    #[serial_test::serial]
    #[test]
    fn an_lmstudio_url_without_a_scheme_is_a_problem_naming_the_form() {
        for good in ["http://localhost:1234", "https://lms.example.com", "http://user:pw@10.0.0.2:1234/v1"] {
            assert!(lmstudio_url_problem_of(good, Source::Config).is_none(), "{good}");
        }
        for bad in ["localhost:1234", "192.168.1.5:1234/v1", "://localhost:1234", "lms.example.com"] {
            let env = lmstudio_url_problem_of(bad, Source::Env).unwrap_or_else(|| panic!("{bad} was accepted")).to_string();
            assert!(env.contains("DARKMUX_LMSTUDIO_URL") && env.contains("http://localhost:1234"), "{env}");
            let cfg = lmstudio_url_problem_of(bad, Source::Config).unwrap().to_string();
            assert!(cfg.contains("config.json key `lmstudio_url`"), "{cfg}");
            assert!(cfg.contains("darkmux config set lmstudio_url http://localhost:1234"), "the fix is named: {cfg}");
            assert!(!cfg.contains(&format!("`{bad}`")), "the value is never quoted: {cfg}");
        }
        let prev = std::env::var(LMSTUDIO_URL_ENV).ok();
        unsafe { std::env::remove_var(LMSTUDIO_URL_ENV) };
        assert!(lmstudio_url_problem().is_none(), "the default has a scheme");
        unsafe { std::env::set_var(LMSTUDIO_URL_ENV, "localhost:4321") };
        assert!(lmstudio_url_problem().is_some_and(|p| p.to_string().contains(LMSTUDIO_URL_ENV)), "the live tiers are read");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(LMSTUDIO_URL_ENV, v),
                None => std::env::remove_var(LMSTUDIO_URL_ENV),
            }
        }
    }

    /// (#3827) A scheme with no host is refused the same way typed or resolved.
    #[serial_test::serial]
    #[test]
    fn an_lmstudio_url_with_no_host_is_a_problem_typed_or_resolved() {
        for bad in ["http://", "https://", "http://:1234", "http://user@", "http://user:pw@:1234/v1", "http:///v1"] {
            let typed = lmstudio_url_problem_of(bad, Source::Env).unwrap_or_else(|| panic!("{bad} was accepted"));
            let prev = std::env::var(LMSTUDIO_URL_ENV).ok();
            unsafe { std::env::set_var(LMSTUDIO_URL_ENV, bad) };
            let resolved = lmstudio_url_problem();
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(LMSTUDIO_URL_ENV, v),
                    None => std::env::remove_var(LMSTUDIO_URL_ENV),
                }
            }
            assert_eq!(resolved.as_ref(), Some(&typed), "{bad}: the resolved value reads as the typed one");
            assert!(!typed.problem.contains("no `scheme://`"), "{bad}: the reason must not contradict the value: {}", typed.problem);
        }
        assert!(lmstudio_url_problem_of("http://localhost:1234/", Source::Config).is_none());
    }

    /// Why: #3827.
    #[serial_test::serial]
    #[test]
    fn a_scheme_less_lmstudio_url_refuses_every_preflight() {
        let prev = std::env::var(LMSTUDIO_URL_ENV).ok();
        unsafe { std::env::set_var(LMSTUDIO_URL_ENV, "localhost:1234") };
        let refused: Vec<_> = crate::config_enum::Scope::ALL.iter().map(|s| crate::config_enum::preflight(*s)).collect();
        unsafe { std::env::set_var(LMSTUDIO_URL_ENV, "http://localhost:1234") };
        let accepted = crate::config_enum::preflight(crate::config_enum::Scope::Dispatch);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(LMSTUDIO_URL_ENV, v),
                None => std::env::remove_var(LMSTUDIO_URL_ENV),
            }
        }
        for r in &refused {
            let e = r.as_ref().expect_err("a scheme-less lmstudio_url is refused");
            assert!(e.to_string().contains("DARKMUX_LMSTUDIO_URL") && e.to_string().contains("http://localhost:1234"), "{e}");
        }
        assert!(accepted.is_ok(), "{accepted:?}");
    }

    // (#2093) Hooks: env and default tiers only; per-rule config behavior is tested in darkmux-flow.

    #[serial_test::serial]
    #[test]
    fn hooks_enabled_env_truthy_then_default_false() {
        let prev = std::env::var("DARKMUX_HOOKS_ENABLED").ok();
        for truthy in ["1", "true", "YES", "On"] {
            unsafe { std::env::set_var("DARKMUX_HOOKS_ENABLED", truthy); }
            assert!(hooks_enabled(), "{truthy} → true (case-insensitive)");
        }
        unsafe { std::env::set_var("DARKMUX_HOOKS_ENABLED", "nope"); }
        assert!(!hooks_enabled(), "non-truthy → false");
        unsafe { std::env::remove_var("DARKMUX_HOOKS_ENABLED"); }
        assert!(!hooks_enabled(), "unset → false default (fail closed)");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_ENABLED", v),
                None => std::env::remove_var("DARKMUX_HOOKS_ENABLED"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn hooks_outbox_dir_default_is_darkmux_hooks() {
        // The test-isolated fallback path differs from the real shape, so only the suffix is checked.
        let dir = hooks_outbox_dir();
        assert!(dir.ends_with("hooks"), "default outbox dir should end in a `hooks` dir, got {}", dir.display());
    }

    /// Why: #2093.
    #[serial_test::serial]
    #[test]
    fn hooks_outbox_dir_honors_darkmux_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let dir = hooks_outbox_dir();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(dir, tmp.path().join("hooks"), "must scope under DARKMUX_HOME, not the real user home");
    }

    // (#2305) Serial because it reads a key another test writes: `serial_test` only excludes among annotated tests.
    #[serial_test::serial]
    #[test]
    fn hooks_rules_empty_by_default() {
        assert!(hooks_rules().is_empty(), "no config tier in test builds → no rules");
    }


    #[serial_test::serial]
    #[test]
    fn hooks_max_outbox_mb_defaults_to_256() {
        assert_eq!(hooks_max_outbox_mb(), 256, "no config tier in test builds → built-in default");
    }

    #[serial_test::serial]
    #[test]
    fn hooks_max_outbox_mb_env_overrides_the_default() {
        let prev = std::env::var("DARKMUX_HOOKS_MAX_OUTBOX_MB").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOOKS_MAX_OUTBOX_MB", "5");
        }
        assert_eq!(hooks_max_outbox_mb(), 5);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_MAX_OUTBOX_MB", v),
                None => std::env::remove_var("DARKMUX_HOOKS_MAX_OUTBOX_MB"),
            }
        }
    }


    /// Why: #2450.
    #[serial_test::serial]
    #[test]
    fn runtime_cache_dir_honors_darkmux_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let dir = runtime_cache_dir();
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(
            dir,
            tmp.path().join("runtime"),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    /// Why: #2450.
    #[serial_test::serial]
    #[test]
    fn cache_dir_honors_darkmux_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let dir = cache_dir();
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(
            dir,
            tmp.path().join("cache"),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    // Settable implies read: a settable, typed field nothing consults fails here. Why: #1665, #1548.

    /// A value read only through a differently named helper. Add an entry rather than widen the suffix rule.
    const DERIVED_READER_ALIASES: &[(&str, &str)] = &[];

    /// Accessors known to be unread outside their own test, each with its issue.
    // Empty, kept so the next dead knob has a place to land. Why: #1665.
    const KNOWN_GAPS: &[(&str, &str)] = &[];

    /// Every column-0 `pub fn <name>(` in `src`: a line scan over this crate's own formatted source.
    fn top_level_pub_fn_names(src: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in src.lines() {
            let Some(rest) = line.strip_prefix("pub fn ") else { continue };
            let name: String =
                rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if !name.is_empty() {
                out.push(name);
            }
        }
        out
    }

    /// `text` with every line comment dropped, so a doc naming an accessor cannot count as a call. A textual scan,
    /// not a call graph: block comments and string literals still count (#1665).
    fn strip_comment_lines(text: &str) -> String {
        text.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    /// Every `.rs` file under `root` (the whole tree, members or not), skipping VCS, build and vendor dirs.
    fn collect_rs_files(root: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(root) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if matches!(name, "target" | ".git" | "node_modules" | "ui" | ".darkmux") {
                    continue;
                }
                collect_rs_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn every_config_value_is_read_by_something_outside_this_file() {
        let this_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/config_access.rs");
        let this_src = std::fs::read_to_string(&this_file)
            .unwrap_or_else(|e| panic!("reading {}: {e}", this_file.display()));
        let names = top_level_pub_fn_names(&this_src);
        assert!(
            names.len() > 50,
            "sanity: found only {} pub fns in config_access.rs — the line \
             scanner is almost certainly broken, not this file suddenly tiny",
            names.len()
        );

        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repo root must resolve");
        let mut rs_files = Vec::new();
        collect_rs_files(&repo_root, &mut rs_files);
        let this_file_canon = this_file.canonicalize().expect("this file must resolve");
        let corpus: Vec<String> = rs_files
            .into_iter()
            .filter(|p| p.canonicalize().map(|c| c != this_file_canon).unwrap_or(true))
            .filter_map(|p| std::fs::read_to_string(&p).ok())
            .map(|text| strip_comment_lines(&text))
            .collect();
        assert!(corpus.len() > 20, "sanity: found only {} other .rs files — the workspace walk is broken", corpus.len());

        let is_read_as_code = |name: &str| -> bool {
            let call = format!("{name}(");
            let path_ref = format!("::{name}");
            corpus.iter().any(|text| text.contains(&call) || text.contains(&path_ref))
        };

        // Group `_with_source` twins under their shared base, so a value
        // read only through its provenance-carrying sibling still counts.
        let base_name = |n: &str| n.strip_suffix("_with_source").unwrap_or(n).to_string();
        let mut groups: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for n in &names {
            groups.entry(base_name(n)).or_default().push(n.clone());
        }
        for (base, alias) in DERIVED_READER_ALIASES {
            groups.entry(base.to_string()).or_default().push(alias.to_string());
        }

        let mut unread = Vec::new();
        for (base, variants) in &groups {
            if KNOWN_GAPS.iter().any(|(k, _)| k == base) {
                continue;
            }
            if !variants.iter().any(|v| is_read_as_code(v)) {
                unread.push(base.clone());
            }
        }

        assert!(
            unread.is_empty(),
            // (#1665) A textual match for `name(` or `::name` elsewhere in the repo, not a call graph.
            "these config_access accessors (or their `_with_source`/alias \
             siblings) have NO textual match anywhere else in this repository's \
             `.rs` files — a settable, typed config field with no apparent \
             reader anywhere is exactly the #1548/#1665 dead-knob shape. \
             Either wire a real reader, or add a KNOWN_GAPS entry with a \
             tracking issue: {unread:?}"
        );

        // Every `KNOWN_GAPS` entry must actually be unread today.
        for (base, issue) in KNOWN_GAPS {
            let variants = groups.get(*base).unwrap_or_else(|| {
                panic!("KNOWN_GAPS names `{base}` but no such accessor exists in config_access.rs any more — remove the entry (tracked at {issue})")
            });
            assert!(
                !variants.iter().any(|v| is_read_as_code(v)),
                "KNOWN_GAPS claims `{base}` is unread (tracked at {issue}), but it now has a \
                 real caller — remove it from KNOWN_GAPS so this guard covers it again"
            );
        }
    }


    /// (#2774) Every boolean env knob reads the same tokens, in both the opt-in and the opt-out family.
    #[serial_test::serial]
    #[test]
    fn every_boolean_env_knob_reads_the_same_token_vocabulary() {
        let names = [
            "DARKMUX_FEEDBACK_INJECTION",
            "DARKMUX_THERMAL_ENABLED",
            "DARKMUX_CHECK_UPDATES",
            "DARKMUX_THERMAL_TIER4_ENABLED",
            "DARKMUX_CMD_ENABLED",
            "DARKMUX_HOOKS_ENABLED",
            "DARKMUX_STRICT_SELECTION",
            "DARKMUX_TESTS_ON_HOST",
        ];
        let prev: Vec<_> = names.iter().map(|n| (*n, std::env::var(n).ok())).collect();

        for token in ["0", "false", "FALSE", "False", "no", "No", "off", "OFF", " off "] {
            unsafe {
                for n in names {
                    std::env::set_var(n, token);
                }
            }
            assert!(!feedback_injection(), "feedback_injection({token})");
            assert!(!thermal_enabled(), "thermal_enabled({token})");
            assert!(!check_updates(), "check_updates({token})");
            assert!(!thermal_tier4_enabled(), "thermal_tier4_enabled({token})");
            assert!(!cmd_enabled(), "cmd_enabled({token})");
            assert!(!hooks_enabled(), "hooks_enabled({token})");
            assert!(!strict_selection(), "strict_selection({token})");
            assert!(!tests_on_host_with_source().0, "tests_on_host({token})");
        }
        for token in ["1", "true", "TRUE", "yes", "Yes", "on", "ON", " on "] {
            unsafe {
                for n in names {
                    std::env::set_var(n, token);
                }
            }
            assert!(feedback_injection(), "feedback_injection({token})");
            assert!(thermal_enabled(), "thermal_enabled({token})");
            assert!(cmd_enabled(), "cmd_enabled({token})");
            assert!(strict_selection(), "strict_selection({token})");
            assert!(tests_on_host_with_source().0, "tests_on_host({token})");
        }
        // An unrecognized token is where the families differ: an opt-out is not turned off by a typo, nor an opt-in on.
        unsafe {
            for n in names {
                std::env::set_var(n, "maybe");
            }
        }
        assert!(feedback_injection(), "an opt-OUT stays on for an unrecognized token");
        assert!(thermal_enabled(), "…same");
        assert!(!cmd_enabled(), "an opt-IN stays off for an unrecognized token");
        assert!(!hooks_enabled(), "…same");
        assert!(!strict_selection(), "…same");
        assert!(!tests_on_host_with_source().0, "…same: a typo keeps model-written tests in the container");

        unsafe {
            for (n, v) in prev {
                match v {
                    Some(v) => std::env::set_var(n, v),
                    None => std::env::remove_var(n),
                }
            }
        }
    }

    /// The source-level half: a new hand-rolled boolean vocabulary in this file goes red.
    #[test]
    fn no_accessor_hand_rolls_its_own_boolean_token_set() {
        let source = include_str!("config_access.rs");
        // Assembled at runtime: a literal here would match itself in the included source.
        let joined = |tokens: &[&str]| {
            tokens.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(" | ")
        };
        for forbidden in [joined(&["1", "true", "yes", "on"]), joined(&["0", "off", "false", "no"])]
        {
            let hits: Vec<&str> = source
                .lines()
                .filter(|l| l.contains(&forbidden))
                // `parse_bool_token` itself IS the one vocabulary.
                .filter(|l| !l.contains("=> Some("))
                .collect();
            assert!(
                hits.is_empty(),
                "config_access.rs must route every boolean env token through \
                 `parse_bool_token` (#2774 C7) — found a hand-rolled set:\n{hits:#?}"
            );
        }
    }

    /// (#2774) Thermal-state tokens normalize at resolution, so the governor and doctor cannot disagree. The env tier.
    #[serial_test::serial]
    #[test]
    fn thermal_state_tokens_normalize_at_resolution() {
        let prev_p = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        let prev_r = std::env::var("DARKMUX_THERMAL_RESUME_AT").ok();
        unsafe {
            std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", " Serious ");
            std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "FAIR");
        }
        assert_eq!(thermal_pause_at().unwrap().as_str(), "serious");
        assert_eq!(thermal_resume_at().unwrap().as_str(), "fair");
        unsafe {
            match prev_p {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
            match prev_r {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_RESUME_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_RESUME_AT"),
            }
        }
    }

    /// (#2774) The config tier, which a normalization moved into the env arm alone would miss.
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn thermal_state_tokens_normalize_from_the_config_tier_too() {
        let prev_p = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        let prev_r = std::env::var("DARKMUX_THERMAL_RESUME_AT").ok();
        unsafe {
            std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT");
            std::env::remove_var("DARKMUX_THERMAL_RESUME_AT");
        }

        {
            let cfg = DarkmuxConfig {
                runtime: Some(crate::config::RuntimeBehaviorConfig {
                    thermal: Some(crate::config::ThermalConfig {
                        pause_at: Some(" Serious ".to_string()),
                        resume_at: Some("FAIR".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let _guard = set_config_for_test(cfg);
            assert_eq!(
                thermal_pause_at().unwrap().as_str(),
                "serious",
                "a hand-edited config.json token must reach consumers canonicalized"
            );
            assert_eq!(thermal_resume_at().unwrap().as_str(), "fair");
        }

        assert_eq!(thermal_pause_at().unwrap().as_str(), "serious");
        assert_eq!(thermal_resume_at().unwrap().as_str(), "fair");

        unsafe {
            match prev_p {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
            match prev_r {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_RESUME_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_RESUME_AT"),
            }
        }
    }

    /// (#2774) `max_pause_ms = 0` is an unbounded episode, but never a `0` staleness window (`runtime/src/pace.rs`).
    #[serial_test::serial]
    #[test]
    fn an_unbounded_max_pause_still_yields_a_finite_staleness_ceiling() {
        let prev = std::env::var("DARKMUX_THERMAL_MAX_PAUSE_MS").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_MAX_PAUSE_MS", "0") };
        assert_eq!(thermal_max_pause_ms(), 0, "the episode cap keeps the operator's 0");
        assert_eq!(
            thermal_pace_staleness_ceiling_ms(),
            THERMAL_MAX_PAUSE_MS_DEFAULT,
            "a 0-ms freshness window would mean every pause is ignored, not held forever"
        );

        unsafe { std::env::set_var("DARKMUX_THERMAL_MAX_PAUSE_MS", "120000") };
        assert_eq!(thermal_max_pause_ms(), 120_000);
        assert_eq!(thermal_pace_staleness_ceiling_ms(), 120_000);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_MAX_PAUSE_MS", v),
                None => std::env::remove_var("DARKMUX_THERMAL_MAX_PAUSE_MS"),
            }
        }
    }
    // `serve.port` / `serve.bind` and the client address: one resolution shared, and the wildcard case. Why: #2765.

    #[serial_test::serial]
    #[test]
    fn serve_port_env_beats_config_beats_default() {
        let k = "DARKMUX_SERVE_PORT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }

        let (v, src) = serve_port_with_source();
        assert_eq!(v, SERVE_PORT_DEFAULT, "the built-in tier");
        assert_eq!(src, Source::BuiltIn);
        // The config tier goes through the same picker: `config()` is empty in a test build.
        assert_eq!(
            pick_parsed_with_source::<u16>(k, Some(8799), Some(SERVE_PORT_DEFAULT)),
            (Some(8799), Source::Config),
            "config beats the built-in"
        );

        unsafe { std::env::set_var(k, "8799"); }
        let (v, src) = serve_port_with_source();
        assert_eq!(v, 8799, "env wins live");
        assert_eq!(src, Source::Env);
        assert_eq!(serve_port(), 8799, "the value-only accessor reads the same tier");
        assert_eq!(
            pick_parsed_with_source::<u16>(k, Some(1234), Some(SERVE_PORT_DEFAULT)),
            (Some(8799), Source::Env),
            "env beats config too"
        );

        unsafe { std::env::set_var(k, "eight-seven-nine-nine"); }
        assert_eq!(serve_port(), SERVE_PORT_DEFAULT);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn serve_bind_env_beats_config_beats_default() {
        let k = "DARKMUX_SERVE_BIND";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }

        let (v, src) = serve_bind_with_source();
        assert_eq!(v, SERVE_BIND_DEFAULT, "loopback is the built-in");
        assert_eq!(src, Source::BuiltIn);
        assert_eq!(
            pick_string_with_source(k, Some("0.0.0.0"), Some(SERVE_BIND_DEFAULT)),
            (Some("0.0.0.0".to_string()), Source::Config),
            "config beats the built-in"
        );

        unsafe { std::env::set_var(k, "0.0.0.0"); }
        let (v, src) = serve_bind_with_source();
        assert_eq!(v, "0.0.0.0", "env wins live");
        assert_eq!(src, Source::Env);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    /// (#2988) A non-boolean env value turns read auth on.
    #[test]
    fn serve_read_auth_env_beats_config_beats_default_and_fails_closed() {
        assert_eq!(resolve_serve_read_auth(None, None), (false, Source::BuiltIn));
        assert_eq!(resolve_serve_read_auth(None, Some(true)), (true, Source::Config));
        assert_eq!(resolve_serve_read_auth(Some("off".into()), Some(true)), (false, Source::Env));
        assert_eq!(resolve_serve_read_auth(Some("on".into()), Some(false)), (true, Source::Env));
        assert_eq!(resolve_serve_read_auth(Some("of".into()), None), (true, Source::Env), "a typo fails closed");
    }

    /// Why: #2988.
    #[test]
    fn serve_token_keychain_reads_the_serve_block() {
        let on = crate::config::DarkmuxConfig {
            serve: Some(crate::config::ServeConfig { token_keychain: Some(true), ..Default::default() }),
            ..Default::default()
        };
        assert!(serve_token_keychain_from(&on));
        assert!(!serve_token_keychain_from(&crate::config::DarkmuxConfig::default()));
    }

    /// A wildcard bind is probed on loopback: it is a directive, never a destination.
    #[test]
    fn a_wildcard_bind_is_probed_on_loopback_not_at_the_wildcard() {
        assert_eq!(format_client_addr("0.0.0.0", 8799), "127.0.0.1:8799");
        assert_eq!(format_client_addr("::", 8799), "127.0.0.1:8799");
        assert_eq!(format_client_addr("", 8799), "127.0.0.1:8799");
        assert_eq!(format_client_addr("   ", 8799), "127.0.0.1:8799");
    }

    /// A specific bind is used verbatim.
    #[test]
    fn a_specific_bind_is_used_verbatim_and_ipv6_is_bracketed() {
        assert_eq!(format_client_addr("127.0.0.1", 8765), "127.0.0.1:8765");
        assert_eq!(format_client_addr("100.64.0.2", 8799), "100.64.0.2:8799");
        assert_eq!(format_client_addr("::1", 8799), "[::1]:8799");
        assert!(format_client_addr("::1", 8799).parse::<std::net::SocketAddr>().is_ok());
        assert_eq!(format_client_addr("localhost", 8799), "localhost:8799");
    }

    /// (#2782) The listen address keeps a wildcard; the client address does not.
    #[test]
    fn the_listen_address_keeps_a_wildcard_and_the_client_address_does_not() {
        assert_eq!(format_listen_addr("0.0.0.0", 8765), "0.0.0.0:8765");
        assert_eq!(format_listen_addr("::", 8765), "[::]:8765");
        assert_ne!(
            format_listen_addr("0.0.0.0", 8765),
            format_client_addr("0.0.0.0", 8765),
            "the two answers DIVERGE on a wildcard — that divergence is the \
             whole reason there are two functions"
        );
        for bind in ["127.0.0.1", "192.0.2.10", "::1", "localhost"] {
            assert_eq!(
                format_listen_addr(bind, 8799),
                format_client_addr(bind, 8799),
                "a specific bind is both where it listens and where a client goes: {bind}"
            );
        }
        assert_eq!(format_listen_addr("  ", 8765), "127.0.0.1:8765");
    }

    /// Runs `f` with DARKMUX_HOME pointing at a fresh temp home and the serve
    /// env cleared, restoring both after.
    fn with_isolated_home<R>(f: impl FnOnce(&std::path::Path) -> R) -> R {
        let tmp = tempfile::tempdir().unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_SERVE_PORT", "DARKMUX_SERVE_BIND"];
        let prev: Vec<_> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
            std::env::remove_var("DARKMUX_SERVE_PORT");
            std::env::remove_var("DARKMUX_SERVE_BIND");
        }
        let r = f(tmp.path());
        for (k, v) in keys.iter().zip(prev) {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        r
    }

    fn write_daemon_record(home: &std::path::Path, pid: u32, port: u16) {
        std::fs::create_dir_all(home.join("run")).unwrap();
        std::fs::write(
            home.join("run/daemon.json"),
            format!(r#"{{"pid":{pid},"host":"127.0.0.1","port":{port}}}"#),
        )
        .unwrap();
    }

    #[serial_test::serial]
    #[test]
    fn a_live_daemon_record_beats_env_and_the_default() {
        with_isolated_home(|home| {
            write_daemon_record(home, std::process::id(), 8766);
            unsafe { std::env::set_var("DARKMUX_SERVE_PORT", "8799"); }
            let ep = serve_client_endpoint();
            assert_eq!(ep.addr, "127.0.0.1:8766");
            assert_eq!(ep.port, 8766);
            assert_eq!(ep.source, ClientAddrSource::RunningDaemon { pid: std::process::id() });
            assert_eq!(serve_client_addr(), "127.0.0.1:8766");
            assert_eq!(serve_client_port(), 8766);
            assert_eq!(serve_port(), 8799, "the server-side accessor never reads the record");
        });
    }

    #[serial_test::serial]
    #[test]
    fn a_stale_daemon_record_is_ignored() {
        with_isolated_home(|home| {
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let dead = child.id();
            child.wait().unwrap();
            write_daemon_record(home, dead, 8766);
            let ep = serve_client_endpoint();
            assert_eq!(ep.addr, "127.0.0.1:8765");
            assert_eq!(ep.source, ClientAddrSource::BuiltIn);
        });
    }

    #[serial_test::serial]
    #[test]
    fn without_a_record_env_then_default_resolve_as_before() {
        with_isolated_home(|_| {
            assert_eq!(serve_client_endpoint().source, ClientAddrSource::BuiltIn);
            unsafe { std::env::set_var("DARKMUX_SERVE_PORT", "8799"); }
            let ep = serve_client_endpoint();
            assert_eq!((ep.addr.as_str(), ep.source), ("127.0.0.1:8799", ClientAddrSource::Env));
        });
    }

    /// (#2765) The client address and the bind port resolve from the same place.
    #[serial_test::serial]
    #[test]
    fn the_client_address_tracks_the_same_resolution_the_daemon_binds() {
        let k = "DARKMUX_SERVE_PORT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "8799"); }
        assert_eq!(serve_client_addr(), "127.0.0.1:8799");
        assert_eq!(serve_port(), 8799);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #3453.
    #[serial_test::serial]
    #[test]
    fn flint_bin_resolves_env_then_config_then_the_bare_name() {
        let k = "DARKMUX_FLINT_BIN";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // The bare name, or rec's install when `PATH` lacks it (#3706).
        let (built_in, src) = flint_bin_with_source();
        assert!(built_in == "rec" || built_in.ends_with("/.local/bin/rec"), "{built_in}");
        assert_eq!(src, Source::BuiltIn);
        unsafe { std::env::set_var(k, "/opt/rec/bin/rec") };
        assert_eq!(flint_bin_with_source(), ("/opt/rec/bin/rec".to_string(), Source::Env));
        unsafe { std::env::set_var(k, "bin/rec") };
        let (anchored, _) = flint_bin_with_source();
        assert!(anchored.starts_with('/') && anchored.ends_with("/bin/rec"), "{anchored}");
        #[cfg(feature = "test-support")]
        {
            unsafe { std::env::remove_var(k) };
            let cfg: DarkmuxConfig = serde_json::from_value(serde_json::json!({"engines": {"flint": {"bin": "/c/rec"}}})).unwrap();
            let _guard = set_config_for_test(cfg);
            assert_eq!(flint_bin_with_source(), ("/c/rec".to_string(), Source::Config));
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // Why: #3448.
    #[serial_test::serial]
    #[test]
    fn tensorfold_bin_resolves_env_then_config_then_the_bare_name() {
        let k = "DARKMUX_TENSORFOLD_BIN";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(tensorfold_bin_with_source(), ("tensorfold-native".to_string(), Source::BuiltIn));
        unsafe { std::env::set_var(k, "/opt/tf/bin/tensorfold-native") };
        assert_eq!(tensorfold_bin_with_source(), ("/opt/tf/bin/tensorfold-native".to_string(), Source::Env));
        unsafe { std::env::set_var(k, "bin/tensorfold-native") };
        let (anchored, _) = tensorfold_bin_with_source();
        assert!(anchored.starts_with('/') && anchored.ends_with("/bin/tensorfold-native"), "{anchored}");
        #[cfg(feature = "test-support")]
        {
            unsafe { std::env::remove_var(k) };
            let cfg: DarkmuxConfig =
                serde_json::from_value(serde_json::json!({"engines": {"tensorfold": {"bin": "/c/tensorfold-native"}}})).unwrap();
            let _guard = set_config_for_test(cfg);
            assert_eq!(tensorfold_bin_with_source(), ("/c/tensorfold-native".to_string(), Source::Config));
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}
