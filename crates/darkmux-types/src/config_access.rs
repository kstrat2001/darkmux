//! (#661) Config accessors — **THE single place setting-precedence lives**:
//! `env(DARKMUX_*) > config.json > built-in default`. Operator sovereignty
//! made structural: a reader never has to wonder where a setting came from.
//!
//! The config FILE is loaded lazily once (the `CONFIG` `OnceLock`, mirroring
//! the flow `SINK` pattern). The ENV layer is read **live per-accessor** (not
//! frozen at load) so a test `set_var` or a power-user export after first
//! load still wins — matching `resolve_machine_id`'s re-read-every-call
//! property the serial tests rely on.
//!
//! Slice 1 (#661) defines the clean-typed accessors + the precedence engine.
//! The dir accessors (path-unification, Slice 3), the boolean knobs with
//! site-specific truthy/falsy parsing (Slice 4), and `redis_url()` with the
//! Keychain split (Slice 5) land alongside their call-site migrations.

use crate::config::DarkmuxConfig;
use std::str::FromStr;
use std::sync::OnceLock;

// The loaded `config.json` (lazily, once) — production path only. Gated out of
// test / test-support builds, where `config()` is empty by construction (below).
#[cfg(not(any(test, feature = "test-support")))]
static CONFIG: OnceLock<DarkmuxConfig> = OnceLock::new();

// (#811) Test-isolation: the default-EMPTY config returned under test /
// test-support builds. Its own `OnceLock` so the `&'static` lifetime works
// without touching the production `CONFIG`.
#[cfg(any(test, feature = "test-support"))]
static EMPTY_CONFIG: OnceLock<DarkmuxConfig> = OnceLock::new();

// (#2498) The test seam: when set (via `set_config_for_test`), `config()`
// returns THIS instead of `EMPTY_CONFIG`. A raw pointer rather than a
// `Mutex<DarkmuxConfig>` because `config()` must hand back `&'static
// DarkmuxConfig` (every accessor above borrows straight off it) — an
// `AtomicPtr` swap is the cheapest way to get a `'static` reference that a
// test can also RESET, which `OnceLock` (write-once) structurally can't do.
// Each `set_config_for_test` call `Box::leak`s a fresh config; the leak is
// deliberate and test-only (bounded by the number of tests that call it, not
// by anything a real workload does). Null = "no override" = fall through to
// `EMPTY_CONFIG`, so a test that never calls `set_config_for_test` sees
// exactly the same empty config #811 always gave it.
#[cfg(any(test, feature = "test-support"))]
static CONFIG_OVERRIDE: std::sync::atomic::AtomicPtr<DarkmuxConfig> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

// (#2498) Per-THREAD install depth for the override above, which lets
// `set_config_for_test` tell two very different situations apart:
//
//   * depth > 0 — a NESTED or re-entrant install on this same thread. Legal:
//     the guard restores the pointer it displaced, so the inner scope ending
//     hands the outer override back rather than clearing it.
//   * depth == 0 with a non-null override — SOMEBODY ELSE's override is live,
//     i.e. another test thread is mid-body. `CONFIG_OVERRIDE` is process-
//     global, so that is cross-test contamination, and the setter panics on
//     it (see `set_config_for_test`) instead of silently sharing.
//
// A thread-local (not a thread id) because the guard holds a raw pointer and
// is therefore `!Send` — it cannot be dropped on a thread other than the one
// that installed it, so the counter can't be stranded.
#[cfg(feature = "test-support")]
thread_local! {
    static OVERRIDE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The config tier of `env > config.json > default`.
///
/// **Production** (`cfg(not(test, test-support))`): the operator's real
/// `~/.darkmux/config.json`, loaded lazily once. Malformed/missing → default.
///
/// **Test / test-support** (`cfg(any(test, feature = "test-support"))`):
/// EMPTY by construction — `config()` never reads the operator's real
/// `~/.darkmux/config.json`. This is clean-by-construction test isolation
/// (#811): the config tier is a process-wide `OnceLock`, so a test could never
/// reliably control its *value* anyway, and a populated real config silently
/// flaked default-assertion tests (e.g. `redis.enabled: true` re-enabled the
/// Redis sink → test records XADD'd to the real `darkmux:flow` stream; a set
/// `dirs.lab` beat the built-in default). Precedence is still fully tested
/// — `pick_*()` take explicit cfg args, and accessor tests assert the env tier
/// or the built-in default. A crate's whole test build opts in by enabling the
/// `darkmux-types/test-support` feature (a dev-dependency); no per-test call.
///
/// (#2498) The ONE exception: a `test-support` test that has explicitly opted
/// in via [`set_config_for_test`] sees that config instead, for as long as its
/// returned guard is alive. Isolation is unchanged for every test that does
/// NOT opt in — the override defaults to unset (null), so `config()` falls
/// straight back through to `EMPTY_CONFIG` exactly as before this existed.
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
    CONFIG.get_or_init(DarkmuxConfig::load_resolved)
}

/// (#2498) RAII guard returned by [`set_config_for_test`]. Restores whatever
/// the config tier pointed at BEFORE this guard installed its override —
/// `EMPTY_CONFIG` (the #811 isolation default) in the ordinary case, or the
/// enclosing override when guards are nested. Restoration happens on an
/// unwinding panic too, so a test that fails mid-assertion still can't leak
/// its override into the next test in the process. **Bind it to a named
/// variable** (`let _guard = set_config_for_test(cfg);`) — binding to `_`
/// drops it immediately at the end of that statement, which restores the
/// previous config before the rest of the test body runs. The setter is
/// `#[must_use]`, so a bare `set_config_for_test(cfg);` statement is a lint,
/// not a silently-vacuous test.
///
/// Holding a raw pointer makes this `!Send` by construction: the guard is
/// dropped on the thread that installed it, which is what keeps the
/// per-thread nesting depth honest.
///
/// **Serialization is a property of the whole test BINARY, not of your test.**
/// This is process-global state (one `AtomicPtr`, same as every env-var
/// mutation test in this module already touches process-global `std::env`),
/// and `serial_test::serial` only coordinates among *annotated* tests —
/// an un-annotated `#[test]` runs freely in libtest's thread pool and will
/// happily read whatever config tier happens to be installed. So:
///
/// * the test that calls this MUST carry `#[serial_test::serial]`, **and**
/// * every other test in the same binary that reads a field this override
///   sets must carry it too, or be provably indifferent to that field.
///
/// The second half isn't compile-enforced. What IS enforced: a second
/// concurrent writer panics loudly (see [`set_config_for_test`]) rather than
/// silently sharing the tier, and this module's
/// `zz_config_tier_is_empty_for_a_test_that_never_opts_in` fails if an
/// override is ever left installed process-wide.
#[cfg(feature = "test-support")]
pub struct ConfigOverrideGuard {
    /// The pointer this guard displaced — null in the ordinary
    /// (non-nested) case. `Drop` restores THIS rather than storing null, so
    /// an inner guard going out of scope can't clobber a still-live outer
    /// override (which would silently drop the test back to `EMPTY_CONFIG`
    /// mid-body and read as "the seam is broken").
    prev: *mut DarkmuxConfig,
}

#[cfg(feature = "test-support")]
impl Drop for ConfigOverrideGuard {
    fn drop(&mut self) {
        CONFIG_OVERRIDE.store(self.prev, std::sync::atomic::Ordering::SeqCst);
        // `try_with`, not `with`: a guard dropped during thread teardown must
        // not panic on an already-destroyed TLS slot.
        let _ = OVERRIDE_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// (#2498) Test seam: redirect the config tier to `cfg` for the lifetime of
/// the returned guard. `#[cfg(feature = "test-support")]` only (NOT plain
/// `cfg(test)`) — matching the issue's own proposed shape, and keeping this
/// callable from a DEPENDENT crate's tests (e.g. `darkmux-doctor`'s), which
/// opt in via the `test-support` feature on their `darkmux-types` dev-dep
/// the same way they already opt into the empty-config default.
///
/// Defaults to unset: a test that never calls this still sees the #811 empty
/// config, unchanged. See [`ConfigOverrideGuard`] for the leak/panic/binding
/// discipline this requires from the caller.
///
/// # Panics
///
/// If another THREAD's override is already installed. `CONFIG_OVERRIDE` is
/// process-global and `serial_test::serial` only coordinates among annotated
/// tests, so two concurrent writers would otherwise silently share the config
/// tier — the second one's assertions reading the first one's config. That is
/// contamination, and it fails loudly at the second writer rather than as a
/// baffling assertion somewhere downstream. Nested/re-entrant guards on ONE
/// thread are legal and do NOT panic (each restores what it displaced).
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
    // `Box::into_raw` — the deliberate, test-only leak: `config()` hands out
    // `&'static DarkmuxConfig`, so this allocation is never freed. Bounded by
    // the number of tests that opt in, not by anything a real workload does.
    let leaked: *mut DarkmuxConfig = Box::into_raw(Box::new(cfg));
    let prev = CONFIG_OVERRIDE.swap(leaked, std::sync::atomic::Ordering::SeqCst);
    OVERRIDE_DEPTH.with(|d| d.set(depth + 1));
    ConfigOverrideGuard { prev }
}

/// Read an env var, **trimmed**, returning `None` when unset or
/// empty/whitespace-only. Trimming (not just empty-filtering) matches the
/// prior per-call-site behavior several resolvers had (`PathBuf::from(p.trim())`)
/// and is strictly forgiving everywhere this feeds — paths, ids, and numeric
/// parses all want surrounding whitespace gone. The single env-read idiom.
pub(crate) fn env_str(key: &str) -> Option<String> {
    #[cfg(any(test, feature = "test-support"))]
    crate::env_audit::audit_env_read(key);
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Precedence for a string setting: `env > config.json field > built-in
/// default`. Pure + testable (the `cfg`/`default` are passed in, not read
/// from the global) so precedence is unit-tested without the load-once
/// `CONFIG`. An **empty/whitespace config string is treated as unset** (falls
/// through), mirroring `env_str` — so a visible-but-blank field like
/// `"radio": { "answerer_profile": "" }` the operator hasn't filled in defers
/// to the env/built-in tier rather than stamping an empty value.
fn pick_string(env_key: &str, cfg: Option<&str>, default: Option<&str>) -> Option<String> {
    env_str(env_key)
        .or_else(|| cfg.filter(|s| !s.trim().is_empty()).map(str::to_string))
        .or_else(|| default.map(str::to_string))
}

/// Precedence for a parseable (numeric) setting. A set-but-unparseable env
/// var falls through here; every preflight refuses it and doctor fails it
/// (`crate::numeric_env`, which lists every var read through this).
fn pick_parsed<T: FromStr + Copy>(env_key: &str, cfg: Option<T>, default: Option<T>) -> Option<T> {
    env_str(env_key)
        .and_then(|s| s.parse::<T>().ok())
        .or(cfg)
        .or(default)
}

/// (#2165) Which tier of `env > config.json > built-in default` a resolved
/// setting's value actually came from — the provenance half of "the operator
/// never has to wonder where a decision came from" (#44). Every accessor
/// below has a name-matched `<accessor>_with_source()` sibling that returns
/// this alongside the value, for the record/envelope/doctor surfaces that
/// need to SHOW the tier, not just resolve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    Config,
    Env,
}

impl Source {
    /// The wire string this tier renders as everywhere a record/envelope/
    /// doctor row names it: `"built-in"` | `"config"` | `"env"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::BuiltIn => "built-in",
            Source::Config => "config",
            Source::Env => "env",
        }
    }
}

/// `pick_string`'s sibling that also reports WHICH tier won. Pure + testable
/// like `pick_string` — the only difference is the second return value.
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

/// `pick_parsed`'s sibling that also reports WHICH tier won. Pure + testable
/// like `pick_parsed` — the only difference is the second return value.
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

/// The **override tier** for a directory setting: `env > config tier
/// (tilde-expanded)`, or `None` when neither is set. The caller then supplies
/// its own default. `env` is the already-empty-filtered `env_str` output, used
/// raw (the shell expands `~`); the config tier is tilde-expanded (operators
/// hand-write `~/...`) and an empty/whitespace value falls through. Pure +
/// testable — the reusable spine of every dir accessor (#661 Slice 3).
fn pick_dir_override(env: Option<String>, cfg: Option<&str>) -> Option<std::path::PathBuf> {
    if let Some(s) = env {
        return Some(std::path::PathBuf::from(s));
    }
    cfg.filter(|s| !s.trim().is_empty())
        .map(crate::paths::expand_tilde)
}

/// Precedence for a **directory** setting: `env > config tier (tilde-expanded) > built-in default`.
/// `pick_dir_override` plus a lazy default closure (some dirs derive their
/// default from HOME/root). Pure + testable.
fn pick_dir(
    env: Option<String>,
    cfg: Option<&str>,
    default: impl FnOnce() -> std::path::PathBuf,
) -> std::path::PathBuf {
    pick_dir_override(env, cfg).unwrap_or_else(default)
}

// ── Identity / provenance ──
/// `DARKMUX_MACHINE_ID > config.machine_id`. The hostname fallback stays in
/// `resolve_machine_id` (the write-time caller), so this returns `None` when
/// neither layer is set.
pub fn machine_id() -> Option<String> {
    machine_id_with_source().0
}

/// [`machine_id`] plus WHICH tier resolved it (#2924). `Source::BuiltIn` with
/// a `None` value means neither tier is set, and the caller's hostname
/// fallback applies — `darkmux_flow::resolve_machine_id_with_source` names
/// that tier itself.
pub fn machine_id_with_source() -> (Option<String>, Source) {
    pick_string_with_source("DARKMUX_MACHINE_ID", config().machine_id.as_deref(), None)
}

// ── Enum-typed settings (#2947) ──
/// Resolve a registered enum setting through the live tiers: `env >
/// config.json > shipped`. An unregistered value at either written tier is
/// a [`BadEnumValue`](crate::config_enum::BadEnumValue), never a fallback.
/// The token is canonical (trimmed, lowercase). See `config_enum`.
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

/// [`resolve_enum_token`], typed. `T` must be the enum the entry was
/// registered with ([`EnumSetting::of`](crate::config_enum::EnumSetting::of)
/// takes the table from `T`, so a token that resolved is one `T` parses).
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

// ── Fleet position (#933) ──
/// The machine's declared fleet position,
/// `env(DARKMUX_FLEET_MODE) > config.fleet.mode > standalone`. An
/// unrecognized token is an error naming the value, where it was set, and
/// the valid values (#2947); it is no longer read as `standalone`.
pub fn fleet_mode() -> Result<crate::config::FleetMode, crate::config_enum::BadEnumValue> {
    fleet_mode_with_source().map(|(v, _)| v)
}

/// [`fleet_mode`] plus WHICH tier resolved it.
pub fn fleet_mode_with_source(
) -> Result<(crate::config::FleetMode, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("fleet.mode")
}

/// The declared fleet position as it is stated on the wire (card, presence
/// beat, `machine.telemetry`): [`fleet_mode`], with a bad `fleet.mode` value
/// stated as `Unknown` instead of an error. The one place the three wire
/// surfaces read the declared mode from.
pub fn declared_fleet_mode() -> crate::config::DeclaredFleetMode {
    fleet_mode().map_or(crate::config::DeclaredFleetMode::Unknown, Into::into)
}

/// (#3022) `fleet.defaults.radio.answerer_profile`: the `<profile>@<machine>`
/// the fleet hub hands to machines with no answering seat of their own.
/// Config only (there is no env tier: the value is what this machine's card
/// states to the fleet). `None` when unset or empty. Read this only when
/// this machine declares `hub`; the card carries it only then.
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

// ── Fleet work submission (#2916) ──
/// The identity provider `init` writes and an absent `fleet.identity.provider`
/// resolves to.
pub const FLEET_IDENTITY_PROVIDER_DEFAULT: &str = "tailscale";
/// (#2916 stage 2) The busy policy `init` writes and an absent
/// `fleet.busy_policy` resolves to.
pub const FLEET_BUSY_POLICY_DEFAULT: &str = "refuse";

/// (#2916 stage 2) What the fleet listener does with a job whose seat is
/// busy: `env(DARKMUX_FLEET_BUSY_POLICY) > config.fleet.busy_policy >
/// "refuse"`. An unregistered value is an error (#2947), never read as
/// `refuse`: the listener refuses to start on it.
pub fn fleet_busy_policy() -> Result<crate::config::BusyPolicy, crate::config_enum::BadEnumValue> {
    resolve_enum("fleet.busy_policy").map(|(v, _)| v)
}

/// The work-submission listener's built-in port: one above the viewer's
/// 8765, which `tailscale serve` owns on the overlay side of a hub.
pub const FLEET_LISTENER_PORT_DEFAULT: u16 = 8766;

/// The identity provider, `config.fleet.identity.provider > "tailscale"`.
/// Deliberately NO env tier: which network vouches for a connecting machine
/// is security-bearing, and a per-shell override of it would be one more way
/// to change the check without a trace in the file. An unrecognized value is
/// an error (#2947); the provider factory refuses on it, and no provider
/// means every submission is refused.
pub fn fleet_identity_provider(
) -> Result<crate::config::IdentityProvider, crate::config_enum::BadEnumValue> {
    resolve_enum("fleet.identity.provider").map(|(v, _)| v)
}

/// The provider's command-line tool, `config.fleet.identity.bin`, when set.
pub fn fleet_identity_bin() -> Option<String> {
    config()
        .fleet
        .as_ref()
        .and_then(|f| f.identity.as_ref())
        .and_then(|i| i.bin.clone())
        .filter(|s| !s.trim().is_empty())
}

/// Whether `darkmux serve` opens the work-submission listener,
/// `env(DARKMUX_FLEET_LISTENER_ENABLED) > config.fleet.listener.enabled > false`.
pub fn fleet_listener_enabled() -> bool {
    fleet_listener_enabled_with_source().0
}

/// [`fleet_listener_enabled`] plus WHICH tier resolved it.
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

/// The work-submission port, `env(DARKMUX_FLEET_LISTENER_PORT) >
/// config.fleet.listener.port > 8766`. A SENDER dials the target's roster
/// host on this same resolved port: the fleet uses one port.
pub fn fleet_listener_port() -> u16 {
    fleet_listener_port_with_source().0
}

/// [`fleet_listener_port`] plus WHICH tier resolved it.
pub fn fleet_listener_port_with_source() -> (u16, Source) {
    let cfg = config().fleet.as_ref().and_then(|f| f.listener.as_ref()).and_then(|l| l.port);
    let (v, src) = pick_parsed_with_source("DARKMUX_FLEET_LISTENER_PORT", cfg, Some(FLEET_LISTENER_PORT_DEFAULT));
    (v.unwrap_or(FLEET_LISTENER_PORT_DEFAULT), src)
}

// ── External tooling ──
pub fn lms_bin() -> String {
    lms_bin_with_source().0
}
/// `lms_bin`'s sibling that also reports WHICH tier resolved it (#2149) —
/// `darkmux doctor`'s "lms binary" row names the tier so an operator whose
/// `config.lms_bin` is set doesn't have to guess why the row differs from a
/// bare `lms` lookup.
///
/// (#2533) A relative value that names a path (`./bin/lms`, `bin/lms`) is
/// anchored here to this process's working directory, so the string every
/// consumer gets is absolute. Every `lms` spawn pins its cwd to `/` (#1863)
/// and `std::process` does `chdir` before `exec`, so a relative program
/// path would otherwise resolve against `/` at spawn time while
/// `darkmux doctor` resolved it against the process cwd and said PASS.
/// Anchoring once, in the one accessor both read, makes them agree. A bare
/// name (`lms`) stays a `PATH` lookup.
pub fn lms_bin_with_source() -> (String, Source) {
    let (v, s) = pick_string_with_source("DARKMUX_LMS_BIN", config().lms_bin.as_deref(), Some(LMS));
    // (#3266) The bare name asks for a lookup, whichever tier set it (`init`
    // writes `"lms_bin": "lms"` visibly), so the lookup's fallback applies to
    // it; a path is used as given.
    let v = v.filter(|v| v != LMS).unwrap_or_else(|| default_lms_bin(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref()));
    let cwd = std::env::current_dir().ok();
    (anchor_program_path(v, cwd.as_deref()), s)
}

/// The bare name `lms` is looked up (see [`default_lms_bin`]).
const LMS: &str = "lms";

/// (#3448) The Tensorfold server binary,
/// `env(DARKMUX_TENSORFOLD_BIN) > config.engines.tensorfold.bin > "tensorfold-native"`
/// (a `PATH` lookup), and which tier resolved it, for doctor's row. A
/// relative path is anchored to this process's working directory, as
/// [`lms_bin_with_source`] does, so a spawn and doctor agree.
pub fn tensorfold_bin_with_source() -> (String, Source) {
    let cfg = config().engines.as_ref().and_then(|e| e.tensorfold.as_ref()).and_then(|t| t.bin.as_deref());
    let (v, s) = pick_string_with_source("DARKMUX_TENSORFOLD_BIN", cfg, Some(TENSORFOLD_BIN));
    let cwd = std::env::current_dir().ok();
    (anchor_program_path(v.unwrap_or_else(|| TENSORFOLD_BIN.to_string()), cwd.as_deref()), s)
}

/// [`tensorfold_bin_with_source`]'s value.
pub fn tensorfold_bin() -> String {
    tensorfold_bin_with_source().0
}

/// The name Tensorfold installs its server binary under.
const TENSORFOLD_BIN: &str = "tensorfold-native";

/// (#3453) rec, the command darkmux asks about the Flint engine it starts
/// servers for (`rec --version`, `rec status`, and `rec auth token` when a
/// dispatch uses rec's own server, #3574),
/// `env(DARKMUX_FLINT_BIN) > config.engines.flint.bin > "rec"` (a `PATH`
/// lookup, falling back to rec's install, #3706), and which tier resolved
/// it. Anchored like [`tensorfold_bin_with_source`]. The server darkmux runs
/// is rec's own `rec-mlx`, found in rec's install, never configured.
pub fn flint_bin_with_source() -> (String, Source) {
    let cfg = config().engines.as_ref().and_then(|e| e.flint.as_ref()).and_then(|t| t.bin.as_deref());
    let (v, s) = pick_string_with_source("DARKMUX_FLINT_BIN", cfg, Some(FLINT_BIN));
    // The bare name asks for a lookup, whichever tier set it; a path is used
    // as given (the same rule as `lms`, #3266).
    let v = v.filter(|v| v != FLINT_BIN).unwrap_or_else(|| default_flint_bin(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref()));
    let cwd = std::env::current_dir().ok();
    (anchor_program_path(v, cwd.as_deref()), s)
}

/// [`flint_bin_with_source`]'s value.
pub fn flint_bin() -> String {
    flint_bin_with_source().0
}

/// The name rec installs its command under.
const FLINT_BIN: &str = "rec";

/// (#3706) The bare `rec`, looked up as [`default_lms_bin`] looks up `lms`,
/// with rec's own install location (`~/.local/bin/rec`, where rec's installer
/// links its command) as the fallback. A daemon started by launchd has no
/// `~/.local/bin` on its `PATH`, and read every Flint profile as
/// `engine_unavailable` while a shell found rec.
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

/// (#3266) The bare `lms`, looked up: the bare name when it is on `path_var`, else
/// LM Studio's own install (`~/.lmstudio/bin/lms`, where `lms bootstrap`
/// puts it) when that exists, else the bare name so the failure names the
/// tool. LM Studio adds its `PATH` line to `~/.zshrc`, which a daemon started
/// by launchd or a `zsh -lc` login shell never reads; such a process read LM
/// Studio as unreachable while a shell found it (the same split #2916 fixed
/// for `tailscale`).
fn default_lms_bin(path_var: Option<&std::ffi::OsStr>, home: Option<&std::path::Path>) -> String {
    bare_or_installed(LMS, ".lmstudio/bin/lms", path_var, home)
}

/// Joins a relative, path-bearing program value onto `cwd`; an absolute
/// path, a bare name, or a missing `cwd` passes through unchanged. Pure, so
/// the rule is testable without touching the process cwd.
fn anchor_program_path(value: String, cwd: Option<&std::path::Path>) -> String {
    // `Path::join` with an absolute argument returns that argument, so an
    // absolute value needs no separate branch.
    match cwd {
        Some(cwd) if value.contains('/') => cwd.join(&value).to_string_lossy().into_owned(),
        _ => value,
    }
}
/// (#316) The raw `default_engine` value and the tier it came from:
/// `env(DARKMUX_DEFAULT_ENGINE) > config.default_engine > lmstudio`. Raw,
/// because whether it names a real engine depends on `profiles.json`:
/// [`crate::default_engine::resolve`] decides that, and refuses a value it
/// cannot use.
pub fn default_engine() -> String {
    default_engine_with_source().0
}
/// [`default_engine`] and the tier it came from.
pub fn default_engine_with_source() -> (String, Source) {
    let (v, s) = pick_string_with_source(
        "DARKMUX_DEFAULT_ENGINE",
        config().default_engine.as_deref(),
        Some(crate::default_engine::LMSTUDIO),
    );
    (v.unwrap(), s)
}

/// The LMStudio **base** URL (`scheme://host:port`), resolving
/// `env(DARKMUX_LMSTUDIO_URL) > config.lmstudio_url > http://localhost:1234`.
/// Callers append their endpoint path: `/v1/chat/completions`
/// (`phase_review::lmstudio_chat_url`) and `/v1/models` (the `dispatch_internal`
/// model probe).
///
/// (#661 Slice 4) `DARKMUX_LMSTUDIO_URL` is the **base** URL — a clean pre-1.0
/// break from its prior "full chat-completions URL" meaning, so the chat
/// narrator + the probe share one config value, each appending its own path.
pub fn lmstudio_url() -> String {
    lmstudio_url_with_source().0
}
/// `lmstudio_url` plus WHICH tier resolved it.
pub fn lmstudio_url_with_source() -> (String, Source) {
    // Trim a trailing `/` so a caller's `/v1/...` suffix can't double up — an
    // operator base of `http://host:1234/` is a common slip.
    let (value, source) = pick_string_with_source(LMSTUDIO_URL_ENV, config().lmstudio_url.as_deref(), Some(LMSTUDIO_URL_DEFAULT));
    (value.unwrap_or_else(|| LMSTUDIO_URL_DEFAULT.to_string()).trim_end_matches('/').to_string(), source)
}

/// The env var over `lmstudio_url`.
pub const LMSTUDIO_URL_ENV: &str = "DARKMUX_LMSTUDIO_URL";

/// The built-in `lmstudio_url`: LM Studio's own default server address.
pub const LMSTUDIO_URL_DEFAULT: &str = "http://localhost:1234";

/// (#3827) `lmstudio_url` as an operator problem when it cannot be dialed
/// as written: where it was set and the form it takes.
pub fn lmstudio_url_problem() -> Option<crate::config_enum::InvalidSetting> {
    let (value, source) = lmstudio_url_with_source();
    lmstudio_url_problem_of(&value, source)
}
/// [`lmstudio_url_problem`] for `value` from `source`: a problem unless it
/// is `scheme://host[:port]` with a host after the scheme and any userinfo
/// ([`crate::endpoint::url_host`], the reading every model call's port and
/// host come from). The host ends at the first `/`, so the trailing `/` the
/// resolver trims never changes the answer: a value is judged the same typed
/// or resolved. The value is never quoted: a URL may carry credentials.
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

/// Whether `url` is a non-empty `scheme://` followed by a host.
fn is_dialable_base_url(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| !scheme.is_empty()) && crate::endpoint::url_host(url).is_some()
}

// ── Redis (non-secret bits; password + URL assembly land in Slice 5) ──
pub fn redis_stream() -> String {
    let cfg = config().redis.as_ref().and_then(|r| r.stream.as_deref());
    pick_string("DARKMUX_REDIS_STREAM", cfg, Some("darkmux:flow")).unwrap()
}
/// Redis stream retention for `XADD MAXLEN ~ N`. `0` carries the operator's
/// "unbounded" intent — the `0 → None` translation the XADD path needs stays
/// at the flow call site (Slice 5); this is a plain value provider.
///
/// (#1715) The built-in tier is [`crate::config::DEFAULT_REDIS_MAXLEN`], the
/// same constant `with_defaults()` writes — so the two paths an untouched
/// machine can reach this number by cannot drift apart.
pub fn redis_maxlen() -> usize {
    let cfg = config().redis.as_ref().and_then(|r| r.maxlen);
    pick_parsed("DARKMUX_REDIS_MAXLEN", cfg, Some(crate::config::DEFAULT_REDIS_MAXLEN)).unwrap()
}

/// The hub's machine-telemetry stream: the work stream's name plus
/// `:telemetry`, so it follows `redis.stream` (and a test's stream override)
/// without a second name to keep in step. (#2101)
pub fn redis_telemetry_stream() -> String {
    format!("{}{REDIS_TELEMETRY_STREAM_SUFFIX}", redis_stream())
}

/// What [`redis_telemetry_stream`] appends to the work stream's name.
pub const REDIS_TELEMETRY_STREAM_SUFFIX: &str = ":telemetry";

/// Retention of [`redis_telemetry_stream`] (`XADD MAXLEN ~ N`); `0` carries
/// the operator's "unbounded" intent, as for [`redis_maxlen`]. (#2101)
pub fn redis_telemetry_maxlen() -> usize {
    let cfg = config().redis.as_ref().and_then(|r| r.telemetry_maxlen);
    pick_parsed(
        "DARKMUX_REDIS_TELEMETRY_MAXLEN",
        cfg,
        Some(crate::config::DEFAULT_REDIS_TELEMETRY_MAXLEN),
    )
    .unwrap()
}

// The non-secret connection bits for the config-assembled Redis URL (#661
// Slice 5). CONFIG-ONLY — there is no per-field env var; the env path to
// configure Redis is the full `DARKMUX_REDIS_URL` (tier-1 of `flow::redis_url`).
// The password is NEVER here — it comes from the macOS Keychain.

/// The Redis feature gate (`config.redis.enabled`). `false`/absent → no
/// config-assembled Redis (the env `DARKMUX_REDIS_URL` can still enable it).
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

// ── Audit (hash-chained sink #163; feature block gated by `enabled`) ──
/// Audit-dir OVERRIDE: `env(DARKMUX_AUDIT_DIR) > config.audit.dir`
/// (tilde-expanded), or `None` when neither is set — the caller applies its
/// `~/.darkmux/audit` default. Mirrors the other dir-override accessors so an
/// operator who sets `audit.dir` in `config.json` is honored, not ignored.
pub fn audit_dir_override() -> Option<std::path::PathBuf> {
    pick_dir_override(
        env_str("DARKMUX_AUDIT_DIR"),
        config().audit.as_ref().and_then(|a| a.dir.as_deref()),
    )
}
/// Whether the AuditFileSink is enabled, per the documented precedence
/// `env(DARKMUX_AUDIT_DIR) > config.audit.enabled`: the historical
/// enable-by-presence of `DARKMUX_AUDIT_DIR`, OR `config.audit.enabled`. There
/// is deliberately no `DARKMUX_AUDIT_ENABLED` env var — the env path to enable
/// audit is setting the dir (preserves the pre-config behavior).
pub fn audit_enabled() -> bool {
    env_str("DARKMUX_AUDIT_DIR").is_some()
        || config().audit.as_ref().and_then(|a| a.enabled).unwrap_or(false)
}

// ── GitHub CLI verb allowlist (#1685) ──
/// Whether the `gh`-verb allowlist gate is active at all. `env(DARKMUX_CMD_ENABLED)`
/// truthy (`1`/`true`/`yes`/`on`, case-insensitive) > `config.cmd.enabled` >
/// `false` — fail closed: darkmux never runs an operator-authored panel verb
/// that shells out to the operator's own `gh` unless this is explicitly
/// turned on. See `CmdConfig`'s own doc for the feature this gates.
pub fn cmd_enabled() -> bool {
    if let Some(s) = env_str("DARKMUX_CMD_ENABLED") {
        // (#2774 round-3 C7) One vocabulary, shared with the opt-OUT
        // family and with `darkmux config set` — see `parse_bool_token`.
        // `unwrap_or(false)` is what makes this the FAIL-CLOSED half:
        // an unrecognized token leaves a gated feature off. Behavior is
        // unchanged from the hand-rolled `matches!` this replaces (same
        // truthy set, same case-insensitivity, same fallback).
        return parse_bool_token(&s).unwrap_or(false);
    }
    config().cmd.as_ref().and_then(|g| g.enabled).unwrap_or(false)
}
/// The allowlisted verb names. `env(DARKMUX_CMD_ALLOWED)` (comma-separated,
/// trimmed, empty entries dropped) > `config.cmd.allowed` > empty — nothing
/// is allowed by default even once `cmd_enabled()` is true; the allowlist
/// itself is opt-in per verb, not implied by the gate alone.
pub fn cmd_allowed_verbs() -> Vec<String> {
    if let Some(s) = env_str("DARKMUX_CMD_ALLOWED") {
        return s.split(',').map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect();
    }
    config().cmd.as_ref().and_then(|g| g.allowed.clone()).unwrap_or_default()
}
/// Whether `verb` may run right now — the gate is enabled AND `verb` is
/// named in the allowlist. Fails closed on either count.
pub fn cmd_allowed(verb: &str) -> bool {
    cmd_enabled() && cmd_allowed_verbs().iter().any(|v| v == verb)
}

// ── Paired client apps (`darkmux client serve`, CONFIG 2.7) ──
/// The profiles a paired client app may run on, against `cfg`:
/// `env(DARKMUX_CLIENTS_PROFILES)` (comma-separated, trimmed, empty entries
/// dropped) > `cfg.clients.profiles` > `None`. `None` means no list: the
/// listener allows any local profile (one whose work stays on this machine);
/// a hosted one only when listed. The `_in`
/// form exists because the listener reads `config.json` FRESH on every work
/// request (the process-wide [`config`] tier is read once), the same way the
/// fleet listener reads its allow-list.
pub fn clients_profiles_in(cfg: &DarkmuxConfig) -> Option<Vec<String>> {
    clients_profiles_with_source_in(cfg).0
}
/// [`clients_profiles_in`] and the tier that set it (unset is built-in).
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
/// Whether a paired app may start a live preview, against `cfg`:
/// `env(DARKMUX_CLIENTS_PREVIEW_ENABLED)` > `cfg.clients.preview.enabled` >
/// `false`. Fail closed: an unrecognized env token leaves previews off. A
/// preview runs the workspace's own code (in a sandbox with network
/// access, #3456, #3112), which is why it is off by default.
pub fn clients_preview_enabled_in(cfg: &DarkmuxConfig) -> bool {
    clients_preview_enabled_with_source_in(cfg).0
}
/// [`clients_preview_enabled_in`] and the tier that set it.
fn clients_preview_enabled_with_source_in(cfg: &DarkmuxConfig) -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_CLIENTS_PREVIEW_ENABLED") {
        return (parse_bool_token(&s).unwrap_or(false), Source::Env);
    }
    match cfg.clients.as_ref().and_then(|c| c.preview.as_ref()).and_then(|p| p.enabled) {
        Some(on) => (on, Source::Config),
        None => (false, Source::BuiltIn),
    }
}
/// (#3560) `clients.remote` against `cfg` (a `config.json` read fresh), the
/// env tier still live: `env(DARKMUX_CLIENTS_REMOTE)` > config > `off`. An
/// unregistered value is refused (contract 9), never read as `off`.
pub fn clients_remote_with_source_in(
    cfg: &DarkmuxConfig,
) -> Result<(crate::config::ClientsRemote, Source), crate::config_enum::BadEnumValue> {
    let setting = crate::config_enum::setting("clients.remote").expect("clients.remote is registered");
    let (token, source) = crate::config_enum::resolve_in(setting, cfg, env_str)?;
    let value = <crate::config::ClientsRemote as crate::config_enum::ConfigEnum>::from_token(token)
        .expect("a resolved token is a token of the registered enum");
    Ok((value, source))
}

/// (#3560) `clients.remote` against this process's config tier.
pub fn clients_remote() -> Result<crate::config::ClientsRemote, crate::config_enum::BadEnumValue> {
    clients_remote_with_source().map(|(v, _)| v)
}

/// [`clients_remote_with_source_in`] against this process's config tier,
/// for `darkmux doctor`.
pub fn clients_remote_with_source(
) -> Result<(crate::config::ClientsRemote, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("clients.remote")
}

/// The built-in `clients.preview.idle_minutes`.
pub const CLIENTS_PREVIEW_IDLE_MINUTES_DEFAULT: u64 = 15;
/// (#3459) How many minutes a live preview may go without an app asking
/// about it (a start or a status) before `client serve` stops it, against
/// `cfg`: `env(DARKMUX_CLIENTS_PREVIEW_IDLE_MINUTES)` >
/// `cfg.clients.preview.idle_minutes` > 15. `0` means never. Read fresh by
/// each idle check, so `darkmux config set` applies without a restart.
pub fn clients_preview_idle_minutes_in(cfg: &DarkmuxConfig) -> u64 {
    clients_preview_idle_minutes_with_source_in(cfg).0
}
/// [`clients_preview_idle_minutes_in`] and the tier that set it.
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
/// (#3544) The developer team that signs Mux Bot: the built-in
/// `clients.pairing.verified_teams`.
pub const CLIENTS_PAIRING_VERIFIED_TEAMS_DEFAULT: &[&str] = &["5LDXYW8B6T"];
/// (#3544) The teams whose signed Mux Bot pairs on this machine with no
/// dialog, against `cfg`: `env(DARKMUX_CLIENTS_PAIRING_VERIFIED_TEAMS)`
/// (comma-separated, trimmed, empty entries dropped) >
/// `cfg.clients.pairing.verified_teams` > Mux Bot's team. Empty: none.
pub fn clients_pairing_verified_teams_in(cfg: &DarkmuxConfig) -> Vec<String> {
    clients_pairing_verified_teams_with_source_in(cfg).0
}
/// [`clients_pairing_verified_teams_in`] and the tier that set it.
fn clients_pairing_verified_teams_with_source_in(cfg: &DarkmuxConfig) -> (Vec<String>, Source) {
    if let Some(s) = env_str("DARKMUX_CLIENTS_PAIRING_VERIFIED_TEAMS") {
        return (s.split(',').map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect(), Source::Env);
    }
    match cfg.clients.as_ref().and_then(|c| c.pairing.as_ref()).and_then(|p| p.verified_teams.clone()) {
        Some(list) => (list, Source::Config),
        None => (CLIENTS_PAIRING_VERIFIED_TEAMS_DEFAULT.iter().map(|t| t.to_string()).collect(), Source::BuiltIn),
    }
}
/// (#3544) Whether an app that does not verify gets a native Allow dialog,
/// against `cfg`: `env(DARKMUX_CLIENTS_PAIRING_DIALOG)` >
/// `cfg.clients.pairing.dialog` > `true`. An unrecognized env token leaves it on.
pub fn clients_pairing_dialog_in(cfg: &DarkmuxConfig) -> bool {
    clients_pairing_dialog_with_source_in(cfg).0
}
/// [`clients_pairing_dialog_in`] and the tier that set it.
fn clients_pairing_dialog_with_source_in(cfg: &DarkmuxConfig) -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_CLIENTS_PAIRING_DIALOG") {
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match cfg.clients.as_ref().and_then(|c| c.pairing.as_ref()).and_then(|p| p.dialog) {
        Some(on) => (on, Source::Config),
        None => (true, Source::BuiltIn),
    }
}
/// [`clients_pairing_verified_teams_in`] against this process's config tier.
pub fn clients_pairing_verified_teams() -> Vec<String> {
    clients_pairing_verified_teams_in(config())
}
/// [`clients_pairing_verified_teams_in`] against this process's config tier,
/// and the tier that set it.
pub fn clients_pairing_verified_teams_with_source() -> (Vec<String>, Source) {
    clients_pairing_verified_teams_with_source_in(config())
}
/// [`clients_pairing_dialog_in`] against this process's config tier, and
/// the tier that set it.
pub fn clients_pairing_dialog_with_source() -> (bool, Source) {
    clients_pairing_dialog_with_source_in(config())
}
/// [`clients_profiles_in`] against this process's config tier.
pub fn clients_profiles() -> Option<Vec<String>> {
    clients_profiles_in(config())
}
/// [`clients_profiles`] and the tier that set it.
pub fn clients_profiles_with_source() -> (Option<Vec<String>>, Source) {
    clients_profiles_with_source_in(config())
}
/// [`clients_preview_enabled_in`] against this process's config tier, and
/// the tier that set it.
pub fn clients_preview_enabled_with_source() -> (bool, Source) {
    clients_preview_enabled_with_source_in(config())
}
/// [`clients_preview_idle_minutes_in`] against this process's config tier,
/// and the tier that set it.
pub fn clients_preview_idle_minutes_with_source() -> (u64, Source) {
    clients_preview_idle_minutes_with_source_in(config())
}

// ── (#2093) Hooks — flow-record hook sink (match → HTTP POST) ──
/// The hooks feature gate: `env(DARKMUX_HOOKS_ENABLED)` truthy
/// (`1`/`true`/`yes`/`on`, case-insensitive) > `config.hooks.enabled` >
/// `false` — fail closed, mirroring `cmd_enabled`. There is deliberately NO
/// env override for individual rules; a rule is a structured object, not a
/// scalar an env var can carry — the env tier only gates the feature as a
/// whole.
pub fn hooks_enabled() -> bool {
    if let Some(s) = env_str("DARKMUX_HOOKS_ENABLED") {
        // (#2774 round-3 C7) One vocabulary, shared with the opt-OUT
        // family and with `darkmux config set` — see `parse_bool_token`.
        // `unwrap_or(false)` is what makes this the FAIL-CLOSED half:
        // an unrecognized token leaves a gated feature off. Behavior is
        // unchanged from the hand-rolled `matches!` this replaces (same
        // truthy set, same case-insensitivity, same fallback).
        return parse_bool_token(&s).unwrap_or(false);
    }
    config().hooks.as_ref().and_then(|h| h.enabled).unwrap_or(false)
}
/// (#2093 merge-gate finding 8) Derived from the SAME root resolution
/// every other darkmux directory resolves through —
/// `paths::resolve(ForceUser)`, which honors `DARKMUX_HOME` before `~/.darkmux` — mirroring
/// `lab_dir_default`'s own doc. Before this fix, `hooks_outbox_dir`'s
/// fallback went straight to `dirs::home_dir()`, so a `DARKMUX_HOME`-
/// scoped install still wrote hook outbox files to the operator's REAL
/// `~/.darkmux/hooks` regardless — the same bug class #1585 fixed for
/// `lab_dir`, one directory over.
#[cfg(not(any(test, feature = "test-support")))]
fn hooks_outbox_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("hooks")
}

/// Test builds must never default onto the operator's real
/// `~/.darkmux/hooks` — same isolation discipline as `lab_dir_default`'s
/// own test-build variant (#994). A test that DID isolate itself (a
/// `DARKMUX_HOME` tempdir) is honored verbatim, because a test that isolated
/// itself means it.
#[cfg(any(test, feature = "test-support"))]
fn hooks_outbox_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("hooks");
    }
    resolved.root.join("hooks")
}

/// Where per-rule outbox/cursor files live: `config.hooks.outbox_dir`
/// (tilde-expanded) or the built-in default `<darkmux root>/hooks`.
/// CONFIG-ONLY — no per-field env var (see `hooks_enabled`'s doc for why).
pub fn hooks_outbox_dir() -> std::path::PathBuf {
    pick_dir(None, config().hooks.as_ref().and_then(|h| h.outbox_dir.as_deref()), hooks_outbox_dir_default)
}
/// (#2450 review) The PROVENANCE of `hooks_enabled` — `"env"`, `"config.json"`
/// or `"default"` — resolved against the SAME tiers `hooks_enabled` itself
/// reads, in the one place this project keeps precedence
/// (`darkmux_types::config_access`).
///
/// It exists because `darkmux doctor`'s `check_hooks` had grown its own second
/// copy of the ladder, and that copy asked the config tier via
/// `DarkmuxConfig::load_resolved()` directly rather than through `config()`.
/// `load_resolved()` has no #811 test seam, so the check read the operator's
/// REAL `~/.darkmux/config.json` from inside a unit test: on any machine whose
/// config carries a `hooks.enabled` key — which is EVERY machine `darkmux init`
/// has ever run on, since init writes the block visibly with `enabled: false`
/// — `check_hooks_disabled_by_default_is_pass` failed, asserting `default` and
/// getting `config.json`. CI passed only because CI has no `~/.darkmux`.
/// Proven by re-running that one test with `DARKMUX_HOME` pointed at an empty
/// root: red before, green after.
pub fn hooks_enabled_provenance() -> &'static str {
    if env_str("DARKMUX_HOOKS_ENABLED").is_some() {
        "env"
    } else if config().hooks.as_ref().and_then(|h| h.enabled).is_some() {
        "config.json"
    } else {
        "default"
    }
}

/// The configured hook rules, verbatim (raw `HookRule`s — match validation
/// and URL-loopback validation happen at `HookSink` construction, not here;
/// this accessor is a pure config-tier read). CONFIG-ONLY, same reasoning
/// as `hooks_outbox_dir`.
pub fn hooks_rules() -> Vec<crate::config::HookRule> {
    config().hooks.as_ref().and_then(|h| h.rules.clone()).unwrap_or_default()
}
/// (#2093 merge-gate finding 5) The hard cap, in MiB, on undelivered bytes
/// a single rule's outbox may hold before appends for that rule stop:
/// `env(DARKMUX_HOOKS_MAX_OUTBOX_MB)` > `config.hooks.max_outbox_mb` >
/// built-in default `256`.
pub fn hooks_max_outbox_mb() -> u64 {
    let cfg = config().hooks.as_ref().and_then(|h| h.max_outbox_mb);
    pick_parsed("DARKMUX_HOOKS_MAX_OUTBOX_MB", cfg, Some(256)).unwrap()
}
/// (#2183) Where jq hook adapters live — always `<hooks_outbox_dir>/adapters`,
/// so an operator who relocates `hooks.outbox_dir` gets their adapters
/// relocated with it. No separate config field / env var: this is a fixed
/// convention (the issue's own spec — "resolved inside
/// `~/.darkmux/hooks/adapters/`"), not an independent knob.
pub fn hooks_adapters_dir() -> std::path::PathBuf {
    hooks_outbox_dir().join("adapters")
}
/// (#2183) The wall-clock cap, in milliseconds, on one `transform`
/// evaluation (compile + run): `env(DARKMUX_HOOKS_JQ_TIMEOUT_MS)` >
/// `config.hooks.jq_timeout_ms` > built-in default `5000` (5s).
pub fn hooks_jq_timeout_ms() -> u64 {
    let cfg = config().hooks.as_ref().and_then(|h| h.jq_timeout_ms);
    pick_parsed("DARKMUX_HOOKS_JQ_TIMEOUT_MS", cfg, Some(5_000)).unwrap()
}
/// (#2183) The hard cap, in bytes, on a `transform`'s produced body:
/// `env(DARKMUX_HOOKS_JQ_MAX_OUTPUT_BYTES)` > `config.hooks.jq_max_output_bytes`
/// > built-in default `1048576` (1 MiB).
pub fn hooks_jq_max_output_bytes() -> u64 {
    let cfg = config().hooks.as_ref().and_then(|h| h.jq_max_output_bytes);
    pick_parsed("DARKMUX_HOOKS_JQ_MAX_OUTPUT_BYTES", cfg, Some(1_048_576)).unwrap()
}

// ── Serve daemon address (#2765) ──
// The daemon's port and bind address, resolved the same way everything else
// here is: `env(DARKMUX_SERVE_PORT / DARKMUX_SERVE_BIND) > config.serve.* >
// built-in default`. A `--port` / `--bind` on the command line still wins
// outright above all three — the CLI-beats-config convention.
//
// **Both the server AND every client resolve through these two functions.**
// That is the whole fix: the bug (#2765) was not that the port had no config
// tier, it was that the SERVER took its port from one place and every CLIENT
// took it from a different hardcoded literal, so the two could disagree with
// nothing reporting an error. Adding a config tier that only the server read
// would have left the asymmetry exactly where it was.

/// The built-in daemon port. Also the literal `DarkmuxConfig::with_defaults`
/// writes, so the two paths an untouched install can take — a written
/// `config.json` and no config at all — cannot disagree.
pub const SERVE_PORT_DEFAULT: u16 = 8765;

/// The built-in daemon bind address: loopback only. A non-loopback bind is
/// separately refused unless `serve.read_auth` is on with a resolved serve
/// token (`darkmux-serve`).
pub const SERVE_BIND_DEFAULT: &str = "127.0.0.1";

/// The resolved daemon port — `env(DARKMUX_SERVE_PORT) > config.serve.port >
/// 8765`.
pub fn serve_port() -> u16 {
    serve_port_with_source().0
}

/// [`serve_port`] plus WHICH tier resolved it, for `darkmux doctor`'s row.
/// One call yields both, so the number and the provenance printed next to it
/// are structurally incapable of disagreeing.
pub fn serve_port_with_source() -> (u16, Source) {
    let cfg = config().serve.as_ref().and_then(|s| s.port);
    let (v, src) = pick_parsed_with_source("DARKMUX_SERVE_PORT", cfg, Some(SERVE_PORT_DEFAULT));
    (v.unwrap_or(SERVE_PORT_DEFAULT), src)
}

/// The resolved daemon bind address — `env(DARKMUX_SERVE_BIND) >
/// config.serve.bind > 127.0.0.1`.
pub fn serve_bind() -> String {
    serve_bind_with_source().0
}

/// [`serve_bind`] plus WHICH tier resolved it.
pub fn serve_bind_with_source() -> (String, Source) {
    let cfg = config().serve.as_ref().and_then(|s| s.bind.as_deref());
    let (v, src) = pick_string_with_source("DARKMUX_SERVE_BIND", cfg, Some(SERVE_BIND_DEFAULT));
    (v.unwrap_or_else(|| SERVE_BIND_DEFAULT.to_string()), src)
}

/// The address a CLIENT ON THIS MACHINE should probe to reach the local
/// daemon — `<host>:<port>`, where the port is [`serve_port`] and the host is
/// [`serve_bind`] EXCEPT when the bind is a wildcard.
///
/// The wildcard case is the reason this is a function rather than a
/// `format!` at each call site. `0.0.0.0` and `::` are bind directives
/// ("every interface"), not destinations: connecting to `0.0.0.0` is
/// unspecified-to-hostile across platforms, so a daemon bound to all
/// interfaces is probed on loopback, which it is by definition also
/// listening on. Every other bind is used verbatim — an operator who bound
/// one specific interface meant that interface.
///
/// IPv6 literals are bracketed so the result parses as a `SocketAddr`.
pub fn serve_client_addr() -> String {
    serve_client_endpoint().addr
}

/// The port of [`serve_client_addr`]: the one a CLIENT on this machine
/// connects to. Server-side code that decides what to BIND keeps
/// [`serve_port`].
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
    /// The provenance text `darkmux doctor` prints beside the address.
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

/// THE client-side resolver: a live daemon record, else
/// `env(DARKMUX_SERVE_BIND/_PORT) > config.serve.* > built-in`.
///
/// The record comes first because the running daemon is the only authority on
/// where it bound: `darkmux serve --port N` is invisible to config, and every
/// client that resolved from config alone reported it unreachable.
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

/// The env > config > built-in tiers alone, ignoring any daemon record.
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

/// The address the daemon LISTENS on — `<bind>:<port>`, verbatim, with a
/// wildcard kept as a wildcard.
///
/// The twin of [`serve_client_addr`], and deliberately a separate function
/// because the two answer different questions and DIVERGE exactly when the
/// question matters: with `bind = 0.0.0.0` the daemon listens on every
/// interface while a local client probes loopback. Printing one under the
/// other's label is what #2765's own `serve address` row did in review —
/// it rendered `127.0.0.1:8765` for a `0.0.0.0` bind, so `0.0.0.0` appeared
/// nowhere in the output and an operator debugging "why can't the tailnet
/// reach my daemon" would read the provenance row as saying their bind had
/// not taken.
///
/// IPv6 literals are bracketed so the result parses as a `SocketAddr`; a
/// hostname bind is passed through as typed.
pub fn serve_listen_addr() -> String {
    format_listen_addr(&serve_bind(), serve_port())
}

/// Pure core of [`serve_listen_addr`] — see [`format_client_addr`] for the
/// one behavioral difference (this one does NOT collapse a wildcard).
///
/// `pub` since #2782 C5 (it was `pub(crate)`, on the reasoning that nothing
/// outside this crate builds a listen address from a bind it supplies —
/// which was false of the one caller that matters). `darkmux_serve::run`
/// receives an ALREADY-RESOLVED bind + port from `resolve_listen_addr` and
/// has to turn them into a `SocketAddr`; it was doing its own
/// `format!("{bind}:{port}")`, which produces `":::8765"` for a `::` bind
/// and `"::1:8765"` for `::1` — neither parses, so the daemon could not
/// start on a bind the rest of the codebase treats as legal
/// (`bind_requires_token("::1", false)` is `Ok`, and four #2782 surfaces
/// render `[::1]` as supported). One bracketing rule, here, rather than a
/// second spelling at the call site that can disagree with what doctor
/// prints. Its twin is `pub` for the same class of reason:
/// `darkmux_doctor::viewer_link_base` builds a client address around an
/// explicitly-passed port.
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

/// Pure core of [`serve_client_addr`] — takes the bind + port explicitly so
/// every case (wildcard v4, wildcard v6, a specific v6 literal, a hostname)
/// is table-testable without touching process env or config.
///
/// `pub` rather than `pub(crate)` since #2782: `darkmux_doctor::
/// viewer_link_base` needs the same bind-aware host for a link built
/// against an explicitly-passed port, and re-deriving it there is how the
/// hardcoded `127.0.0.1` got into that function in the first place.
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
    // Bracket a bare IPv6 literal (`::1` -> `[::1]:8765`); anything already
    // bracketed, an IPv4 literal, or a hostname is used as-is.
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(_)) => format!("[{host}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

// ── Runtime behavior ──
/// Seconds without a proof-of-work signal before the host watchdog kills a
/// dispatch's container (default 600). **`0` means UNBOUNDED** (#3074): no
/// deadline is set, the same reading every darkmux zero-knob has. The host
/// watchdog, the in-container soft warning and `darkmux doctor` all read it
/// that way.
pub fn inactivity_timeout_seconds() -> u64 {
    inactivity_timeout_seconds_with_source().0
}
/// (#2165) `inactivity_timeout_seconds` plus WHICH tier resolved it — the
/// host forwards both the value AND this tier into the container (a
/// companion `DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE` env var, mirroring
/// the value var's own forwarding) so the runtime's soft-warning stderr line
/// and any future bound-hit record can name it, not just the number.
pub fn inactivity_timeout_seconds_with_source() -> (u64, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.inactivity_timeout_seconds);
    let (v, s) = pick_parsed_with_source("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", cfg, Some(600));
    (v.unwrap(), s)
}
/// (#1276) Bounded model-load/unload phase for gestalt host-port calls —
/// consumed by `darkmux_profiles::gestalt_host::resolved_load_deadline`,
/// which wraps it into the mandatory `Deadline` every `ModelHost` mutation
/// takes. Mirrors `inactivity_timeout_seconds`' wiring exactly.
pub fn model_load_timeout_seconds() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.model_load_timeout_seconds);
    pick_parsed("DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS", cfg, Some(600)).unwrap()
}
/// (#2361, swarm finding S4-4) Bound on ONE operator-supplied shell command
/// a STEP runs — `mods.gate`'s `test_command`, `procedural.shell`'s
/// `command`. Both used to run unbounded and unregistered, so a hung suite
/// pinned the mission open and neither SIGTERM nor SIGINT could reach it.
/// Consumed by `darkmux_crew::bounded_command::configured_timeout`, which
/// turns this into the `Duration` `bounded_command::run_bounded` enforces.
/// (An earlier revision of this comment named `run_shell_bounded`, which has
/// never existed.) Mirrors [`model_load_timeout_seconds`]' wiring exactly —
/// the sibling bound on a host model load — with ONE deliberate difference:
/// `0` here means UNBOUNDED (#2310 fix-loop E2), the same reading every
/// other darkmux zero-knob has. This accessor returns the raw seconds;
/// `configured_timeout` is where `0` becomes "never fires".
pub fn step_command_timeout_seconds() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.step_command_timeout_seconds);
    pick_parsed("DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS", cfg, Some(600)).unwrap()
}
/// (#2678) Wall-clock bound, in seconds, on ONE `darkmux mission launch`
/// run — see `RuntimeBehaviorConfig::mission_wall_clock_timeout_seconds`'s
/// own doc for what this bounds and why `0` (the default) means unbounded.
/// Consumed by `mission_launch.rs::launch`, which spawns a background
/// watchdog (`crate` here is `darkmux-types`; the watchdog itself lives in
/// the `darkmux` binary crate's `launch_guard` module) ONLY when this reads
/// non-zero — a `0` reading adds no per-run background thread at all, so
/// the default configuration costs nothing.
pub fn mission_wall_clock_timeout_seconds() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.mission_wall_clock_timeout_seconds);
    pick_parsed("DARKMUX_MISSION_WALL_CLOCK_TIMEOUT_SECONDS", cfg, Some(0)).unwrap()
}
/// (#2394) How many DISPATCH-FREE steps `darkmux_crew::
/// concurrent_dispatch::run_bounded` runs at once — every step whose
/// `StepKind::seat` claims `SeatClaim::NoModel` (`procedural.shell`,
/// `procedural.noop`, `mods.gate`, `records.gather`,
/// `deliver.github_review`, the crawl planners). Resolves
/// `env(DARKMUX_DISPATCH_FREE_CONCURRENCY) >
/// config.runtime.dispatch_free_concurrency > 8`, and is deliberately a
/// SEPARATE knob from an endpoint's `limits.concurrent_calls`: that protects
/// an endpoint's rate limit, which a shell command does not have. Before this
/// existed, dispatch-free steps rode the hosted-endpoint track, and a mission
/// launch's one-at-a-time cap made six independent `procedural.shell` waits
/// run strictly one at a time.
///
/// Not unbounded, which is the tempting default. `mods.gate` runs an
/// operator-supplied `test_command` per mod; N of those at once is N test
/// suites on one machine. 8 is generous relative to the bound each of these
/// steps already has (`step_command_timeout_seconds`) without being "as
/// many as the graph happens to contain". Clamped to >= 1: a literal `0`
/// would mean "run nothing, forever".
pub fn dispatch_free_concurrency() -> u32 {
    let cfg = config().runtime.as_ref().and_then(|r| r.dispatch_free_concurrency);
    pick_parsed("DARKMUX_DISPATCH_FREE_CONCURRENCY", cfg, Some(8)).unwrap().max(1)
}
/// (#2772) How many LOCAL-MODEL dispatches
/// `darkmux_crew::concurrent_dispatch::run_local_waves` runs at once against
/// ONE resident instance — every step whose `StepKind::seat` claims
/// `SeatClaim::LocalModel`. Resolves
/// `env(DARKMUX_LOCAL_DISPATCH_CONCURRENCY) >
/// config.runtime.local_dispatch_concurrency > declared_parallel` — the
/// SAME `env` then `config.json` then built-in-default tier every other cap
/// in this file uses, with one deliberate difference: the built-in default is not a
/// literal written here. It is `declared_parallel`, the CALLER-supplied
/// value this accessor takes as its argument — the resident instance's own
/// `PARALLEL` as `lms ps --json` reports it
/// ([`crate::LoadedModel`]/[`darkmux_gestalt`]'s `ResidentFact::parallel`,
/// read fresh per wave by the caller). That is why `init` never writes
/// `runtime.local_dispatch_concurrency` — the same reasoning
/// `DarkmuxConfig::with_defaults`'s doc gives for `max_turns` and friends
/// (absent is a real behavior), and here a WRITTEN literal would freeze a
/// value that is supposed to track whatever model happens to be resident.
///
/// **Why this cap exists at all, measured (kstrat2001/darkmux#2772):** a
/// 37-unit crawl started 38 local dispatches inside a 13-second window
/// against one LMStudio instance; `lms ps --json` on that same machine
/// reported `"parallel":1` on every resident — LMStudio serves exactly ONE
/// request at a time per instance — so 1 dispatch was served and the other
/// 36 queued until 22 of them crossed the inactivity deadline and timed out.
/// Before this accessor existed, nothing bounded how many `SeatClaim::
/// LocalModel` jobs sharing one identifier `run_local_waves` fired at once
/// (see that function's own #2772 comments) — the gap that an endpoint's
/// `limits.concurrent_calls` and `dispatch_free_concurrency` each cover their
/// own seat class but never reached.
///
/// Clamped to >= 1 the same way its siblings are (a literal `0` would mean
/// "run nothing, forever") — this is ALSO the answer when `declared_parallel`
/// itself is `0` ("unknown": an unreadable `lms ps`, an older `lms` that
/// doesn't emit the field, or a resident this accessor's caller couldn't
/// find at all): the direction of caution is always "assume 1", never
/// "assume unbounded". An operator running an instance that genuinely
/// serves more than 1 request opts into raising this past the declared
/// value the ordinary way — `darkmux config set
/// runtime.local_dispatch_concurrency <n>` or the env var — same operator-
/// sovereignty shape every other cap in this file already has.
pub fn local_dispatch_concurrency(declared_parallel: u32) -> u32 {
    let cfg = config().runtime.as_ref().and_then(|r| r.local_dispatch_concurrency);
    pick_parsed("DARKMUX_LOCAL_DISPATCH_CONCURRENCY", cfg, Some(declared_parallel))
        .unwrap()
        .max(1)
}
pub fn max_turns() -> Option<u32> {
    max_turns_with_source().0
}
/// (#2165) `max_turns` plus WHICH tier resolved it.
pub fn max_turns_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_turns);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_TURNS", cfg, None)
}
pub fn max_tokens() -> Option<u32> {
    max_tokens_with_source().0
}
/// (#2165) `max_tokens` plus WHICH tier resolved it.
pub fn max_tokens_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_tokens);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_TOKENS", cfg, None)
}
/// (#1221) Per-call completion-token cap override. `None` = the runtime's
/// built-in default (`MAX_TOKENS_PER_CALL` = 10000).
pub fn max_tokens_per_call() -> Option<u32> {
    max_tokens_per_call_with_source().0
}
/// (#2165) `max_tokens_per_call` plus WHICH tier resolved it.
pub fn max_tokens_per_call_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_tokens_per_call);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", cfg, None)
}

/// (#1221) How far the model reasons between the runtime's mid-turn check-ins.
/// `None` = the runtime's built-in `REASONING_CHECKPOINT_INTERVAL` (1000).
///
/// Distinct from `max_tokens_per_call` on purpose: that one bounds an ANSWER
/// and wants to be large, this one samples a THOUGHT and wants to be small.
/// They were briefly one number, which is wrong for whichever job it is not
/// tuned for.
pub fn reasoning_checkpoint_interval_tokens() -> Option<u32> {
    reasoning_checkpoint_interval_tokens_with_source().0
}
/// (#2165) `reasoning_checkpoint_interval_tokens` plus WHICH tier resolved
/// it.
pub fn reasoning_checkpoint_interval_tokens_with_source() -> (Option<u32>, Source) {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.reasoning_checkpoint_interval_tokens);
    pick_parsed_with_source("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL", cfg, None)
}

/// (#2171) The GENERATION check-in — bounds every call that does NOT carry
/// the reasoning bound above, not just reasoning ones. `None` = the
/// runtime's built-in `GENERATION_CHECKPOINT_INTERVAL` (4000).
pub fn generation_checkpoint_interval_tokens() -> Option<u32> {
    generation_checkpoint_interval_tokens_with_source().0
}
/// (#2171 rebase onto #2165) `generation_checkpoint_interval_tokens` plus
/// WHICH tier resolved it — same `_with_source` pattern
/// `reasoning_checkpoint_interval_tokens_with_source` uses, now that #2167
/// (the sibling PR this rebases onto) has landed and the helper exists.
pub fn generation_checkpoint_interval_tokens_with_source() -> (Option<u32>, Source) {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.generation_checkpoint_interval_tokens);
    pick_parsed_with_source("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", cfg, None)
}

/// (#2190) Per-dispatch budget for intra-turn stall recoveries — how many
/// times the runtime drops a useless turn (empty `tool_calls`, or a
/// runaway-reasoning cut) and nudges before escalating out of local-tier.
/// `None` = the runtime's built-in `MAX_STALL_RECOVERIES` (2).
pub fn max_stall_recoveries() -> Option<u32> {
    max_stall_recoveries_with_source().0
}
/// (#2190) `max_stall_recoveries` plus WHICH tier resolved it.
pub fn max_stall_recoveries_with_source() -> (Option<u32>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.max_stall_recoveries);
    pick_parsed_with_source("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES", cfg, None)
}

/// Every retired or renamed setting (`config::RETIRED_SETTINGS`) whose env var is still set. The ONE refusal of
/// them is `refuse_retired_env`, called once at CLI entry; `doctor` reads this
/// list to report them. A leftover `config.json` key is judged by its value
/// instead: refused as an unknown key, or only warned about at its old default
/// (`user_files::config_check_text`, #3057).
pub fn retired_env_leftovers() -> Vec<crate::config::RetiredLeftover> {
    crate::config::retired_env_leftovers(&env_str)
}

/// `Err` when any leftover env var's policy is to refuse (its silent loss
/// would change behavior); otherwise `Ok` with the leftovers to warn about.
/// Called once at the top of the CLI's command dispatch for every command but
/// `doctor` and `config`, so no entry point starts under a setting whose loss
/// it would hide.
pub fn check_retired_env() -> Result<Vec<crate::config::RetiredLeftover>, crate::config::RetiredEnvRefusal> {
    let (refuse, warn): (Vec<_>, Vec<_>) =
        retired_env_leftovers().into_iter().partition(|l| l.policy == crate::config::LeftoverPolicy::Refuse);
    if refuse.is_empty() { Ok(warn) } else { Err(crate::config::RetiredEnvRefusal(refuse)) }
}

/// (#2916 stage 2) A concurrency cap as the number of jobs allowed at once:
/// `0` is unbounded (`usize::MAX`), anything else is itself. The one place
/// the zero-means-unbounded rule for a cap lives; the scheduler's hosted
/// track and the fleet listener's hosted seats both go through it.
pub fn jobs_at_once(cap: usize) -> usize {
    if cap == 0 {
        usize::MAX
    } else {
        cap
    }
}
// ── Radio interpreter (#1698 Packet B2) ──
// (#2914) `radio_router_profile` / `DARKMUX_RADIO_ROUTER_PROFILE` are gone:
// the ROUTING seat runs on the machine's utility model (`internal.utility`),
// never on a profile. `darkmux doctor` names a leftover env var or key.
/// The ANSWERING seat's explicit profile override. Resolves
/// `env(DARKMUX_RADIO_ANSWERER_PROFILE) > config.radio.answerer_profile >
/// unset`. `None` when unset — callers pass that straight through as
/// `DispatchOpts.profile_name: None`, which preserves the ordinary
/// `role_profiles.radio-host` > `default_profile` precedence.
pub fn radio_answerer_profile() -> Option<String> {
    pick_string("DARKMUX_RADIO_ANSWERER_PROFILE", config().radio.as_ref().and_then(|r| r.answerer_profile.as_deref()), None)
}
/// The shipped humor default. The middle of the dial on purpose: sampled on
/// the same question, anything under about 40 reads as plain, 50 is the
/// first value with a pulse, and 100 is the full persona. Objective help
/// with a little voice out of the box; `radio.humor` is the dial. (65 before 2026-08-28: the value carried over
/// from the operator's own persona override, never chosen as a default.)
pub const RADIO_HUMOR_DEFAULT: u64 = 50;

/// The RADIO persona's humor dial (0-100). Resolves
/// `env(DARKMUX_RADIO_HUMOR) > config.radio.humor > RADIO_HUMOR_DEFAULT`, clamped to
/// `0..=100` (an out-of-range operator value is clamped rather than
/// rejected — the persona template only ever renders the number as text,
/// so an out-of-range value is a cosmetic surprise, not a correctness
/// break; clamping keeps this accessor infallible like every other numeric
/// accessor in this file).
pub fn radio_humor() -> u8 {
    // `RadioConfig::humor` is stored as `u64` (see that field's own doc on
    // why — matching `config set`'s shared `Ty::Uint` parse avoids a
    // whole-config-reset hazard on an out-of-u8-range hand-edit); clamped
    // and narrowed to `u8` HERE, at the accessor, since every consumer of
    // this value (the persona substitution, the humor picker's presets)
    // only ever needs the already-validated `0..=100` range.
    let cfg = config().radio.as_ref().and_then(|r| r.humor);
    let n: u64 = pick_parsed("DARKMUX_RADIO_HUMOR", cfg, Some(RADIO_HUMOR_DEFAULT)).unwrap();
    n.min(100) as u8
}

// ── ACP process lifecycle (#1698 Packet B2 / #1684 session hygiene) ──
/// How many consecutive idle minutes `darkmux acp` waits, with no command
/// in flight, before self-exiting. (#1781) This window applies in full only
/// to a process no client ever attached a session to — the orphan case the
/// backstop exists for. Once a session has attached, the process is
/// reclaimed only at a hard ceiling of **48× this window, never less than 7
/// days** of uptime with no byte from the client, so a merely-idle editor
/// panel is never killed out from under its client. Shortening this window
/// therefore does NOT shorten that protection: the 7-day floor governs at
/// every value up to 210 (~3.5 h), which is where 48× first exceeds it;
/// above that the ceiling scales with the value (at `480`, 16 days).
/// Resolves
/// `env(DARKMUX_ACP_IDLE_EXIT_MINUTES) > config.runtime.acp_idle_exit_minutes > 30`.
/// `0` disables self-exit entirely (the "0 on a darkmux bound means
/// unbounded" rule, CLAUDE.md).
pub fn acp_idle_exit_minutes() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.acp_idle_exit_minutes);
    pick_parsed("DARKMUX_ACP_IDLE_EXIT_MINUTES", cfg, Some(30)).unwrap()
}

// ── Liveness heartbeat retention (#2653) ──
/// Retention window, in hours, for `<darkmux-home>/liveness/<pid>.log`
/// per-dispatch heartbeat files (`darkmux_types::dispatch_liveness`) — a
/// file older than this is pruned the next time any dispatch writes a
/// marker. Resolves `env(DARKMUX_LIVENESS_RETENTION_HOURS) >
/// config.runtime.liveness_retention_hours > 168` (7 days). This is the
/// doctor-facing / operator-visible reader; `dispatch_liveness`'s own prune
/// pass resolves the SAME precedence through its own minimal raw peek
/// rather than calling this function — see that module's doc for why (it
/// must work before config/Redis/audit/flow are touched).
pub fn liveness_retention_hours() -> u64 {
    liveness_retention_hours_with_source().0
}

/// (#2653 MUST FIX 2) `liveness_retention_hours` plus WHICH tier resolved
/// it — the doctor row's provenance string, made structurally impossible to
/// disagree with the number next to it (they now come from the same call).
///
/// The `config.json` half falls back to `dispatch_liveness`'s own raw JSON
/// peek (`raw_config_liveness_retention_hours`) when the strict-typed
/// `DarkmuxConfig` struct carries no value for this field — which covers
/// TWO different cases identically, on purpose: the field genuinely absent,
/// AND the field present but the WHOLE document failing strict
/// `serde_json` deserialize because some UNRELATED known field elsewhere is
/// wrong-typed (`DarkmuxConfig::load_from`'s `.unwrap_or_default()`
/// silently drops every field, not just the bad one). Before this fallback,
/// that second case made doctor report "168h (default)" while the actual
/// prune pass — reading the same file through the same raw peek — pruned on
/// the operator's real, correctly-typed value the whole time. Falling back
/// to `dispatch_liveness`'s peek is safe: it never calls back into
/// `config_access`, so no cycle.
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

// ── Role -> profile map (#1475 packet 1) ──
/// (#1475 packet 1) Normalize a raw role->profile map: trim BOTH the role key
/// AND the profile value, and drop any binding whose profile is blank (a
/// `"judge": "  "` slip never binds a blank name). Both public accessors below
/// funnel through this ONE normalizer so that doctor's view (`role_profiles`)
/// and resolution's lookup (`role_profile`) can never disagree on a key: a
/// hand-edited padded key like `" judge"` reads as `judge` for BOTH, so it can't
/// be doctor-visible-but-resolution-invisible (the honesty split #1475 forbids).
/// Pure (takes the raw map explicitly) so it's testable without the process-wide
/// `config()`.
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

/// (#1475 packet 1) Look up a role's bound profile in a raw map, normalized.
/// The role id is trimmed to match the normalized (trimmed) keys — the pure core
/// of [`role_profile`], sharing the exact same key handling as [`role_profiles`]
/// so the two never diverge. `None` = the role is UNMAPPED.
fn lookup_role_profile(
    raw: Option<&std::collections::BTreeMap<String, String>>,
    role_id: &str,
) -> Option<String> {
    normalize_role_profiles(raw).get(role_id.trim()).cloned()
}

/// (#1475 packet 1) The full machine-local role->profile map from
/// `config.json` (`{ "<role-id>": "<profile-name>" }`), or an empty map when
/// unset. Config is the PRIMARY (and only) mechanism — there is deliberately no
/// per-role env var (a `DARKMUX_ROLE_PROFILE_<role>` over a map is awkward and
/// unneeded; the map is edited via `darkmux config set role_profiles.<role>
/// <profile>`), mirroring the CONFIG-ONLY Redis connection bits above. Keys and
/// values are trimmed and blank bindings dropped via [`normalize_role_profiles`]
/// — the SAME normalizer [`role_profile`] resolves through, so doctor (which
/// reads this) and resolution (which reads `role_profile`) validate the identical
/// key set.
pub fn role_profiles() -> std::collections::BTreeMap<String, String> {
    normalize_role_profiles(config().role_profiles.as_ref())
}

/// (#1475 packet 1) The profile name bound to `role_id` in the role->profile
/// map, or `None` when the role is UNMAPPED (the caller then falls back to
/// `default_profile` — the fresh-user floor). Resolves through the SAME
/// [`normalize_role_profiles`] that [`role_profiles`] (doctor's view) uses, so a
/// padded key resolves exactly as doctor reports it — no silent divergence. The
/// registry-existence of the named profile is NOT checked here (config-leniency
/// contract 7 — semantic validation lives at resolution:
/// `darkmux_profiles::resolve_role_profile` — and in `darkmux doctor`).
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
/// (#881) Whether the serve daemon may read the `darkmux-serve-token` macOS
/// Keychain item. Config-only gate (`serve.token_keychain`, default
/// `false`) — the env token path
/// `DARKMUX_SERVE_TOKEN` needs no gate (its presence is the opt-in). Consumed by
/// `darkmux_flow::serve_token`'s tier-2; a token being *present* is decided by
/// whether one actually resolves (`serve_token_present`), never by this flag.
pub fn serve_token_keychain() -> bool {
    serve_token_keychain_from(config())
}

fn serve_token_keychain_from(cfg: &crate::config::DarkmuxConfig) -> bool {
    cfg.serve.as_ref().and_then(|s| s.token_keychain).unwrap_or(false)
}

/// (#2988) Whether a read that is not from this machine needs the serve
/// token: `env(DARKMUX_SERVE_READ_AUTH) > serve.read_auth > false`. The
/// execution surface (fleet work) never reads this; it always needs the token.
pub fn serve_read_auth() -> bool {
    serve_read_auth_with_source().0
}

/// [`serve_read_auth`] plus WHICH tier resolved it, for `darkmux doctor`.
pub fn serve_read_auth_with_source() -> (bool, Source) {
    resolve_serve_read_auth(env_str("DARKMUX_SERVE_READ_AUTH"), config().serve.as_ref().and_then(|s| s.read_auth))
}

/// The precedence of [`serve_read_auth_with_source`], pure. An env value that
/// is not a boolean word resolves ON: a typo in a security switch fails
/// toward requiring the token.
fn resolve_serve_read_auth(env: Option<String>, cfg: Option<bool>) -> (bool, Source) {
    if let Some(s) = env {
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match cfg {
        Some(v) => (v, Source::Config),
        None => (false, Source::BuiltIn),
    }
}
/// (#1011) Fraction (0–1) of the dispatch model's context window budgeted for
/// the coder brief's injected-context blocks (cautions + lessons + corrections).
/// Precedence: `env(DARKMUX_INJECTED_CONTEXT_FRACTION)`, then
/// `config.runtime.injected_context_fraction`, then the `0.15` default. Clamped
/// to `[0.0, 1.0]` so a fat-fingered config/env can't budget a negative or
/// over-100%-of-window block.
pub fn injected_context_fraction() -> f64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.injected_context_fraction);
    let v = pick_parsed("DARKMUX_INJECTED_CONTEXT_FRACTION", cfg, Some(0.15)).unwrap();
    // A non-finite value (`NaN`/`inf` — `clamp` would pass `NaN` through) falls
    // back to the default rather than silently degrading the budget to its floor.
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.15
    }
}
/// Strict model-selection (hard-fail on profile-vs-loaded mismatch).
/// `env(DARKMUX_STRICT_SELECTION)` truthy (`1`/`true`/`yes`/`on`, case-
/// insensitive) > `config.runtime.strict_selection` > `false`. The env layer is
/// a *string* parsed per this var's truthy set (config is already a typed bool).
pub fn strict_selection() -> bool {
    if let Some(s) = env_str("DARKMUX_STRICT_SELECTION") {
        // (#2774 round-3 C7) One vocabulary, shared with the opt-OUT
        // family and with `darkmux config set` — see `parse_bool_token`.
        // `unwrap_or(false)` is what makes this the FAIL-CLOSED half:
        // an unrecognized token leaves a gated feature off. Behavior is
        // unchanged from the hand-rolled `matches!` this replaces (same
        // truthy set, same case-insensitivity, same fallback).
        return parse_bool_token(&s).unwrap_or(false);
    }
    config().runtime.as_ref().and_then(|r| r.strict_selection).unwrap_or(false)
}
/// (#2774 review C7) The ONE boolean-token vocabulary, shared by the env
/// tier here and by `darkmux config set`'s `Ty::Bool` coercion.
///
/// They used to be two: env treated anything outside `0|false|no` as
/// `true`, while `config set` accepted only the literals `true`/`false`.
/// So `DARKMUX_THERMAL_TIER4_ENABLED=yes` worked and
/// `darkmux config set runtime.thermal.tier4_enabled yes` was refused —
/// for a knob that disables a safety tier, the operator's two ways of
/// setting the same value disagreed about what a value even is. One
/// function, one vocabulary, and a conformance test in `config_cmd` that
/// keeps them from forking again.
///
/// Case-insensitive; surrounding whitespace trimmed. `None` for anything
/// it does not recognize — each caller decides what an unrecognized token
/// means for ITS knob, rather than this function guessing.
#[must_use]
pub fn parse_bool_token(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Whether `darkmux doctor` checks for a newer release. An **opt-out**:
/// `env(DARKMUX_CHECK_UPDATES)` falsy (`0`/`false`/`no`/`off`) disables >
/// `config.runtime.check_updates` > `true` (default on). Token matching is
/// case-INSENSITIVE as of #2774 review C7 (see [`parse_bool_token`], which
/// this and `darkmux config set` now share); `env_str` trims surrounding
/// whitespace.
pub fn check_updates() -> bool {
    if let Some(s) = env_str("DARKMUX_CHECK_UPDATES") {
        // (#2774 review C7) An UNRECOGNIZED token reads as `true` for
        // every knob in this family: all five are opt-OUTs of a feature or
        // a safety behavior, so a typo must not be the thing that turns
        // one off. See `parse_bool_token`.
        return parse_bool_token(&s).unwrap_or(true);
    }
    config().runtime.as_ref().and_then(|r| r.check_updates).unwrap_or(true)
}

/// (#1548) Whether the internal runtime should inject feedback (nudge)
/// messages into a struggling dispatch's next turn — an **opt-out**:
/// `env(DARKMUX_FEEDBACK_INJECTION)` falsy (`0`/`off`/`false`/`no`) disables >
/// `config.runtime.feedback_injection` > `true` (default on).
///
/// Before #1548 this had NO accessor here — `runtime.feedback_injection` was
/// settable and typed, but the `config.json` tier was never consulted by
/// anything: the sole reader was `runtime/src/feedback.rs`, reading the raw
/// `DARKMUX_FEEDBACK_INJECTION` env var directly inside the container, and the
/// host never forwarded that var into `docker run` — so neither tier reached
/// the runtime and injection was unconditionally on. This accessor closes the
/// `config.json` half; the docker-spawn site (`dispatch_internal.rs`) forwards
/// its resolved value as `-e DARKMUX_FEEDBACK_INJECTION=<v>` so the container's
/// own reader (whose falsy set this mirrors) sees the resolved tier, not just
/// a host-side env override.
pub fn feedback_injection() -> bool {
    feedback_injection_with_source().0
}
/// (#2165) `feedback_injection` plus WHICH tier resolved it.
pub fn feedback_injection_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_FEEDBACK_INJECTION") {
        // (#2774 round-3 C7) Was the fourth boolean vocabulary in this
        // file: the same opt-OUT shape as the five `unwrap_or(true)`
        // accessors, but case-SENSITIVE — so `DARKMUX_FEEDBACK_INJECTION=OFF`
        // resolved TRUE while `DARKMUX_THERMAL_ENABLED=OFF` resolved FALSE,
        // two safety-adjacent knobs disagreeing about what a token means.
        // Now `parse_bool_token`, like every other boolean here: `off`,
        // `OFF`, `False`, `No` all disable, and `1`/`yes`/`on` are
        // recognized as enabling rather than merely "not one of the four
        // falsy literals."
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match config().runtime.as_ref().and_then(|r| r.feedback_injection) {
        Some(v) => (v, Source::Config),
        None => (true, Source::BuiltIn),
    }
}

/// (#2094) The global inter-turn rest, in milliseconds, the internal
/// runtime sleeps between inference turns on every LOCAL dispatch. Resolves
/// `env(DARKMUX_TURN_DELAY_MS) > config.runtime.turn_delay_ms > 0` —
/// mirrors `inactivity_timeout_seconds`'s wiring exactly. `0` (the default)
/// means no rest, the pre-existing behavior; the runtime clamps a
/// configured value at or above the inactivity timeout rather than
/// honoring it verbatim (see `runtime/src/loop_runner.rs`).
pub fn turn_delay_ms() -> u64 {
    turn_delay_ms_with_source().0
}
/// (#2165) `turn_delay_ms` plus WHICH tier resolved it.
pub fn turn_delay_ms_with_source() -> (u64, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.turn_delay_ms);
    let (v, s) = pick_parsed_with_source("DARKMUX_TURN_DELAY_MS", cfg, Some(0));
    (v.unwrap(), s)
}

/// (#906) Whether a lab run's verify command and grader suites run on the
/// host instead of in a container. An **opt-in**: `env(DARKMUX_TESTS_ON_HOST)`
/// truthy > `config.runtime.tests_on_host` > `false`; an unrecognized token
/// reads as `false`, so a typo keeps model-written tests in the container.
/// The value, and WHICH tier resolved it.
pub fn tests_on_host_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_TESTS_ON_HOST") {
        return (parse_bool_token(&s).unwrap_or(false), Source::Env);
    }
    match config().runtime.as_ref().and_then(|r| r.tests_on_host) {
        Some(v) => (v, Source::Config),
        None => (false, Source::BuiltIn),
    }
}

/// (#3112) The default `sandbox.memory`: Docker's dispatch limit since the
/// first container, now every backend's.
pub const SANDBOX_MEMORY_DEFAULT: &str = "4g";

/// The env var over `sandbox.memory`.
pub const SANDBOX_MEMORY_ENV: &str = "DARKMUX_SANDBOX_MEMORY";

/// (#3112) The memory every sandbox may hold, as written:
/// `env(DARKMUX_SANDBOX_MEMORY) > config.sandbox.memory > "4g"`. Every
/// entry point refuses one that is not a size ([`sandbox_memory_problem`]),
/// and every backend refuses it again, so it is never read as no limit.
pub fn sandbox_memory() -> String {
    sandbox_memory_with_source().0
}
/// `sandbox_memory` plus WHICH tier resolved it.
pub fn sandbox_memory_with_source() -> (String, Source) {
    let written = config().sandbox.as_ref().and_then(|s| s.memory.as_deref());
    let (value, source) = pick_string_with_source(SANDBOX_MEMORY_ENV, written, Some(SANDBOX_MEMORY_DEFAULT));
    (value.unwrap_or_else(|| SANDBOX_MEMORY_DEFAULT.to_string()), source)
}

/// (#3112) `sandbox.memory` as an operator problem when it is not a
/// sandbox memory limit: where it was set, why, and the accepted form.
pub fn sandbox_memory_problem() -> Option<crate::config_enum::InvalidSetting> {
    let (value, source) = sandbox_memory_with_source();
    sandbox_memory_problem_of(&value, source)
}
/// [`sandbox_memory_problem`] for `value` from `source`.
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

/// (#3275) The operator's override for which user the dispatch container
/// runs as, unparsed: `env(DARKMUX_CONTAINER_USER) > config.runtime.
/// container_user > none`. There is no built-in default here: with no
/// override, the platform answers (`darkmux_platform::Platform::
/// container_user`), and the dispatch parses and applies either.
pub fn container_user_override() -> Option<String> {
    container_user_override_with_source().0
}
/// `container_user_override` plus WHICH tier resolved it.
pub fn container_user_override_with_source() -> (Option<String>, Source) {
    let cfg = config().runtime.as_ref().and_then(|r| r.container_user.as_deref());
    pick_string_with_source("DARKMUX_CONTAINER_USER", cfg, None)
}

/// (#2107, #1833) Cadence, in milliseconds, of `darkmux serve`'s daemon-side
/// continuous host sampler (the machine stats drawer's live feed). Resolves
/// `env(DARKMUX_HOST_SAMPLER_INTERVAL_MS) > config.runtime.
/// host_sampler_interval_ms > 5000` — mirrors `turn_delay_ms`'s wiring
/// exactly. `0` disables the sampler entirely (an explicit opt-out).
pub fn host_sampler_interval_ms() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.host_sampler_interval_ms);
    pick_parsed("DARKMUX_HOST_SAMPLER_INTERVAL_MS", cfg, Some(5000)).unwrap()
}

/// (#2928) The live channel's resolved cadence, from
/// `env(DARKMUX_LIVE_SAMPLE_MS) > config.runtime.live_sample_ms > 250`. `0` is OFF (the zero-means-off
/// convention `host_sampler_interval_ms` uses). A non-zero value is clamped
/// to `LIVE_SAMPLE_MS_MIN..=LIVE_SAMPLE_MS_MAX`, and the clamp is REPORTED
/// (`configured_ms` beside `effective_ms`) rather than applied silently:
/// cadence is a recorded knob, never adaptive-silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveCadence {
    /// What the winning tier said.
    pub configured_ms: u64,
    /// What is used: `0` (off) or the clamped value.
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

/// (#2928) The fastest live cadence. Below it the host's 250 ms trajectory
/// poll, not the knob, is what bounds latency, and every extra sample is
/// forwarding cost for no visible change.
pub const LIVE_SAMPLE_MS_MIN: u64 = 100;
/// (#2928) The slowest live cadence: the runtime's silence tick follows the
/// knob, and its pre-#2928 value (1 s) is what the host's 2 s heartbeat
/// coalescing was designed under, so the knob may never slow it further.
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

// ── Host sampler singleton lock (#2413) ──
// The one machine-scoped host sampler (the daemon, or a dispatch process
// when no daemon runs) coordinates via a single lock file. No env/config
// override tier — this is internal coordination state, not an operator-
// facing knob (unlike `dirs.*`, which is relocatable).

/// `<darkmux-home>/liveness/` — shared with
/// `darkmux_types::dispatch_liveness`'s per-pid heartbeat floor (same
/// directory, different file shape): that module writes `<pid>.log` text
/// heartbeats; the host-sampler singleton lock (below) writes one
/// `host-sampler.lock` JSON file. Kept in the SAME directory rather than a
/// new one because both are "who is alive/active on this machine right
/// now" coordination state, not operator-facing config.
pub fn liveness_dir() -> std::path::PathBuf {
    liveness_dir_default()
}

/// Delegates straight to `dispatch_liveness::liveness_dir()` (the WRITER's own
/// resolution, which reads no config) instead of `paths::resolve`, so the
/// doctor row that counts heartbeat files and `host_sampler_lock_path` target
/// the exact directory heartbeats land in.
///
/// `dispatch_liveness::liveness_dir()` carries its OWN test isolation
/// (#2653 MUST FIX 1: `DARKMUX_HOME` if set, else a per-process
/// `<system temp>/darkmux-test-isolated-<pid>` scratch path (#2777) in
/// test / `test-support`
/// builds — never the real home), so this needs no separate test-cfg
/// variant of its own any more; the (#994/#2359-style) isolation guarantee
/// carries through automatically.
fn liveness_dir_default() -> std::path::PathBuf {
    crate::dispatch_liveness::liveness_dir()
}

/// `<darkmux-home>/liveness/host-sampler.lock` — the singleton-sampler
/// coordination file (#2413). See `darkmux_crew::host_sampler_lock`.
pub fn host_sampler_lock_path() -> std::path::PathBuf {
    liveness_dir().join("host-sampler.lock")
}

// ── Thermal governor + breaker (#2110/#2109) ──
// `env(DARKMUX_THERMAL_*) > config.runtime.thermal.* > default`, mirroring
// `turn_delay_ms`'s wiring. `enabled` defaults to `true` — see
// `ThermalConfig`'s own doc for why this block is on-by-default rather than
// following the redis/audit off-by-default convention.

/// Whether the thermal governor + breaker are active at all.
pub fn thermal_enabled() -> bool {
    thermal_enabled_with_source().0
}

/// (run-page rest-reason cards) `thermal_enabled` plus WHICH tier resolved
/// it — so the `dispatch start.bounds` stamp can say whether thermal pacing
/// was ARMED for this dispatch, the same way `turn_delay_ms_with_source`
/// already does for the sibling rest knob.
pub fn thermal_enabled_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_THERMAL_ENABLED") {
        // (#2774 review C7) An UNRECOGNIZED token reads as `true` for
        // every knob in this family: all five are opt-OUTs of a feature or
        // a safety behavior, so a typo must not be the thing that turns
        // one off. See `parse_bool_token`.
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.enabled) {
        Some(v) => (v, Source::Config),
        None => (true, Source::BuiltIn),
    }
}

/// (#2846) Resolved policy for the repeated-output detector.
/// `env(DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY) > config > conclude`.
///
/// (#2947) An unrecognized value is an error naming it, where it was set
/// and the valid values. It used to resolve to `enforce` (the armed
/// direction) with a doctor Warn; the entry points now refuse at preflight
/// instead, so no run ever executes under a policy nobody wrote.
pub fn detection_degeneracy_policy(
) -> Result<crate::config::DetectionPolicy, crate::config_enum::BadEnumValue> {
    detection_degeneracy_policy_with_source().map(|(v, _)| v)
}

/// The same resolution, plus where the value came from, for `darkmux doctor`
/// and for the `dispatch start.bounds` provenance stamp. A run that cannot
/// say which detection regime it ran under is not a measurable run.
pub fn detection_degeneracy_policy_with_source(
) -> Result<(crate::config::DetectionPolicy, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.detection.degeneracy.policy")
}

/// The value an absent `runtime.memory.pressure_gate` resolves to.
pub const MEMORY_PRESSURE_GATE_DEFAULT: &str = "warning";

/// (#3538) The memory pressure at which a model's start or load is refused:
/// `env(DARKMUX_MEMORY_PRESSURE_GATE) > config.runtime.memory.pressure_gate
/// > warning`. An unregistered value is an error, never a fallback.
pub fn memory_pressure_gate() -> Result<crate::config::PressureGate, crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.memory.pressure_gate").map(|(v, _)| v)
}

// ── Sandbox (#3112) ──
/// The sandbox every isolated run uses (a dispatch, a lab run's tests, the
/// mods gate): `env(DARKMUX_SANDBOX) > config.runtime.sandbox > this host's
/// default` ([`sandbox_default`]). An unregistered value is an error naming
/// the key, never a fallback: every entry point refuses it at preflight.
/// Returned with WHICH tier resolved it. Outside this crate it is read
/// through `darkmux_sandbox::selection`, at a named entry point (the
/// workspace guard `tests/sandbox_setting_reads.rs`).
pub fn sandbox_with_source(
) -> Result<(crate::config::SandboxKind, Source), crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.sandbox")
}

/// [`sandbox_with_source`] against `cfg` (a `config.json` read fresh), the
/// env tier still live: for a long-running process that reads its config
/// per request (`darkmux client serve`).
pub fn sandbox_with_source_in(
    cfg: &DarkmuxConfig,
) -> Result<(crate::config::SandboxKind, Source), crate::config_enum::BadEnumValue> {
    let setting = crate::config_enum::setting("runtime.sandbox").expect("runtime.sandbox is registered");
    let (token, source) = crate::config_enum::resolve_in(setting, cfg, env_str)?;
    let kind = <crate::config::SandboxKind as crate::config_enum::ConfigEnum>::from_token(token)
        .expect("a resolved token is a token of the registered enum");
    Ok((kind, source))
}

/// The sandbox an absent `runtime.sandbox` resolves to on this host: the
/// platform's answer ([`sandbox_default_on`]). A test build (the
/// `test-support` feature, the same switch that hands it an empty config)
/// gets Docker on every host, so no test's outcome depends on the machine
/// it runs on; the platform's answer is tested through
/// [`sandbox_default_on`].
pub fn sandbox_default() -> &'static str {
    sandbox_default_for(cfg!(feature = "test-support"), darkmux_platform::current())
}

/// [`sandbox_default`] for a build that is (`test_build`) or is not a test
/// build, on `platform`.
fn sandbox_default_for(test_build: bool, platform: &dyn darkmux_platform::Platform) -> &'static str {
    if test_build {
        return crate::config::SandboxKind::Docker.as_str();
    }
    sandbox_default_on(platform)
}

/// The default sandbox `platform` names, as its `runtime.sandbox` token.
fn sandbox_default_on(platform: &dyn darkmux_platform::Platform) -> &'static str {
    crate::config::SandboxKind::from(platform.default_sandbox()).as_str()
}

/// OS thermal state at or above which the governor pauses. Default
/// `serious`. (#2947) An unrecognized state is an error: it used to pass
/// through, and the governor disarmed its soft tiers on it, so a typo
/// silently turned thermal throttling off.
pub fn thermal_pause_at() -> Result<crate::config::ThermalState, crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.thermal.pause_at").map(|(v, _)| v)
}

/// OS thermal state at or below which the governor is eligible to resume
/// (after `thermal_resume_hold_ms`). Default `fair`. An unrecognized state
/// is an error, as for [`thermal_pause_at`].
pub fn thermal_resume_at() -> Result<crate::config::ThermalState, crate::config_enum::BadEnumValue> {
    resolve_enum("runtime.thermal.resume_at").map(|(v, _)| v)
}

/// How long (ms) the state must hold at/below `thermal_resume_at()` before
/// the governor clears the pause. Default `60000`.
pub fn thermal_resume_hold_ms() -> u64 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.resume_hold_ms);
    pick_parsed("DARKMUX_THERMAL_RESUME_HOLD_MS", cfg, Some(60_000)).unwrap()
}

/// The built-in `runtime.thermal.max_pause_ms` default — 15 minutes. Named
/// rather than a repeated literal because [`thermal_max_pause_ms`] and
/// [`thermal_pace_staleness_ceiling_ms`] must not be able to drift apart.
pub const THERMAL_MAX_PAUSE_MS_DEFAULT: u64 = 900_000;

/// Cap (ms) on one continuous pause episode before the governor hands off
/// to the breaker. Default `900000` (15 minutes).
///
/// (#2774 round-6 MF2) **`0` means UNBOUNDED — rest as long as it takes,
/// never hand off to the breaker** — darkmux's standing reading of a `0`
/// bound (`redis.maxlen`, `runtime.step_command_timeout_seconds`, and this
/// block's own `episode_threshold`). Deliberately NOT floored the way
/// `speed_limit_hold_samples` and `ratchet_factor` are: there, `0` has no
/// coherent meaning and a floor is the kindest reading; here it has the
/// same defined meaning every other darkmux bound gives it.
///
/// Callers that need a POSITIVE ceiling rather than an episode cap —
/// the pace-file heartbeat cadence, and the value forwarded to the
/// container — want [`thermal_pace_staleness_ceiling_ms`] instead.
pub fn thermal_max_pause_ms() -> u64 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.max_pause_ms);
    pick_parsed("DARKMUX_THERMAL_MAX_PAUSE_MS", cfg, Some(THERMAL_MAX_PAUSE_MS_DEFAULT)).unwrap()
}

/// (#2774 round-6 MF2) The pace-file STALENESS ceiling — the same knob in
/// its OTHER role, with `0`'s unbounded reading resolved to the built-in
/// default rather than passed through.
///
/// `max_pause_ms` does two jobs. As an EPISODE CAP (host side) `0` means
/// "never hand off to the breaker", which is coherent. As a FRESHNESS
/// WINDOW (`runtime/src/pace.rs::is_expired`, and the restamp cadence that
/// keeps a pause inside it) a literal `0` would mean "honor a pause for
/// 0 ms" — every pause ignored, the runtime racing on a machine the host
/// believes it has stopped. That is strictly worse than the tautology MF2
/// fixed, so the unbounded reading does not leak into this role.
///
/// The substitute is the DEFAULT, not infinity, and that is deliberate:
/// #2114's heartbeat contract says "indefinite" is expressed as an active
/// writer re-stamping, never as an opt-out flag. A never-expiring pace file
/// would be that flag under another name, and would let a DEAD writer's
/// last pause hold a container forever. `0` buys an unbounded episode from
/// a live governor; it does not buy immunity from the staleness rule.
pub fn thermal_pace_staleness_ceiling_ms() -> u64 {
    match thermal_max_pause_ms() {
        0 => THERMAL_MAX_PAUSE_MS_DEFAULT,
        n => n,
    }
}

/// Breaker floor: `cpu_speed_limit_pct` below this triggers the breaker
/// regardless of the named thermal state. Default `50`.
pub fn thermal_min_cpu_speed_limit_pct() -> u64 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.min_cpu_speed_limit_pct);
    pick_parsed("DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT", cfg, Some(50)).unwrap()
}

/// (#2110/#2109 review finding 7) How many CONSECUTIVE samples must read
/// `cpu_speed_limit_pct` below the floor before the breaker trips on that
/// signal — a lone sample below the floor is common noise (a brief DVFS
/// dip under a short burst), and tripping the breaker (a terminal,
/// operator-must-resume event) on one noisy reading is a worse failure
/// mode than a few extra seconds of detection latency. Does NOT apply to
/// the `critical` thermal-state check, which is a discrete OS-reported
/// state and trips immediately as before. Default `3`.
///
/// (N2, final re-check) Clamped to `.max(1)`: a configured `0` would
/// otherwise mean "trip on every sample regardless of the reading"
/// (`streak >= 0` is trivially true before any low sample is ever seen) —
/// the opposite of "disabled." `0` behaves like `1` instead: trips on the
/// first genuinely low sample. See [`thermal_speed_limit_hold_samples_raw`]
/// for the unclamped value `darkmux doctor` warns against.
pub fn thermal_speed_limit_hold_samples() -> u32 {
    thermal_speed_limit_hold_samples_raw().max(1)
}

/// The resolved `runtime.thermal.speed_limit_hold_samples` value WITHOUT
/// the `.max(1)` floor — exists only so `darkmux doctor` can tell the
/// operator their explicit `0` was silently coerced to `1` rather than
/// achieving "disable" semantics (there is no way to fully disable this
/// signal short of disabling the thermal governor overall). Every other
/// caller wants [`thermal_speed_limit_hold_samples`], the clamped one.
pub fn thermal_speed_limit_hold_samples_raw() -> u32 {
    let cfg = config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.speed_limit_hold_samples);
    pick_parsed("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES", cfg, Some(3)).unwrap()
}

// ── Thermal escalation ladder, tiers 2-4 (#2774) ──
// Same `env(DARKMUX_THERMAL_*) > config.runtime.thermal.* > default` chain
// as the block above. Landed alongside the existing governor/breaker
// (#2110/#2109) rather than replacing them: tier 3's full pause and the
// pre-existing max-pause/critical/speed-limit breaker are unchanged: these
// four knobs only add the duty-cycle (tier 2), the ratchet (tier 3's
// resume behavior) and the episode-count escalation (tier 4) around them.

/// (#2774 tier 2) Base duty-cycle turn delay (ms) — see
/// `ThermalConfig::duty_delay_ms`'s own doc. Default `15000`.
pub fn thermal_duty_delay_ms() -> u64 {
    let cfg = config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.duty_delay_ms);
    pick_parsed("DARKMUX_THERMAL_DUTY_DELAY_MS", cfg, Some(15_000)).unwrap()
}

/// (#2774 tier 3) The ratchet multiplier applied to the duty-cycle delay on
/// every `serious`-episode recovery. Default `2`.
///
/// Clamped to `.max(1)`: a configured `0` would multiply the delay to
/// zero on the very first escalation — the opposite of the ratchet's
/// purpose, which is to make each recovery MORE cautious than the last,
/// never less. `1` is a legitimate (if unusual) choice — "hold the same
/// delay, don't grow it" — so it is not itself coerced. See
/// [`thermal_ratchet_factor_raw`] for the unclamped value a doctor check
/// would want.
pub fn thermal_ratchet_factor() -> u32 {
    thermal_ratchet_factor_raw().max(1)
}

/// The resolved `runtime.thermal.ratchet_factor` value WITHOUT the
/// `.max(1)` floor — mirrors [`thermal_speed_limit_hold_samples_raw`]'s own
/// reasoning: every other caller wants [`thermal_ratchet_factor`].
pub fn thermal_ratchet_factor_raw() -> u32 {
    let cfg = config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.ratchet_factor);
    pick_parsed("DARKMUX_THERMAL_RATCHET_FACTOR", cfg, Some(2)).unwrap()
}

/// (#2774 tier 4) How many `serious` EPISODES this run tolerates before the
/// Nth escalates to an indefinite, operator-gated pause. Default `2`.
///
/// **`0` means UNBOUNDED — never escalate to tier 4** — matching darkmux's
/// existing convention that a `0` bound means unbounded, never
/// "instantly." Deliberately NOT clamped to `.max(1)` the way the two
/// accessors above are: `0` has its own defined, intentional meaning here,
/// so coercing it would silently turn "never escalate" into "escalate on
/// the very first episode" — the opposite of what an operator setting `0`
/// would mean.
pub fn thermal_episode_threshold() -> u32 {
    let cfg = config().runtime.as_ref().and_then(|r| r.thermal.as_ref()).and_then(|t| t.episode_threshold);
    pick_parsed("DARKMUX_THERMAL_EPISODE_THRESHOLD", cfg, Some(2)).unwrap()
}

/// (#2774 tier 4) Whether the episode-count escalation is active at all.
/// Default `true`.
pub fn thermal_tier4_enabled() -> bool {
    if let Some(s) = env_str("DARKMUX_THERMAL_TIER4_ENABLED") {
        // (#2774 review C7) An UNRECOGNIZED token reads as `true` for
        // every knob in this family: all five are opt-OUTs of a feature or
        // a safety behavior, so a typo must not be the thing that turns
        // one off. See `parse_bool_token`.
        return parse_bool_token(&s).unwrap_or(true);
    }
    config()
        .runtime
        .as_ref()
        .and_then(|r| r.thermal.as_ref())
        .and_then(|t| t.tier4_enabled)
        .unwrap_or(true)
}

/// (#2779) A scenario file that SIMULATES this machine's thermal + battery
/// readings, so the escalation ladder can be regression-tested without a
/// machine anybody has to actually cook. `None` — the overwhelming default
/// — means the real IOKit reads.
///
/// **`env > real`, with no `config.json` tier, and that omission is the
/// design.** Every other knob in this file has three tiers because the
/// operator is expected to SET it. This one makes a machine report a
/// fiction: a value that persists in `config.json` across reboots, across
/// upgrades, and into every future dispatch is exactly the "reports
/// `nominal` while it cooks" failure the facade's own provenance surfaces
/// exist to prevent. An env var is scoped to the shell that set it, which
/// is the correct lifetime for a simulation.
///
/// The resolution, and the four surfaces that announce a resolved
/// scenario, live in `darkmux_crew::host_source`.
pub fn host_source_script() -> Option<std::path::PathBuf> {
    env_str("DARKMUX_HOST_SOURCE_SCRIPT").map(std::path::PathBuf::from)
}

// ── Battery-charge policy (#2706) ──
// `env(DARKMUX_POWER_*) > config.power.* > default`, the same wiring the
// thermal block above uses. See `PowerConfig`'s own doc for why the start
// policy and the in-flight policy are two items rather than one mode, and
// for why a machine with NO battery is never gated by any of them (that
// rule lives in `darkmux_crew::power_policy`, not here — these three
// accessors resolve an operator's numbers and nothing else).

/// The charge floor, in percent. Default `50`.
///
/// Clamped to `0..=100` on read: a configured `250` is not a floor any
/// machine can satisfy, and silently refusing every run forever is a worse
/// answer than treating the value as "always above the floor is
/// impossible" -> 100. A `0` is meaningful and NOT coerced — it means "no
/// charge is too low", the numeric way to disable the floor without
/// touching either boolean.
pub fn power_min_battery_pct() -> u8 {
    power_min_battery_pct_with_source().0
}

/// (run-page rest-reason cards) `power_min_battery_pct` plus WHICH tier
/// resolved it — for the `dispatch start.bounds` stamp's `battery_pause_
/// floor_pct` field.
pub fn power_min_battery_pct_with_source() -> (u8, Source) {
    let cfg = config().power.as_ref().and_then(|p| p.min_battery_pct);
    let (v, s) = pick_parsed_with_source::<u64>("DARKMUX_POWER_MIN_BATTERY_PCT", cfg, Some(50));
    (v.unwrap().min(100) as u8, s)
}

/// Whether a new run refuses to start below [`power_min_battery_pct`].
/// Default `true`.
pub fn power_refuse_start_below_min() -> bool {
    if let Some(s) = env_str("DARKMUX_POWER_REFUSE_START_BELOW_MIN") {
        // (#2774 review C7) An UNRECOGNIZED token reads as `true` for
        // every knob in this family: all five are opt-OUTs of a feature or
        // a safety behavior, so a typo must not be the thing that turns
        // one off. See `parse_bool_token`.
        return parse_bool_token(&s).unwrap_or(true);
    }
    config().power.as_ref().and_then(|p| p.refuse_start_below_min).unwrap_or(true)
}

/// Whether a run already in flight pauses when charge crosses
/// [`power_min_battery_pct`]. Default `true`.
pub fn power_pause_running_below_min() -> bool {
    power_pause_running_below_min_with_source().0
}

/// (run-page rest-reason cards) `power_pause_running_below_min` plus WHICH
/// tier resolved it — for the `dispatch start.bounds` stamp's
/// `battery_pause_enabled` field, the same shape `thermal_enabled_with_
/// source` uses for the sibling protection.
pub fn power_pause_running_below_min_with_source() -> (bool, Source) {
    if let Some(s) = env_str("DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN") {
        // (#2774 review C7) An UNRECOGNIZED token reads as `true` for
        // every knob in this family: all five are opt-OUTs of a feature or
        // a safety behavior, so a typo must not be the thing that turns
        // one off. See `parse_bool_token`.
        return (parse_bool_token(&s).unwrap_or(true), Source::Env);
    }
    match config().power.as_ref().and_then(|p| p.pause_running_below_min) {
        Some(v) => (v, Source::Config),
        None => (true, Source::BuiltIn),
    }
}

// ── Mission board (#1230 Packet 5) ──
/// How many days an Active mission may sit with zero `Complete` phases
/// before `darkmux mission status`'s drift detector flags it as stale.
/// Resolves `env(DARKMUX_MISSION_STALE_ACTIVE_DAYS) >
/// config.mission.stale_active_days > 14`.
pub fn mission_stale_active_days() -> u64 {
    let cfg = config().mission.as_ref().and_then(|m| m.stale_active_days);
    pick_parsed("DARKMUX_MISSION_STALE_ACTIVE_DAYS", cfg, Some(14)).unwrap()
}

// ── Directories (#661 Slice 3) ──
// Dir accessors layer `env(DARKMUX_*_DIR) > config.dirs.X > built-in default`.
// The env tier preserves today's exact behavior; the config tier (tilde-
// expanded — operators hand-write `~/...`) is the new override. Each accessor
// owns its dir's full precedence so the resolution lives in ONE place.

/// The flows directory (the always-on LocalFileSink target):
/// `env(DARKMUX_FLOWS_DIR) > config.dirs.flows > <darkmux root>/flows`. The
/// root comes from `paths::resolve(ForceUser)` (below), so a HOME-less
/// environment falls back to `paths::resolve`'s own `/tmp` scoping rather
/// than a separate literal here.
pub fn flows_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_FLOWS_DIR"),
        config().dirs.as_ref().and_then(|d| d.flows.as_deref()),
        flows_dir_default,
    )
}

/// The built-in flows-dir default (third precedence tier), split out so it can
/// be isolated in test builds.
///
/// (#2359) Derived from the SAME root resolution every other darkmux
/// directory resolves through — `paths::resolve`, which honors
/// `DARKMUX_HOME` before `~/.darkmux` —
/// mirroring `findings_dir_default`/`mods_dir_default`/`lab_dir_default`/
/// `hooks_outbox_dir_default`. Before this fix the default went straight to
/// `dirs::home_dir()`, so a `DARKMUX_HOME`-scoped launch with no
/// `DARKMUX_FLOWS_DIR` override still wrote flow records into the operator's
/// REAL `~/.darkmux/flows` regardless — the same bug class #1585 fixed for
/// `lab_dir` and #2265 fixed for `findings_dir`/`mods_dir`, one directory
/// over. Four synthetic reviewer-probe missions leaked into the operator's
/// real flow store exactly this way on 2026-09-05.
#[cfg(not(any(test, feature = "test-support")))]
fn flows_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("flows")
}

/// (#994) In test / `test-support` builds the default must NOT be the
/// operator's real `~/.darkmux/flows`. Derived consumers now READ the flow
/// stream during a rebuild — the crew index's `cautions` derive scans
/// `flows_dir()` — so any test that doesn't explicitly set `DARKMUX_FLOWS_DIR`
/// would ingest live operator flow data (machine-dependent, and a ~50 MB scan
/// on CI). Isolating the default to a throwaway path makes an un-set flows dir
/// empty by construction; tests that need real content set `DARKMUX_FLOWS_DIR`
/// (the env tier, which wins). Same #811-style "empty operator state by
/// construction in test builds" move the empty `config()` tier already makes.
///
/// (#2359) But a test that DID isolate itself — by pointing `DARKMUX_HOME` at
/// a tempdir — is honored verbatim, same
/// isolation discipline as `lab_dir_default`'s own test-build variant: a test
/// that isolated itself means it. Only a test that isolated NOTHING (so
/// `paths::resolve` would otherwise land on the real user root) falls back to
/// the throwaway path. This was previously unconditional, which is exactly
/// why a now-deleted test's own comment noted "flow records do NOT follow
/// DARKMUX_HOME at all" and set `DARKMUX_FLOWS_DIR` explicitly as a
/// workaround — it no longer needs to, though existing explicit overrides
/// remain harmless (env still wins).
///
/// That test was `mission_launch_review_sigterm_mid_probe_finalizes_and_reaps_curl`,
/// deleted with the dedicated review launcher in #2310 P4d-1. Named here as
/// history rather than as a pointer, because it no longer exists to be read:
/// the live descendants are `mission_launch_generic_…`, `dispatch_…` and
/// `lab_run_sigterm_…_reaps_curl` in `tests/cli.rs`. (A #2461 review flagged
/// the original as a dangling reference; it is, but repointing it at a live
/// test made the sentence claim a test that still exists had been deleted, so
/// the two facts are separated instead.)
#[cfg(any(test, feature = "test-support"))]
fn flows_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    // (#2717) A root the leak sentinel pinned was not created by the test, so
    // it is treated like the real root: records go to the scratch dir.
    let sentinel_root = std::env::var_os(crate::test_isolation::SENTINEL_ROOT_VAR)
        .map(std::path::PathBuf::from);
    if real_user_root.as_ref() == Some(&resolved.root)
        || sentinel_root.as_ref() == Some(&resolved.root)
    {
        return crate::paths::test_isolated_dir("flows");
    }
    resolved.root.join("flows")
}

/// (#2265) The finding-record store — `env(DARKMUX_FINDINGS_DIR) >
/// config.dirs.findings > <darkmux root>/findings`, the same three-tier shape
/// every sibling dir resolves through.
///
/// One `<execution>/<seq>/finding.json` per accepted `create_finding` call. The
/// flow stream remains the audit trail; this directory is the queryable copy
/// (`finding list` / `finding show`), so JSON on disk is the truth the same way
/// it is for roles.
pub fn findings_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_FINDINGS_DIR"),
        config().dirs.as_ref().and_then(|d| d.findings.as_deref()),
        findings_dir_default,
    )
}

/// Derived from the SAME root resolution every other darkmux directory
/// resolves through — `paths::resolve`, which honors `DARKMUX_HOME` and
/// the default `~/.darkmux` — mirroring
/// `hooks_outbox_dir_default`. Reaching straight for `dirs::home_dir()` here
/// would put a `DARKMUX_HOME`-scoped install's findings in the operator's real
/// `~/.darkmux/findings`, the bug class #1585 fixed one directory over.
#[cfg(not(any(test, feature = "test-support")))]
fn findings_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("findings")
}

/// Test builds must never default onto the operator's real
/// `~/.darkmux/findings` — same isolation discipline as `lab_dir_default`'s own
/// test-build variant (#994). A test that DID isolate itself (a `DARKMUX_HOME`
/// tempdir) is honored verbatim, because a
/// test that isolated itself means it.
#[cfg(any(test, feature = "test-support"))]
fn findings_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("findings");
    }
    resolved.root.join("findings")
}

/// (#2265) The mod-record store — `env(DARKMUX_MODS_DIR) > config.dirs.mods >
/// <darkmux root>/mods`, the same three-tier shape as `findings_dir`.
///
/// One `<key>/mod.json` per mod, plus that mod's `attachments/`. A mod is a
/// KIT — instructions plus data, in whatever form the proposer chose. darkmux
/// never types a kit and never opens it; this accessor only says where the
/// kits live.
pub fn mods_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_MODS_DIR"),
        config().dirs.as_ref().and_then(|d| d.mods.as_deref()),
        mods_dir_default,
    )
}

/// Derived from the SAME root resolution every other darkmux directory
/// resolves through — `paths::resolve`, which honors `DARKMUX_HOME` and
/// the default `~/.darkmux`. Mirrors
/// `findings_dir_default`.
#[cfg(not(any(test, feature = "test-support")))]
fn mods_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("mods")
}

/// Test builds must never default onto the operator's real `~/.darkmux/mods`
/// — same isolation discipline as `findings_dir_default`'s own test-build
/// variant. A test that DID isolate itself (a `DARKMUX_HOME` tempdir, or a
/// tempdir) is honored verbatim, because a test that
/// isolated itself means it.
#[cfg(any(test, feature = "test-support"))]
fn mods_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("mods");
    }
    resolved.root.join("mods")
}

/// (#1585) The lab-run scan root — `env(DARKMUX_LAB_DIR) > config.dirs.lab >
/// ~/.darkmux/lab`, the same three-tier shape as its nine sibling dirs.
///
/// It has a real DEFAULT now, where before it had none and resolved to
/// `None`. That absence was the bug: `/lab/runs` answered
/// `{"configured": false}` and `/runs`' lab arm never ran, so 247 on-disk runs
/// were invisible in every surface. Defaulting is safe here in a way a
/// general "guess the operator's directory" would not be — `~/.darkmux/lab`
/// is darkmux-owned by construction (the namespace convention), so reading it
/// assumes nothing about user state.
///
/// A caller that wants "only if the operator named one" should compare against
/// this default explicitly rather than reintroducing an `Option` — the point of
/// #1585 is that unset must not silently mean absent.
pub fn lab_dir() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_LAB_DIR"),
        config().dirs.as_ref().and_then(|d| d.lab.as_deref()),
        lab_dir_default,
    )
}

/// Derived from the SAME root resolution lab runs are written through —
/// `paths::resolve`, which honors `DARKMUX_HOME` before
/// `./.darkmux` before `~/.darkmux`.
///
/// Deliberately not a hardcoded `~/.darkmux/lab`: that would reintroduce this
/// issue's own bug class one layer down. Under `DARKMUX_HOME=/x`, a lab run
/// WRITES to `/x/lab` while a hardcoded reader scans `~/.darkmux/lab` — the
/// run is invisible again, and now worse than before, because `/lab/runs`
/// would report `configured: true, exists: true` and imply everything is
/// wired. Sharing the resolver makes read and write incapable of disagreeing.
#[cfg(not(any(test, feature = "test-support")))]
fn lab_dir_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).lab
}

/// Test builds must never default onto the operator's real `~/.darkmux/lab`
/// — same isolation discipline as `flows_dir_default` (#994).
///
/// But a test that DID isolate itself, by pointing `DARKMUX_HOME` at a
/// tempdir, means it: honor that exactly as production does. An earlier cut
/// returned the throwaway path unconditionally, which silently overrode
/// per-test isolation — `run list --kind lab` then scanned the tmp path while the
/// test had written under its own `DARKMUX_HOME`, and the two could never
/// agree. The throwaway is the fallback for tests that isolated NOTHING, not
/// a replacement for tests that did.
#[cfg(any(test, feature = "test-support"))]
fn lab_dir_default() -> std::path::PathBuf {
    let resolved = crate::paths::resolve(crate::paths::ResolveScope::ForceUser);
    // Substitute the throwaway ONLY when resolution actually landed on the
    // operator's real user root — that is the case this guard exists for. A
    // `DARKMUX_HOME` tempdir resolves elsewhere and is honored verbatim,
    // because a test that isolated itself means it.
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return crate::paths::test_isolated_dir("lab");
    }
    resolved.lab
}

/// (#703) Host cache dir for the extracted static `darkmux-runtime` binary,
/// bind-mounted into operator-named images (`dispatch --image <tag>`)
/// so darkmux can inject its agent into ANY Linux image rather than ship a
/// per-language image catalog. `<darkmux root>/runtime`. Internal cache — no
/// env/config override tier.
///
/// (#2450) Derived from the SAME root resolution every other darkmux
/// directory resolves through — `paths::resolve`, which honors
/// `DARKMUX_HOME` before `~/.darkmux` —
/// mirroring `fleet_file_default`/`flows_dir_default`. Before this fix, this
/// went straight to `dirs::home_dir()`, so a `DARKMUX_HOME`-scoped install
/// still cached the extracted runtime binary under the operator's REAL
/// `~/.darkmux/runtime`, the same bug class fixed elsewhere for #1585,
/// #2093, #2363, and `fleet_file` (#2450) itself. Probed and confirmed
/// broken (not assumed from shape) before this fix.
///
/// Carries the same `#[cfg(test)]` `paths::test_isolated_root` redirect its
/// sibling defaults do (`fleet_file_default`, `flows_dir_default`,
/// `hooks_outbox_dir_default`, `lab_dir_default`).
///
/// An earlier cut of #2450 left the redirect OFF here, on the argument that
/// this accessor's callers are "read-mostly". They are not: the primary
/// caller, `ensure_runtime_binary_cached`, does `fs::create_dir_all` on this
/// directory and then writes BOTH the extracted runtime binary and its
/// version stamp into it. `darkmux-doctor`'s check is the read-only one; the
/// dispatch path is not. The accurate narrow claim was only that no CURRENT
/// unit test reaches those writes, because they sit inside `dispatch()` behind
/// a real docker spawn — which is a fact about today's test suite, not a
/// property of the accessor, and it stops being true the first time someone
/// gives the docker path a seam. The redirect costs nothing in release builds
/// (it is `cfg`'d out entirely) and makes the bypass unrepresentable rather
/// than merely unused, which is the same reasoning `paths.rs` gives for
/// `DarkmuxPaths::runs` being `pub(crate)` (#1882).
///
/// It also makes `doctor`'s runtime-cache check HERMETIC under test: before
/// this, its `run()` tests read the operator's real `~/.darkmux/runtime`, so
/// the check's outcome depended on whether that machine happened to have a
/// cached binary.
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

/// (#703 Slice 3) Host dir for the shared toolchain build/download cache,
/// bind-mounted into every dispatch at `/darkmux-cache` so the inner verify
/// loop doesn't re-download deps each run (cargo registry, npm, pip). The
/// registry/download caches are concurrency-safe; per-dispatch `target/` stays
/// in the workspace (so concurrent dispatches don't contend). `<darkmux
/// root>/cache`. Internal cache — no override tier.
///
/// (#2450) Same root-resolution fix as `runtime_cache_dir` above — see its
/// doc for the bug this closes, and for why both carry the test-build
/// redirect. This one's sole caller opens the dispatch path with
/// `fs::create_dir_all(&cache_dir)`, so it is a write target too. Probed and
/// confirmed broken before this fix.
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

/// (#3561) Where darkmux keeps the toolchains it fetches and verifies
/// itself for a sandbox on the host (a pinned Node.js):
/// `<darkmux root>/toolchains`. Internal state, no override tier: the root
/// follows `DARKMUX_HOME` like every other directory.
#[cfg(not(any(test, feature = "test-support")))]
pub fn toolchains_dir() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("toolchains")
}

/// In a test build, always the process's isolated scratch folder, whatever
/// `DARKMUX_HOME` says: a test build installs a fixture standing in for
/// Node.js (`managed_toolchain::fixture`), marked verified, and a real
/// darkmux reading that root would then trust it (#3575: the leak check
/// found one in its pinned root, from any Seatbelt preview or dispatch
/// test that sets no `DARKMUX_HOME`).
#[cfg(any(test, feature = "test-support"))]
pub fn toolchains_dir() -> std::path::PathBuf {
    crate::paths::test_isolated_dir("toolchains")
}

/// The fleet roster file: `env(DARKMUX_FLEET_FILE) > config.dirs.fleet_file >
/// `<darkmux root>/fleet.json`. Backs `fleet::roster::roster_path`.
pub fn fleet_file() -> std::path::PathBuf {
    pick_dir(
        env_str("DARKMUX_FLEET_FILE"),
        config().dirs.as_ref().and_then(|d| d.fleet_file.as_deref()),
        fleet_file_default,
    )
}

/// (#2450) Derived from the SAME root resolution every other darkmux
/// directory resolves through — `paths::resolve`, which honors
/// `DARKMUX_HOME` before `~/.darkmux` —
/// mirroring `flows_dir_default`/`hooks_outbox_dir_default`/`lab_dir_default`.
/// Before this fix, `fleet_file`'s fallback went straight to
/// `dirs::home_dir()`, so a `DARKMUX_HOME`-scoped install with no
/// `DARKMUX_FLEET_FILE` override still wrote the operator's roster into the
/// operator's REAL `~/.darkmux/fleet.json` — the same bug class #1585 fixed
/// for `lab_dir`, #2093 fixed for `hooks_outbox_dir`, and #2363 fixed for
/// `flows_dir`, one directory over.
///
/// A fleet roster is user-global state by nature, unlike a run record or a
/// finding: the machines you own do not change because you cd'd.
fn fleet_file_default() -> std::path::PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("fleet.json")
}

// NO test-build guard here, deliberately — see #2450's CI failure.
//
// The sibling accessors guard by comparing the resolved root against
// `dirs::home_dir()/.darkmux` and redirecting to `paths::test_isolated_root`
// when they match, on the premise that "resolved to the home root" means "this
// test forgot to isolate itself". That premise is FALSE for any test that
// isolates by moving `HOME` rather than by setting `DARKMUX_HOME`: the guard's
// own yardstick moves with it, the two roots match, and a correctly-isolated
// test is hijacked into the shared `/tmp` root.
//
// Not hypothetical. `tests/fleet_concurrent_add_no_lost_writes.rs` isolates
// exactly that way (`.env("HOME", …).env_remove("DARKMUX_HOME")`) and asserts
// the roster lands under its own temp home; the guard turned it red, in CI and
// locally, with the roster written under `paths::test_isolated_root()`.
// `worktrees_base_dir` is left unguarded for the same reason and about the
// same kind of test.
//
// Dropping it does not weaken #2450: `DARKMUX_HOME` is honored by
// `paths::resolve`'s own early return, which is the escape this issue was
// about. The residual exposure — an in-process test isolating NEITHER var —
// is exactly what `main` has today, and #2184's spawn helper narrows it
// further.

// The next two are **override-only** (`env > config.dirs.X`, else `None`):
// each caller keeps its own no-HOME default/error handling, so the accessor
// yields just the override and the caller applies its default.

/// Operator-identity file override (`env(DARKMUX_IDENTITY_PATH) >
/// config.dirs.identity`). Caller defaults to `~/.darkmux/identity.md`.
pub fn identity_path_override() -> Option<std::path::PathBuf> {
    pick_dir_override(
        env_str("DARKMUX_IDENTITY_PATH"),
        config().dirs.as_ref().and_then(|d| d.identity.as_deref()),
    )
}

/// The operator-override candidates for a **search-path** dir (templates,
/// skills) — `env` first, then the config tier, each highest-priority entries a
/// search caller prepends to its built-in candidate list (~/.darkmux/…,
/// /usr/local/…). No caller searches cwd any more: `mission_config::load::
/// builtin_dirs` (#2432), `lab::workloads::load::builtin_dirs` (#2553) and
/// `skills::locate_on_disk_skills_source` (#3795) all dropped it. Unlike the
/// single-value override accessors, BOTH tiers are returned (in precedence
/// order) since a search path layers candidates rather than picking one.
/// Empty when neither is set. Both tiers are tilde-expanded (#3795: a quoted
/// `~/…` env value is not expanded by the shell, and would otherwise name a
/// `~` folder in the working directory); empty/whitespace values fall through.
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

/// Workload-templates override candidates (`env(DARKMUX_TEMPLATES_DIR)` then
/// `config.dirs.templates`). Two callers, both prepending these ahead of
/// home/system only — neither searches cwd: `lab::workloads::load::
/// builtin_dirs` joins `workloads/` (cwd dropped in #2553, the sibling fix
/// to `mission_config::load::builtin_dirs` below); `mission_config::load::
/// builtin_dirs` joins `mission-configs/` (#2432).
pub fn templates_override_dirs() -> Vec<std::path::PathBuf> {
    override_dirs(
        env_str("DARKMUX_TEMPLATES_DIR"),
        config().dirs.as_ref().and_then(|d| d.templates.as_deref()),
    )
}

/// Skills-source override candidates (`env(DARKMUX_SKILLS_DIR)` then
/// `config.dirs.skills`). The caller (`skills::locate_on_disk_skills_source`)
/// prepends these ahead of the home/system candidates; the working directory
/// is never one (#3795), so these are how a checkout's `skills/` is named.
pub fn skills_override_dirs() -> Vec<std::path::PathBuf> {
    override_dirs(
        env_str("DARKMUX_SKILLS_DIR"),
        config().dirs.as_ref().and_then(|d| d.skills.as_deref()),
    )
}

/// (#3795) Why a set skills-source override cannot be used, or `None` when it
/// can (unset, blank, absolute, or `~`-rooted). A relative value names a
/// different source in every working directory, which makes the repository
/// `darkmux init` runs in the source of the skills it installs into the
/// operator's global skills folder: the hole the working-directory removal
/// closed. The same rule as a relative `DARKMUX_HOME` (#2664): the message
/// names the setting and the value, and gives the absolute form it meant here.
pub fn relative_skills_dir_problem() -> Option<String> {
    relative_skills_dir_problem_for(
        env_str("DARKMUX_SKILLS_DIR").as_deref(),
        config().dirs.as_ref().and_then(|d| d.skills.as_deref()),
        std::env::current_dir().ok().as_deref(),
    )
}

/// [`relative_skills_dir_problem`] over given values: `env` is
/// `DARKMUX_SKILLS_DIR`, `cfg` is `dirs.skills` (what `config set` checks
/// before writing), `cwd` the directory the relative value would resolve in.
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

// ── (5.0) Every location the settings resolve to ──
//
// A console panel served to a viewer that is not this machine withholds every
// address, path and URL this machine is configured with, wherever a verb
// prints one (`darkmux_types::panel_audience`). Those values are read here,
// through the same accessors the code uses, so an environment override and a
// setting that has no `config.json` key at all are covered. The table is
// checked, not trusted: `location_guard` below scans this file for every
// public function (`pub`, `pub(crate)`, `pub(super)`, with or without
// arguments) that could return text and fails until each one is either in
// [`LOCATION_ACCESSORS`] or named, with its reason, as not a location.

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
        /// Every accessor in this module whose value names an address, a path
        /// or a URL, by name, each read through the accessor itself. See
        /// [`resolved_locations`].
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
    // (#3795) The refusal names the absolute path the relative value meant
    // here (the working directory joined), which no other accessor returns;
    // the whole message is withheld from a remote viewer.
    relative_skills_dir_problem,
);

/// Every address, path and URL the settings resolve to right now (`env >
/// config.json > built-in default`), one entry per value as its accessor
/// returns it. A caller filters what it does not need (a loopback address, a
/// path under the home directory).
pub fn resolved_locations() -> Vec<String> {
    LOCATION_ACCESSORS.iter().flat_map(|(_, read)| read()).collect()
}

#[cfg(test)]
mod location_guard {
    use super::*;

    /// Accessors that return text but name no address, path or URL, each
    /// with why. A new accessor that returns text is in neither list and
    /// fails [`every_accessor_that_can_name_a_location_is_read`].
    const NOT_LOCATIONS: &[(&str, &str)] = &[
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
        ("sandbox_memory_problem_of", "a bad memory size, where it was set and the accepted form"),
        ("LMSTUDIO_URL_DEFAULT", "the default LM Studio address, public in the source; the address in effect is read through `lmstudio_url`"),
        ("LMSTUDIO_URL_ENV", "an env var's name"),
        ("lmstudio_url_problem", "where `lmstudio_url` was set and the accepted form, never the value"),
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

    /// Whether the text before an item's keyword makes it public: `pub` or
    /// any `pub(...)`, ahead of `const`, `async`, `unsafe` or `extern "…"`.
    fn is_public(before: &str) -> bool {
        const QUALIFIERS: &[&str] = &["const", "async", "unsafe", "extern"];
        let mut b = before.trim_end();
        loop {
            let word_start = b.rfind(' ').map_or(0, |i| i + 1);
            let word = &b[word_start..];
            // An ABI string (`extern "C"`) is dropped with its `extern`.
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

    /// Every public item in `src`'s production code that hands out a value:
    /// each function (any `pub` visibility, any qualifier; with or without
    /// arguments, `&self` and generics included) that returns something,
    /// and each `static` or `const`, as `(NAME, TYPE, TAKES_ARGUMENTS)`,
    /// signatures spanning lines included.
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

    /// The accessors in `found` that could name a location and are neither
    /// in `read` nor in `excused`. A `_with_source` returns its plain
    /// sibling's value and is covered by it, but only when that sibling
    /// exists; one with no sibling (`sandbox_with_source`, read outside this
    /// crate only at named entry points) must be excused itself. One that takes arguments cannot be read without them, so it
    /// must be excused (its reason names what covers the value, if anything).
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

    /// The structural guard: the location table is complete. Every public
    /// function here whose value could be text (a `String`, a path, a list,
    /// a struct) is read by [`resolved_locations`] or named in
    /// `NOT_LOCATIONS` with the reason it names no location; one that takes
    /// arguments must be named there. A `_with_source` returns its plain
    /// sibling's value and is covered by it, when the sibling exists.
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

    /// (5.0 security re-review C4) The shapes of accessor the scan must not
    /// miss, each in a source of its own: a `pub(crate)` one, one that takes
    /// an argument (generic or not), and a `_with_source` with no plain
    /// sibling to cover it. Each is unclassified until someone decides.
    #[test]
    fn the_scan_catches_every_shape_of_accessor() {
        for (src, name) in [
            ("pub(crate) fn hidden_dir() -> std::path::PathBuf {\n    x()\n}\n", "hidden_dir"),
            ("pub fn endpoint_for(name: &str) -> Option<String> {\n    x()\n}\n", "endpoint_for"),
            ("pub fn templated<T: Into<String>>(\n    t: T,\n) -> String {\n    x()\n}\n", "templated"),
            ("pub(super) fn method_url(&self) -> String {\n    x()\n}\n", "method_url"),
            ("pub fn orphan_with_source() -> (String, Source) {\n    x()\n}\n", "orphan_with_source"),
            // (re-check of fix pass 2) qualifiers, a scoped visibility, and
            // items that are not functions at all.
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

    /// Each entry reads its own accessor: a setting that exists only in the
    /// environment comes back, so a remote console viewer is never shown it.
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

    /// (#3112) Absent `runtime.sandbox`, a host runs the sandbox its
    /// platform names: Seatbelt on a Mac with `sandbox-exec`, Docker else.
    #[test]
    fn the_default_sandbox_is_the_platforms_answer() {
        let on = |d| sandbox_default_on(&FakePlatform { default_sandbox: d, ..FakePlatform::default() });
        assert_eq!(on(DefaultSandbox::Seatbelt), "seatbelt");
        assert_eq!(on(DefaultSandbox::Docker), "docker");
    }

    /// (#3112 review) A release build takes the platform's answer; only a
    /// test build pins Docker. Both branches, on a fake platform.
    #[test]
    fn a_release_build_takes_the_platforms_default_and_a_test_build_pins_docker() {
        let mac = FakePlatform { default_sandbox: DefaultSandbox::Seatbelt, ..FakePlatform::default() };
        assert_eq!(sandbox_default_for(false, &mac), "seatbelt");
        assert_eq!(sandbox_default_for(true, &mac), "docker");
        let linux = FakePlatform { default_sandbox: DefaultSandbox::Docker, ..FakePlatform::default() };
        assert_eq!(sandbox_default_for(false, &linux), "docker");
    }

    /// `env > config.json > the host's default`, each tier named.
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

    /// (#2846, review finding C3) A typo in ONE value must not discard the
    /// whole config.
    ///
    /// `load_from` ends in `unwrap_or_default()`, so any deserialization
    /// error silently reverts every setting to its built-in default. While
    /// `policy` was a derived enum, `"obserev"` — or merely `"Observe"`
    /// capitalized — took `machine_id`, the Redis sink, the audit sink and
    /// the thermal block down with it, with no error anywhere in the path.
    ///
    /// Asserted on fields FAR from the one carrying the typo, because the
    /// failure was never local to the detection block. Red-proven by
    /// restoring the derived enum: this test fails, the valid-value test
    /// below still passes.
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

    /// A good value still round-trips, so the test above cannot pass by the
    /// parse having been removed entirely.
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
        // unset
        assert!(env_str("DARKMUX_DEFINITELY_UNSET_XYZ").is_none());
    }

    #[serial_test::serial]
    #[test]
    fn audit_env_dir_forces_enabled_and_overrides() {
        // (#875) Env-tier behavior of the new audit accessors. The config tier
        // is exercised by `pick_dir_override`'s own tests; here we pin the
        // robust env-forces directions (no `config()` dependence in the asserts).
        let k = "DARKMUX_AUDIT_DIR";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "/tmp/dm-audit-test"); }
        assert!(audit_enabled(), "env DARKMUX_AUDIT_DIR presence enables audit");
        assert_eq!(
            audit_dir_override(),
            Some(std::path::PathBuf::from("/tmp/dm-audit-test")),
            "env value wins the audit-dir override tier"
        );
        // A blank env value is treated as unset by env_str → never the dir.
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

    // ── fleet_mode (#933): env > config > standalone default ──
    #[serial_test::serial]
    #[test]
    fn fleet_mode_env_overrides_and_defaults_standalone() {
        use crate::config::FleetMode;
        let k = "DARKMUX_FLEET_MODE";
        unsafe { std::env::remove_var(k); }
        // No env + EMPTY test config → standalone default.
        assert_eq!(fleet_mode_with_source(), Ok((FleetMode::Standalone, Source::BuiltIn)));
        // Env override wins, case-insensitive.
        unsafe { std::env::set_var(k, "HUB"); }
        assert_eq!(fleet_mode_with_source(), Ok((FleetMode::Hub, Source::Env)));
        // (#2947) An unrecognized token is an error naming the raw value and
        // the env var, never `standalone`.
        unsafe { std::env::set_var(k, "hubb"); }
        let err = fleet_mode().unwrap_err();
        assert_eq!(err.raw, "hubb");
        assert_eq!(err.set_in, crate::config_enum::SetIn::Env("DARKMUX_FLEET_MODE"));
        unsafe { std::env::remove_var(k); }
    }

    // ── declared_fleet_mode (#3022): what the wire states ──
    /// A registered value is stated as itself; a bad `fleet.mode` is stated as
    /// `unknown`, never as `standalone` or any mode the operator did not write.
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

    // ── pick_string: env > cfg > default ──
    #[serial_test::serial]
    #[test]
    fn pick_string_precedence() {
        let k = "DARKMUX_TEST_PICK_STRING";
        unsafe { std::env::remove_var(k); }
        // default only
        assert_eq!(pick_string(k, None, Some("d")), Some("d".to_string()));
        // cfg beats default
        assert_eq!(pick_string(k, Some("c"), Some("d")), Some("c".to_string()));
        // env beats cfg
        unsafe { std::env::set_var(k, "e"); }
        assert_eq!(pick_string(k, Some("c"), Some("d")), Some("e".to_string()));
        // empty env is ignored (falls through to cfg)
        unsafe { std::env::set_var(k, "   "); }
        assert_eq!(pick_string(k, Some("c"), Some("d")), Some("c".to_string()));
        unsafe { std::env::remove_var(k); }
        // empty/whitespace cfg is treated as unset (falls through) — a
        // "visible but blank" field (e.g. `"radio": { "answerer_profile": "" }`)
        // defers to default.
        assert_eq!(pick_string(k, Some("   "), Some("d")), Some("d".to_string()));
        assert_eq!(pick_string(k, Some(""), None), None);
        // nothing set anywhere
        assert_eq!(pick_string(k, None, None), None);
    }

    // ── pick_string_with_source (#2149): same precedence as pick_string,
    //    plus WHICH tier won — the piece `check_lms_binary` needed and
    //    didn't have, so it never saw `config.lms_bin` at all.
    #[serial_test::serial]
    #[test]
    fn pick_string_with_source_names_the_winning_tier() {
        let k = "DARKMUX_TEST_PICK_STRING_SOURCE";
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_string_with_source(k, None, Some("d")), (Some("d".to_string()), Source::BuiltIn));
        assert_eq!(pick_string_with_source(k, Some("c"), Some("d")), (Some("c".to_string()), Source::Config));
        unsafe { std::env::set_var(k, "e"); }
        assert_eq!(pick_string_with_source(k, Some("c"), Some("d")), (Some("e".to_string()), Source::Env));
        // empty/whitespace env falls through to cfg, same as pick_string.
        unsafe { std::env::set_var(k, "   "); }
        assert_eq!(pick_string_with_source(k, Some("c"), Some("d")), (Some("c".to_string()), Source::Config));
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_string_with_source(k, None, None), (None, Source::BuiltIn));
    }

    // ── (#2533) a relative, path-bearing `lms_bin` is anchored to the cwd
    //    of the process that resolves it, ONCE, so every `lms` spawn (whose
    //    cwd is pinned to `/`, #1863) and doctor's check see the same file.
    #[test]
    fn a_relative_lms_bin_is_anchored_to_the_resolving_cwd() {
        let cwd = std::path::Path::new("/work/tree");
        assert_eq!(anchor_program_path("./bin/lms".into(), Some(cwd)), "/work/tree/./bin/lms");
        assert_eq!(anchor_program_path("bin/lms".into(), Some(cwd)), "/work/tree/bin/lms");
        // An absolute path and a bare PATH-searched name pass through untouched.
        assert_eq!(anchor_program_path("/opt/lms".into(), Some(cwd)), "/opt/lms");
        assert_eq!(anchor_program_path("lms".into(), Some(cwd)), "lms");
        // No readable cwd (deleted worktree): nothing to anchor to, so the
        // value passes through rather than being invented.
        assert_eq!(anchor_program_path("./bin/lms".into(), None), "./bin/lms");
    }

    // ── (#3266) the built-in `lms` falls back to LM Studio's own install
    //    location when no `lms` is on PATH: a daemon started by launchd (or a
    //    `zsh -lc` login shell, which never reads the ~/.zshrc LM Studio adds
    //    its PATH line to) otherwise read LM Studio as unreachable.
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

        // Not on PATH, installed: the install's absolute path.
        assert_eq!(default_lms_bin(Some(&path(empty.path())), Some(home.path())), installed.to_string_lossy());
        assert_eq!(default_lms_bin(None, Some(home.path())), installed.to_string_lossy());
        // On PATH: the bare name, as before.
        assert_eq!(default_lms_bin(Some(&path(on_path.path())), Some(home.path())), "lms");
        // Neither: the bare name, so the failure names the tool.
        assert_eq!(default_lms_bin(Some(&path(empty.path())), Some(empty.path())), "lms");
        assert_eq!(default_lms_bin(None, None), "lms");
    }

    // (#3266) `init` writes `"lms_bin": "lms"`, so the bare name from a
    // configured tier still gets the fallback; a path is used as given.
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

    // ── (#3706) the bare `rec` falls back to rec's own install location
    //    (`~/.local/bin/rec`, where rec's installer links it) when no `rec`
    //    is on PATH: a daemon started by launchd has no `~/.local/bin` on its
    //    PATH and read every Flint profile as `engine_unavailable`.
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

        // Not on PATH, installed: the install's absolute path.
        assert_eq!(default_flint_bin(Some(&path(empty.path())), Some(home.path())), installed.to_string_lossy());
        assert_eq!(default_flint_bin(None, Some(home.path())), installed.to_string_lossy());
        // On PATH: the bare name, as before.
        assert_eq!(default_flint_bin(Some(&path(on_path.path())), Some(home.path())), "rec");
        // Neither: the bare name, so the failure names the tool.
        assert_eq!(default_flint_bin(Some(&path(empty.path())), Some(empty.path())), "rec");
        assert_eq!(default_flint_bin(None, None), "rec");
    }

    // (#3706) The bare `rec` from any tier gets the fallback, as the bare
    // `lms` does (#3266); a path is used as given.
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

    // (#3706) The config tier too: `engines.flint.bin: "rec"` is a lookup.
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

    // (#2498) `pick_string` and `pick_string_with_source` are two
    // independently-written implementations of the same ladder (an
    // `or_else` chain vs an if-let chain — same pre-existing pattern as
    // `pick_parsed`/`pick_parsed_with_source` below). They agree today; this
    // keeps them agreeing. It walks the FULL cross product of the three
    // tiers — env {unset, blank, set} x cfg {None, blank, set} x default
    // {None, Some} = 18 cells — so "every tier combination" is literal, not
    // an approximation of the six cells this originally covered. (It uniquely
    // catches, for instance, deleting the blank-cfg filter from
    // `pick_string_with_source`.)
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

    // ── pick_parsed: env > cfg > default, unparseable env falls through ──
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

    // ── pick_parsed_with_source (#2165): same precedence as pick_parsed,
    //    plus WHICH tier won ──
    #[serial_test::serial]
    #[test]
    fn pick_parsed_with_source_names_the_winning_tier() {
        let k = "DARKMUX_TEST_PICK_PARSED_SOURCE";
        unsafe { std::env::remove_var(k); }
        assert_eq!(pick_parsed_with_source::<u64>(k, None, Some(600)), (Some(600), Source::BuiltIn));
        assert_eq!(pick_parsed_with_source::<u64>(k, Some(120), Some(600)), (Some(120), Source::Config));
        unsafe { std::env::set_var(k, "90"); }
        assert_eq!(pick_parsed_with_source::<u64>(k, Some(120), Some(600)), (Some(90), Source::Env));
        // unparseable env falls through to cfg, same as pick_parsed.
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

    // ── (#2498) the test seam itself: `set_config_for_test` must actually
    //    make an accessor see the CONFIG tier. Gated on `test-support`
    //    (matching `set_config_for_test`'s own gate) so it only runs under
    //    `cargo test -p darkmux-types --features test-support` — NOT the
    //    plain `cargo test -p darkmux-types` this crate's suite normally
    //    runs under, since the function it exercises doesn't exist in that
    //    build. The equivalent, always-in-the-normal-run proof lives in
    //    `darkmux-doctor`'s `check_lms_binary_resolves_from_config_tier_and_
    //    names_it` (that crate's dev-deps enable `test-support` on this one
    //    unconditionally), which is also the test that red-proves #2149's
    //    regression. This one is the seam's own self-test, one layer down.
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn set_config_for_test_redirects_the_config_tier() {
        let k = "DARKMUX_LMS_BIN";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };

        // Before opting in: the #811 empty-config default, same as every
        // other test in this module gets.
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
        // Guard dropped at scope end: back to the #811 empty default — proves
        // the seam can't leak into the next test in this process.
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

    // ── (#2498) nested guards: an INNER guard's scope ending must restore the
    //    OUTER override, not clear the tier. The first cut stored null in
    //    `Drop` and stored (rather than swapped) in the setter, so the inner
    //    drop silently dropped a still-live outer override back to
    //    `EMPTY_CONFIG` mid-body — which reads as "the seam is broken" rather
    //    than "you nested guards". Red-proves against either half of the fix
    //    (revert `Drop` to `store(null)`, or the setter to `store` + a
    //    `prev: null_mut()` guard, and the OUTER assertion below fails).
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

    // ── (#2498) A SECOND thread installing an override while one is live is
    //    cross-test contamination, not nesting — `#[serial_test::serial]`
    //    only serializes the tests that carry it, so an un-annotated test
    //    calling this seam would otherwise silently share the process-global
    //    config tier with whoever is mid-body. It must panic at the second
    //    writer. Red-proves by deleting the `assert!` in
    //    `set_config_for_test` (the join then returns `Ok`).
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn a_second_thread_installing_an_override_panics_instead_of_sharing() {
        let outer = DarkmuxConfig { lms_bin: Some("OUTER".to_string()), ..Default::default() };
        let _outer_guard = set_config_for_test(outer);

        // The spawned thread's panic message is expected — silence the
        // default hook for the duration so the run's output stays readable.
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

    // ── (#2498) The tripwire. Every OTHER assertion that the config tier is
    //    empty for a non-opting-in test lives INSIDE the opting-in test —
    //    which is exactly why a stuck override went unnoticed: no-op'ing
    //    `ConfigOverrideGuard::drop` left the override installed for the whole
    //    process and only 1 of 191 tests (the seam's own self-test) noticed.
    //    This one is independent of the seam: it never opts in, and asserts
    //    the WHOLE config document is the default one. Serial so it is ordered
    //    against the seam's writers rather than racing them — which is the
    //    coverage that matters here, since a leaked/stuck override outlives
    //    its writer and this test then sees it. (Cross-thread contamination
    //    from a NON-serial reader is the other half, and is caught at the
    //    writer instead: `set_config_for_test` panics on a second concurrent
    //    installer.)
    //
    //    The `zz_` prefix is load-bearing: libtest starts tests in
    //    name-sorted order, so it puts this AFTER the seam's writers
    //    (`nested_guards_…`, `set_config_for_test_…`) and the stuck override
    //    is observed rather than missed. A scheduling heuristic, not a
    //    guarantee — the writer-side panic above is the guarantee.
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

    // ── representative `_with_source` accessors honor the env layer live,
    //    same property `redis_stream_env_override_wins_live` below pins for
    //    the value-only accessors (#2165) ──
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

    // ── representative accessor honors the env layer live (the override
    //    property power-users + tests depend on) ──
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

    // ── model_load_timeout_seconds (#1276): env > config > 600 default,
    //    mirroring inactivity_timeout_seconds' resolution exactly ──
    #[serial_test::serial]
    #[test]
    fn model_load_timeout_env_overrides_then_default() {
        let k = "DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // No env + the empty test config (#811) → the built-in 600 default.
        assert_eq!(model_load_timeout_seconds(), 600);
        unsafe { std::env::set_var(k, "45") };
        assert_eq!(model_load_timeout_seconds(), 45, "env wins live");
        // An unparseable env value falls through (here, to the default).
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(model_load_timeout_seconds(), 600);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // ── step_command_timeout_seconds (#2361, swarm S4-4): env > config >
    //    600 default, mirroring model_load_timeout_seconds exactly ──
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

    // ── mission_wall_clock_timeout_seconds (#2678): env > config > `0`
    //    (UNBOUNDED) default, mirroring step_command_timeout_seconds'
    //    resolution exactly except for the default value itself — this
    //    knob must default to unbounded, never a surprise new limit on an
    //    existing mission ──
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

    // ── dispatch_free_concurrency (#2394): env > config > 8 default,
    //    mirroring the other resolved caps ──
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
        // A 0 would mean "run nothing, forever" — clamped, never honored.
        unsafe { std::env::set_var(k, "0") };
        assert_eq!(dispatch_free_concurrency(), 1, "0 is clamped to 1, not taken literally");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // ── local_dispatch_concurrency (#2772): env > config > the CALLER's
    //    declared_parallel argument — the one cap in this file whose
    //    built-in default isn't a literal ──
    #[serial_test::serial]
    #[test]
    fn local_dispatch_concurrency_defaults_to_the_declared_parallel_argument() {
        let k = "DARKMUX_LOCAL_DISPATCH_CONCURRENCY";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // No env + no config → whatever the CALLER says the instance
        // declared, not a fixed literal — measured live #2772: both
        // resident instances on the reporting machine declared 1.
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
        // A 0 declaration (unknown — an unreadable `lms ps`) must clamp to
        // the safe default of 1, never "run nothing, forever" and never
        // "unbounded" — the #2772 direction of caution.
        unsafe { std::env::remove_var(k) };
        assert_eq!(local_dispatch_concurrency(0), 1, "an unknown (0) declared parallel clamps to 1, never 0");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // ── turn_delay_ms (#2094): env > config > 0 default, mirroring
    //    model_load_timeout_seconds' resolution exactly ──
    #[serial_test::serial]
    #[test]
    fn turn_delay_ms_env_overrides_then_default() {
        let k = "DARKMUX_TURN_DELAY_MS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // No env + the empty test config (#811) → the built-in 0 default (no rest).
        assert_eq!(turn_delay_ms(), 0);
        unsafe { std::env::set_var(k, "3000") };
        assert_eq!(turn_delay_ms(), 3000, "env wins live");
        // An unparseable env value falls through (here, to the default).
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(turn_delay_ms(), 0);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // ── sandbox.memory (#3112): env > config > "4g", and a value that is
    //    not a size of at least 6m refuses every entry point ──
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

    // ── container_user (#3275): env > config > none. No default here:
    //    with no override the platform answers (`darkmux_platform`) ──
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

    // ── liveness_retention_hours (#2653): env > config > 168 default,
    //    mirroring turn_delay_ms's resolution exactly ──
    #[serial_test::serial]
    #[test]
    fn liveness_retention_hours_env_overrides_then_default() {
        let k = "DARKMUX_LIVENESS_RETENTION_HOURS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // No env + the empty test config (#811) → the built-in 168h default.
        assert_eq!(liveness_retention_hours(), 168);
        unsafe { std::env::set_var(k, "24") };
        assert_eq!(liveness_retention_hours(), 24, "env wins live");
        // An unparseable env value falls through (here, to the default).
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(liveness_retention_hours(), 168);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // ── host_sampler_interval_ms (#2107, #1833): env > config > 5000
    //    default, mirroring turn_delay_ms's resolution exactly ──
    #[serial_test::serial]
    #[test]
    fn host_sampler_interval_ms_env_overrides_then_default() {
        let k = "DARKMUX_HOST_SAMPLER_INTERVAL_MS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // No env + the empty test config (#811) → the built-in 5000ms default.
        assert_eq!(host_sampler_interval_ms(), 5000);
        unsafe { std::env::set_var(k, "2000") };
        assert_eq!(host_sampler_interval_ms(), 2000, "env wins live");
        // `0` is a real, honored value — the explicit disable.
        unsafe { std::env::set_var(k, "0") };
        assert_eq!(host_sampler_interval_ms(), 0, "0 disables the sampler");
        // An unparseable env value falls through (here, to the default).
        unsafe { std::env::set_var(k, "not-a-number") };
        assert_eq!(host_sampler_interval_ms(), 5000);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    // ── live_sample_ms (#2928): env > config > 250, 0 = off, clamped ──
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

    // (#2413) `telemetry_record_every_samples` — the #2111 per-dispatch
    // `machine.telemetry` curve's cadence knob — retired along with the
    // per-dispatch emitter it configured. See `host_sampler_lock` tests
    // (darkmux-crew) and `host_sampler` tests (darkmux-serve) for the
    // machine-scoped replacement's cadence coverage.

    // (#2632) `liveness_dir()` resolves through `paths::resolve()`, which
    // reads `DARKMUX_HOME` live on every call — the same chokepoint the
    // loader's `roles_dir()` goes through. Before this fix the test relied
    // on AMBIENT absence (no test here ever set `DARKMUX_HOME` itself) and
    // carried no `#[serial_test::serial]`, so it raced every other test in
    // this file that transiently sets the var: `serial_test` only
    // serializes tests that carry the annotation, so a guarded writer still
    // races an unguarded reader. It reproduced live on the first
    // instrumented run of this suite (#2632's audit): the two
    // `liveness_dir()` calls below observed two DIFFERENT roots within the
    // same test. This one can't take the structural fix the crew loader
    // tests took — its whole point IS the env resolution
    // behavior — so instead it scopes `DARKMUX_HOME` explicitly (serial +
    // save/clear/restore) rather than depending on whatever the ambient
    // value happens to be.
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

    /// Ships objective: the RADIO persona's humor is low out of the box and
    /// the dial is there for anyone who wants the personality (operator,
    /// 2026-08-28: "65 is too high for default"). One constant, one test,
    /// so three copies of the number cannot drift apart again.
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
        // With no env and the empty test config (#811), the built-in default holds.
        assert_eq!(redis_stream(), "darkmux:flow");
        if let Some(v) = prev { unsafe { std::env::set_var("DARKMUX_REDIS_STREAM", v); } }
    }

    // ── pick_dir: env > cfg (tilde-expanded) > default — the dir spine ──
    #[test]
    fn pick_dir_precedence_and_tilde() {
        use std::path::PathBuf;
        let home = dirs::home_dir().expect("home dir");
        // default fires when nothing is set
        assert_eq!(pick_dir(None, None, || PathBuf::from("/d")), PathBuf::from("/d"));
        // cfg beats default + is tilde-expanded
        assert_eq!(pick_dir(None, Some("~/cfg"), || PathBuf::from("/d")), home.join("cfg"));
        // empty/whitespace cfg falls through to default
        assert_eq!(pick_dir(None, Some("   "), || PathBuf::from("/d")), PathBuf::from("/d"));
        // env beats cfg and is used RAW (the shell already expanded ~)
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
        // No env, and the empty test config (#811) → ends in a `flows` dir (the
        // ~/.darkmux/flows default, or the /tmp fallback if HOME is absent).
        assert!(flows_dir().ends_with("flows"), "resolves to a flows dir");
        if let Some(v) = prev { unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", v); } }
    }

    /// (#2717) A root the leak sentinel pinned is not a root the test created:
    /// with `DARKMUX_HOME` equal to the sentinel's announced root and no
    /// explicit flows dir, a test build must resolve to the per-process
    /// scratch dir, never `<sentinel root>/flows`.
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

    /// (#2359) `flows_dir` must scope under `DARKMUX_HOME`, exactly as its
    /// sibling dirs (`findings_dir`, `mods_dir`, `lab_dir`, `hooks_outbox_dir`)
    /// already do — mirrors `hooks_outbox_dir_honors_darkmux_home` exactly.
    /// Before this fix, `flows_dir_default` went straight to
    /// `dirs::home_dir()`, so a `DARKMUX_HOME`-scoped launch with no
    /// `DARKMUX_FLOWS_DIR` override still wrote flow records into the
    /// OPERATOR'S REAL `~/.darkmux/flows` — four synthetic reviewer-probe
    /// missions leaked into the operator's store exactly this way on
    /// 2026-09-05.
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

    /// (#2101) The root scopes EVERY `dirs.*` default, not just the ones that
    /// happened to be fixed one bug at a time: under a scratch `DARKMUX_HOME`
    /// with no env or config override, each dir accessor lands under it.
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
            // A test build's toolchains are fixtures: never under any real
            // root, `DARKMUX_HOME` included (see `toolchains_dir`).
            if name == "toolchains" {
                assert!(path.starts_with(crate::paths::test_isolated_root()), "{}", path.display());
                continue;
            }
            assert!(path.starts_with(tmp.path()), "{name} default {} escapes DARKMUX_HOME {}", path.display(), tmp.path().display());
        }
    }

    /// (#2265) `dirs.findings` resolves through the same three tiers as every
    /// sibling dir: `env(DARKMUX_FINDINGS_DIR) > config.dirs.findings >
    /// <root>/findings`. The config tier is exercised through `pick_dir`
    /// directly (the process-wide `config()` is the empty test tier by
    /// construction, #811), the way the sibling `pick_dir` test does.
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
        // config tier beats the built-in default; env (absent) does not shadow it.
        assert_eq!(
            pick_dir(None, Some("/cfg/findings"), findings_dir_default),
            std::path::PathBuf::from("/cfg/findings")
        );
        // Unset everywhere → a real path under the darkmux root, never nothing.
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

    /// (#2265) `dirs.mods` resolves through the same three tiers as
    /// `dirs.findings`: `env(DARKMUX_MODS_DIR) > config.dirs.mods >
    /// <root>/mods`. Same shape, same reason.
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
        // config tier beats the built-in default; env (absent) does not shadow it.
        assert_eq!(
            pick_dir(None, Some("/cfg/mods"), mods_dir_default),
            std::path::PathBuf::from("/cfg/mods")
        );
        // Unset everywhere → a real path under the darkmux root, never nothing.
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
        // THE #1585 regression. `lab_dir` was the only directory setting with
        // no config tier and no default, so unset resolved to `None`, the
        // `/runs` lab arm never ran, and 247 on-disk runs were invisible with
        // nothing reporting a missing source. Unset must yield a real path.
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
        // Env stays the top tier, same as its nine sibling dirs.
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

    /// (#2450) `fleet_file`'s built-in default must scope under `DARKMUX_HOME`,
    /// exactly as its sibling dirs (`flows_dir`, `findings_dir`, `mods_dir`,
    /// `lab_dir`, `hooks_outbox_dir`) already do — mirrors
    /// `flows_dir_honors_darkmux_home` exactly. Before this fix, `fleet_file`
    /// went straight to `dirs::home_dir()`, so a `DARKMUX_HOME`-scoped install
    /// with no `DARKMUX_FLEET_FILE` override still wrote the operator's roster
    /// into the operator's REAL `~/.darkmux/fleet.json`.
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
        // unset → None; the caller then applies its own default (the no-HOME
        // handling differs per dir, which is why these are override-only).
        unsafe { std::env::remove_var(key); }
        assert_eq!(identity_path_override(), None, "{key} unset → None");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    // ── override_dirs: [env, config] in precedence order, both tilde-expanded ──
    #[test]
    fn override_dirs_orders_env_before_config_and_tilde_expands() {
        use std::path::PathBuf;
        let home = dirs::home_dir().expect("home dir");
        // both → env first, then config (tilde-expanded)
        assert_eq!(
            override_dirs(Some("/env".to_string()), Some("~/cfg")),
            vec![PathBuf::from("/env"), home.join("cfg")]
        );
        // config only
        assert_eq!(override_dirs(None, Some("~/cfg")), vec![home.join("cfg")]);
        // empty/whitespace config falls through
        assert_eq!(override_dirs(None, Some("  ")), Vec::<PathBuf>::new());
        // neither set → no override candidates (caller uses its built-ins)
        assert_eq!(override_dirs(None, None), Vec::<PathBuf>::new());
        // (#3795) a quoted `~/…` env value the shell did not expand
        assert_eq!(override_dirs(Some("~/env".to_string()), None), vec![home.join("env")]);
    }

    /// (#3795) A relative skills-source override is refused from either tier,
    /// naming the setting and the value and the absolute form meant here; an
    /// absolute, `~`-rooted, blank or unset one is fine.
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

    /// (#3459) How long a preview nobody asks about runs:
    /// `env(DARKMUX_CLIENTS_PREVIEW_IDLE_MINUTES)` > config > 15, and `0`
    /// is kept as written (never), not read as unset.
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

    /// (#3544) `clients.pairing.*`: env > config > Mux Bot's team and the
    /// dialog on; an empty team list is none, not the default.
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

    /// (#3560) `clients.remote`: `env(DARKMUX_CLIENTS_REMOTE)` > config >
    /// `off`, against a given config (what `client serve` reads at its
    /// start), and an unregistered value is refused, never read as off.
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
        // Neither set — fails closed.
        unsafe {
            std::env::remove_var("DARKMUX_CMD_ENABLED");
            std::env::remove_var("DARKMUX_CMD_ALLOWED");
        }
        assert!(!cmd_allowed("pr-merge"), "gate off entirely → refused");
        // Allowlisted but the gate itself is off — still refused.
        unsafe { std::env::set_var("DARKMUX_CMD_ALLOWED", "pr-merge"); }
        assert!(!cmd_allowed("pr-merge"), "enabled=false blocks regardless of allowed");
        // Both set, but a DIFFERENT verb — refused.
        unsafe { std::env::set_var("DARKMUX_CMD_ENABLED", "true"); }
        assert!(!cmd_allowed("pr-approve"), "named elsewhere in the allowlist, not this verb");
        // Both set, matching verb — allowed.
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

    /// (#1548) `feedback_injection` mirrors `check_updates`'s opt-out shape:
    /// falsy env disables, any other value (or unset) leaves it on by
    /// default. Before #1548 this accessor didn't exist at all — the
    /// `config.json` tier was never consulted by anything, so this test's
    /// mere existence is part of the fix (a RED run pre-fix is "function not
    /// found", not a failing assertion).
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

    #[serial_test::serial]
    #[test]
    fn injected_context_fraction_env_then_default_and_clamped() {
        let prev = std::env::var("DARKMUX_INJECTED_CONTEXT_FRACTION").ok();
        unsafe { std::env::remove_var("DARKMUX_INJECTED_CONTEXT_FRACTION"); }
        assert!((injected_context_fraction() - 0.15).abs() < 1e-9, "unset → default 0.15");
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "0.30"); }
        assert!((injected_context_fraction() - 0.30).abs() < 1e-9, "env wins");
        // Out-of-range values are clamped to [0,1].
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "5.0"); }
        assert!((injected_context_fraction() - 1.0).abs() < 1e-9, ">1 clamps to 1.0");
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "-2.0"); }
        assert!(injected_context_fraction() == 0.0, "<0 clamps to 0.0");
        // A non-finite value falls back to the default (clamp would pass NaN).
        unsafe { std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", "NaN"); }
        assert!((injected_context_fraction() - 0.15).abs() < 1e-9, "NaN → default, not floor");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_INJECTED_CONTEXT_FRACTION", v),
                None => std::env::remove_var("DARKMUX_INJECTED_CONTEXT_FRACTION"),
            }
        }
    }


    // ── power.* (#2706): env > config > built-in default, for all three ──
    //
    // The CONFIG tier is exercised through `pick_parsed`/the same
    // `.unwrap_or` idiom the accessors use, with a `Some(..)` standing in
    // for a populated `power` block: the process-wide `config()` under test
    // is the empty test config (#811), so a config-tier value cannot reach
    // the accessors themselves here. What that leaves proven is the
    // ORDERING and the key NAMES, which is where this class of bug lives —
    // `every_with_defaults_key_is_settable` and the `config.example.json`
    // drift guard cover the field actually being present and settable.

    #[serial_test::serial]
    #[test]
    fn power_min_battery_pct_env_beats_config_beats_default() {
        let k = "DARKMUX_POWER_MIN_BATTERY_PCT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }

        // default tier
        assert_eq!(power_min_battery_pct(), 50, "the built-in floor");
        // config tier (a populated `power.min_battery_pct` of 70)
        assert_eq!(pick_parsed::<u64>(k, Some(70), Some(50)), Some(70), "config beats default");
        // env tier
        unsafe { std::env::set_var(k, "20"); }
        assert_eq!(power_min_battery_pct(), 20, "env wins live");
        assert_eq!(pick_parsed::<u64>(k, Some(70), Some(50)), Some(20), "env beats config too");
        // an unparseable env value falls through rather than panicking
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
        // Lenient-read contract: an out-of-range value must not fail the
        // parse, and must not become a floor no machine can satisfy.
        let k = "DARKMUX_POWER_MIN_BATTERY_PCT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "250"); }
        assert_eq!(power_min_battery_pct(), 100, "clamped at resolution, not rejected at parse");
        // `0` is meaningful and must NOT be coerced: it is the numeric way
        // to disable the floor without touching either boolean.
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
        // Two knobs, two env vars, independently overridable — the whole
        // reason they are separate config items rather than one mode.
        let ks = ["DARKMUX_POWER_REFUSE_START_BELOW_MIN", "DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN"];
        let prev: Vec<_> = ks.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            for k in ks {
                std::env::remove_var(k);
            }
        }
        assert!(power_refuse_start_below_min(), "default on");
        assert!(power_pause_running_below_min(), "default on");

        // Turning ONE off must not touch the other.
        unsafe { std::env::set_var(ks[0], "false"); }
        assert!(!power_refuse_start_below_min());
        assert!(power_pause_running_below_min(), "the in-flight policy is independent of the start policy");

        unsafe { std::env::set_var(ks[0], "true"); std::env::set_var(ks[1], "0"); }
        assert!(power_refuse_start_below_min());
        assert!(!power_pause_running_below_min());

        // Every documented off-spelling.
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
        // The visible-defaults doctrine only holds if what `init` WRITES is
        // what an absent config RESOLVES to — otherwise the file documents
        // a behavior the binary does not have.
        let written = crate::config::DarkmuxConfig::with_defaults().power.expect("init writes the block");
        assert_eq!(written.min_battery_pct, Some(50));
        assert_eq!(written.refuse_start_below_min, Some(true));
        assert_eq!(written.pause_running_below_min, Some(true));
    }

    #[test]
    fn an_out_of_range_power_floor_does_not_fail_the_whole_config_parse() {
        // Config-leniency contract 7, pinned at the type level: a `u8`
        // field would reject this at DESERIALIZE time and take every other
        // setting in the file down with it.
        let cfg: crate::config::DarkmuxConfig =
            serde_json::from_str(r#"{"power":{"min_battery_pct":300},"lms_bin":"lms"}"#)
                .expect("a hand-written out-of-range floor must not brick the config");
        assert_eq!(cfg.power.and_then(|p| p.min_battery_pct), Some(300));
        assert_eq!(cfg.lms_bin.as_deref(), Some("lms"), "the rest of the file still loaded");
    }

    // ── role_profiles / role_profile (#1475 packet 1) ──
    // Under the empty test config (#811) the map is empty and every role is
    // unmapped — the fresh-user floor. Populated-map resolution is exercised by
    // `darkmux_profiles::resolve_role_profile_with` (the pure core that takes the
    // mapped name explicitly, so it doesn't depend on the process-wide config()).
    #[test]
    fn role_profile_unset_is_empty_and_none() {
        assert!(role_profiles().is_empty(), "empty test config → no role bindings");
        assert_eq!(role_profile("judge"), None, "unmapped role → None (caller uses default_profile)");
    }

    #[test]
    fn padded_role_key_resolves_same_as_doctor_reports() {
        // (#1475 packet 1) A hand-edited padded key (`" judge"`) must resolve the
        // SAME binding doctor validates. Doctor reads `role_profiles()` (→
        // `normalize_role_profiles`), resolution reads `role_profile()` (→
        // `lookup_role_profile` → the same normalizer). This asserts they can't
        // diverge: the padded key is doctor-visible AND resolution finds it — no
        // "doctor says fine / resolution silently falls back to default" split.
        let mut raw = std::collections::BTreeMap::new();
        raw.insert(" judge".to_string(), "qwen35b".to_string());

        // Doctor's view: the padded key reads under its trimmed name.
        let doctor_view = normalize_role_profiles(Some(&raw));
        assert_eq!(
            doctor_view.get("judge"),
            Some(&"qwen35b".to_string()),
            "doctor validates the padded key under its trimmed name"
        );

        // Resolution's view: the SAME binding is found — no silent divergence.
        assert_eq!(
            lookup_role_profile(Some(&raw), "judge"),
            Some("qwen35b".to_string()),
            "resolution finds the binding doctor reported (not None → default fallback)"
        );

        // And they agree key-for-key across the whole doctor-visible map.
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
        // A trailing-slash base is trimmed so callers' `/v1/...` can't double up.
        unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", "http://host:1234/"); }
        assert_eq!(lmstudio_url(), "http://host:1234");
        // Default (no env/config) is the bare base, no trailing slash.
        unsafe { std::env::remove_var("DARKMUX_LMSTUDIO_URL"); }
        assert_eq!(lmstudio_url(), "http://localhost:1234");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
    }

    /// (#3827) An `lmstudio_url` with no `scheme://` is a problem, named by
    /// where it was set and the form it takes, never by the value itself
    /// (it may carry credentials). A URL with a scheme, and the built-in
    /// default, are not.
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

    /// (#3827 review F1) A scheme with no host after it (and after any
    /// userinfo) is as undialable as no scheme: refused, the same way
    /// whether the value is checked as typed or as resolved (the resolver
    /// trims a trailing `/`, so `http://` resolves to `http:`), and never
    /// with a reason that contradicts what was typed.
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
        // A trailing `/` the resolver trims is not a problem either way.
        assert!(lmstudio_url_problem_of("http://localhost:1234/", Source::Config).is_none());
    }

    /// (#3827) A scheme-less `lmstudio_url` refuses every scope's preflight:
    /// every scope can reach a model at LM Studio's address.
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

    // ── (#2093) Hooks — env/default tier only (the config tier is empty by
    // construction in test builds; per-rule config-tier behavior is tested
    // in darkmux-flow against real `HookRule`/`HookMatch` values instead). ──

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
        // No config tier in test builds → default only. Lenient suffix
        // (matches `lab_dir`'s own convention) since the test-isolated
        // fallback path differs from the real `~/.darkmux/hooks` shape.
        let dir = hooks_outbox_dir();
        assert!(dir.ends_with("hooks"), "default outbox dir should end in a `hooks` dir, got {}", dir.display());
    }

    /// (#2093 merge-gate finding 8) `hooks_outbox_dir` resolves under
    /// `paths::resolve` — same root every other darkmux directory
    /// resolves under — so `DARKMUX_HOME` scopes it too. Before this fix
    /// it went straight to `dirs::home_dir()`, so a `DARKMUX_HOME`-scoped
    /// install (a relocated root, or test isolation) still wrote hook
    /// outbox files to the OPERATOR'S REAL `~/.darkmux/hooks` regardless.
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

    // (#2305) `#[serial]` because this READS a key another test WRITES.
    // `hooks_rules_empty_by_default` and the outbox-cap default below both
    // assert the built-in tier, and their env-setting neighbours are already
    // serial — but `serial_test` only excludes among ANNOTATED tests, so an
    // unannotated reader still runs inside a serial writer's set/restore
    // window. Observed live in CI: `hooks_max_outbox_mb_defaults_to_256` read
    // `5`, the value `hooks_max_outbox_mb_env_overrides_the_default` installs,
    // against an expected `256`. Serializing the writer is necessary and not
    // sufficient; the readers need it too.
    #[serial_test::serial]
    #[test]
    fn hooks_rules_empty_by_default() {
        assert!(hooks_rules().is_empty(), "no config tier in test builds → no rules");
    }

    // ─── (#2093 merge-gate finding 5) hard outbox cap ────────────────────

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

    // ─── (#2450) cache_dir / runtime_cache_dir must honor DARKMUX_HOME ──

    /// Probed (not assumed from shape) — confirmed `runtime_cache_dir()` went
    /// straight to `dirs::home_dir()` before this fix, the same bug class as
    /// `fleet_file`. Mirrors `fleet_file_honors_darkmux_home` exactly.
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

    /// Probed (not assumed from shape) — confirmed `cache_dir()` went straight
    /// to `dirs::home_dir()` before this fix, the same bug class as
    /// `fleet_file`. Mirrors `fleet_file_honors_darkmux_home` exactly.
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

    // ─── settable ⇒ read (#1665, "the missing third leg") ──────────────
    //
    // `config_cmd.rs` already closes settable⇔typed-field in both
    // directions (`every_with_defaults_key_is_settable` /
    // `every_keys_entry_resolves_to_a_typed_field`). Neither asks whether
    // a settable, typed field is actually CONSULTED by anything.
    // `feedback_injection` sat in exactly that gap before #1548: a real
    // accessor here, a real typed field, a config key that round-tripped
    // through `config set`/`config get` cleanly — and zero callers
    // anywhere in the tree. This guard would have caught it before it
    // shipped, and exists so the next one doesn't need a fable audit to
    // surface it.

    /// A settable value whose ONLY reader is a differently-named derived
    /// function (so the `_with_source`-suffix grouping below can't find
    /// it on its own). Add an entry here — never silently widen the
    /// suffix rule — when a value is read exclusively through a helper
    /// whose name doesn't share the base's prefix.
    const DERIVED_READER_ALIASES: &[(&str, &str)] = &[];

    /// Accessors this guard KNOWS are currently unread outside their own
    /// unit test, each with a tracking issue — named in place rather than
    /// silently excluded, the same discipline `coder_phase.rs` (#1352) uses
    /// for a documented narrowing. Grow this list only with a linked issue, never to
    /// silence a failure without one.
    // (#1665 review CONSIDER 5) a hosted-cap accessor (#2681) was here —
    // found BY this guard while it was being written, then resolved in the
    // same review pass: the real `run_step_graph` call sites now resolve
    // it, and its default moved from the old placeholder `4` down to `1`
    // in the same change, so wiring it is behavior-preserving (see
    // that accessor's own doc). No known gaps remain; keep this
    // list empty rather than deleting it so the NEXT dead knob has an
    // obvious place to land.
    const KNOWN_GAPS: &[(&str, &str)] = &[];

    /// Every top-level (column-0) `pub fn <name>(` in `src`, in the same
    /// spirit as `dispatch_internal_tests.rs`'s `top_level_function_spans`
    /// — a plain line scan, not a real parser, because the input is this
    /// crate's own well-formatted source, not arbitrary Rust.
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

    /// `text` with every LINE-STYLE comment (`//`, `///`, `//!`) dropped —
    /// so a doc comment merely NAMING an accessor at the START of its own
    /// line (e.g. "resolved via `config_access::foo`") can't satisfy
    /// this guard the way an actual call site does. Line-level, not
    /// token-level: matches this codebase's own precedent
    /// (`liveness_conformance`'s `body.contains(...)` textual checks) of
    /// accepting a known, narrow gap rather than writing a full Rust
    /// tokenizer for a test.
    ///
    /// **Stated honestly (#1665 review CONSIDER 4), the gaps this does NOT
    /// close** — none exploited by any accessor in this file today, which
    /// is exactly why they're safe to name rather than fix:
    /// a trailing `// comment` on a real code line still counts as code
    /// (by design — see above); a block comment (`/* ... */`) is NOT
    /// stripped at all, so `/* foo( */` would satisfy the guard the
    /// same as a real call; and this is a substring scan over TEXT, not a
    /// parse of Rust semantics, so a string literal containing an
    /// accessor's name (`"foo("`) would satisfy it too. The guard
    /// proves "no textual match anywhere else in the repo", which is
    /// strong evidence of a real dead knob when it fails, but is not a
    /// call-graph — read a passing run as "nothing obviously references
    /// this", not as a formal proof of a real caller.
    fn strip_comment_lines(text: &str) -> String {
        text.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    /// Every `.rs` file under `root`, skipping VCS/build/vendor dirs —
    /// deliberately walks the WHOLE workspace (`src/`, every `crates/*/`,
    /// `runtime/`), not just this crate, because a config value's real
    /// reader can live in any of them.
    ///
    /// **A physical directory walk, not a Cargo workspace query (#1665
    /// review CONSIDER 4):** this also descends into any `.rs` file that
    /// happens to sit under `repo_root` in a crate `Cargo.toml`'s
    /// `[workspace].members` never lists — code the real `cargo build
    /// --workspace` this repo actually ships never compiles. A reader
    /// that lives ONLY in such a crate would still satisfy this guard,
    /// even though it can never run. Not exploited by any accessor today.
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

        // Repo root: crates/darkmux-types/../..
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
            // (#1665 review CONSIDER 4) Stated as what this guard actually
            // checks, not an overclaim about "any caller": a textual
            // substring match for `name(`/`::name` anywhere else in this
            // repository's `.rs` files, excluding this file's own
            // top-level `//` comments. It is NOT a call graph — see
            // `strip_comment_lines`/`collect_rs_files`'s own docs for the
            // named (currently unexploited) gaps: a match in another
            // file's OWN unit test still counts, a block comment
            // (`/* ... */`) is never stripped, a string literal naming the
            // accessor would count, and the walk isn't scoped to crates
            // this workspace's `cargo build --workspace` actually compiles.
            "these config_access accessors (or their `_with_source`/alias \
             siblings) have NO textual match anywhere else in this repository's \
             `.rs` files — a settable, typed config field with no apparent \
             reader anywhere is exactly the #1548/#1665 dead-knob shape. \
             Either wire a real reader, or add a KNOWN_GAPS entry with a \
             tracking issue: {unread:?}"
        );

        // The KNOWN_GAPS list itself must not silently rot into "still
        // unread, nobody's tracking it": every entry named there must
        // ACTUALLY be unread today. A gap that gets wired up (like
        // `feedback_injection` was, by #1548) must have its allowance
        // removed in the same PR, or this test would stop testing
        // anything for that key ever again.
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

    // ── (#2774 round-3 C7) ONE boolean vocabulary, finished ──

    /// Round 2's commit claimed "one vocabulary"; round 3 measured three
    /// still in this file — the new `parse_bool_token(..).unwrap_or(true)`
    /// opt-OUT family, a hand-rolled fail-CLOSED `matches!` family
    /// (`cmd_enabled`, `hooks_enabled`, `strict_selection`), and
    /// `feedback_injection_with_source`, which had the opt-out SHAPE but
    /// was case-SENSITIVE. The proof was two knobs disagreeing on the same
    /// token: `DARKMUX_FEEDBACK_INJECTION=OFF` resolved `true` while
    /// `DARKMUX_THERMAL_ENABLED=OFF` resolved `false`.
    ///
    /// Behavioral, across both families, on the tokens that used to split.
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

        // Every FALSY spelling disables every knob in both families.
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
        // Every TRUTHY spelling enables every knob in both families.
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
        // An UNRECOGNIZED token is where the two families legitimately
        // differ, and the difference is the POINT: an opt-out must not be
        // turned off by a typo, an opt-in must not be turned on by one.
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

    /// The source-level half, so a NEW hand-rolled boolean vocabulary
    /// cannot be added without this going red. A behavioral test only
    /// covers the accessors it happens to name; this covers the file.
    #[test]
    fn no_accessor_hand_rolls_its_own_boolean_token_set() {
        let source = include_str!("config_access.rs");
        // The two shapes round 3 found: a `matches!` over truthy literals
        // and a `!matches!` over falsy ones. ASSEMBLED AT RUNTIME, never
        // spelled as one literal — a literal here matches ITSELF in the
        // included source, which is exactly how the first draft of this
        // test went red against nothing but its own body.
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

    /// (#2774 round-3 C4) Thermal-state tokens normalize at RESOLUTION, so
    /// the governor's band resolution (`thermal_bands::ThermalBands`, which
    /// matches `THERMAL_STATES` exactly) and `darkmux doctor`'s validation
    /// can never disagree about the same config.
    ///
    /// **This one sets the ENV tier**; the CONFIG tier — a hand-edited
    /// `config.json` carrying `"Serious"`, which is the case C4 was
    /// actually about — has its own test below.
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

    /// (#2774 round-4 C5) The CONFIG tier, which is the tier C4 was about.
    ///
    /// C4's defect was a hand-edited `config.json` carrying `"Serious"` —
    /// doctor lowercased before validating, the governor compared raw, and
    /// the two disagreed. Both of round 3's tests for it set the ENV tier
    /// only. The config tier is correct by construction (the normalizer
    /// wraps the WHOLE precedence chain, not just the env branch) but
    /// nothing executed it, so a future edit that moved
    /// the normalization inside the `env_str(...)` arm would pass
    /// both tests while restoring the exact defect.
    #[cfg(feature = "test-support")]
    #[serial_test::serial]
    #[test]
    fn thermal_state_tokens_normalize_from_the_config_tier_too() {
        let prev_p = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        let prev_r = std::env::var("DARKMUX_THERMAL_RESUME_AT").ok();
        // The env tier must be OUT of the way, or this would test it again.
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

        // Guard dropped: back to the built-in defaults, which are already
        // canonical.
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

    /// (#2774 round-6 MF2) `max_pause_ms = 0` means an UNBOUNDED episode on
    /// the host side, and that reading must NOT leak into the pace-file
    /// staleness window.
    ///
    /// The container computes `now - written_at > max_pause_ms`
    /// (`runtime/src/pace.rs::is_expired`). Forwarding a literal `0` makes
    /// every pause expire on the next poll — the runtime racing at full
    /// speed on a machine the host believes it has stopped, which is
    /// strictly worse than the tautology MF2 removed. So the unbounded
    /// reading resolves to the built-in default HERE, while
    /// `thermal_max_pause_ms` keeps returning the operator's `0` for the
    /// episode cap that genuinely is unbounded.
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

        // A real value passes through both readings unchanged.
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
    // ── (#2765) serve.port / serve.bind, and the client-side address ──
    //
    // The bug these lock down was an ASYMMETRY, not a missing value: the
    // server took its port from one place and every client took it from a
    // hardcoded literal, so a daemon on a configured port went invisible to
    // all of them at once with nothing reporting an error. The assertions
    // that matter are therefore about ONE resolution being shared, and
    // about the wildcard case a naive `format!("{bind}:{port}")` gets
    // silently wrong.

    #[serial_test::serial]
    #[test]
    fn serve_port_env_beats_config_beats_default() {
        let k = "DARKMUX_SERVE_PORT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k); }

        let (v, src) = serve_port_with_source();
        assert_eq!(v, SERVE_PORT_DEFAULT, "the built-in tier");
        assert_eq!(src, Source::BuiltIn);
        // Config tier: the process-wide `config()` under test is the empty
        // test config (#811), so the ORDERING and the key are exercised
        // through the same picker the accessor uses.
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

        // An unparseable env value falls through rather than panicking —
        // the same leniency every other numeric knob here has.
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

    /// (#2988 follow-up) `serve.read_auth`: env beats config beats the
    /// built-in `false`. An env value that is not a boolean word turns read
    /// auth ON: a typo in a security switch fails toward requiring the
    /// token, never toward open reads.
    #[test]
    fn serve_read_auth_env_beats_config_beats_default_and_fails_closed() {
        assert_eq!(resolve_serve_read_auth(None, None), (false, Source::BuiltIn));
        assert_eq!(resolve_serve_read_auth(None, Some(true)), (true, Source::Config));
        assert_eq!(resolve_serve_read_auth(Some("off".into()), Some(true)), (false, Source::Env));
        assert_eq!(resolve_serve_read_auth(Some("on".into()), Some(false)), (true, Source::Env));
        assert_eq!(resolve_serve_read_auth(Some("of".into()), None), (true, Source::Env), "a typo fails closed");
    }

    /// (#2988 follow-up) `serve.token_keychain` is config-only, default
    /// `false`.
    #[test]
    fn serve_token_keychain_reads_the_serve_block() {
        let on = crate::config::DarkmuxConfig {
            serve: Some(crate::config::ServeConfig { token_keychain: Some(true), ..Default::default() }),
            ..Default::default()
        };
        assert!(serve_token_keychain_from(&on));
        assert!(!serve_token_keychain_from(&crate::config::DarkmuxConfig::default()));
    }

    /// The CLIENT address is not simply `bind:port`. A wildcard bind is a
    /// directive ("every interface"), never a destination — probing
    /// `0.0.0.0` is unspecified-to-hostile across platforms, and a daemon
    /// bound to all interfaces is by definition also listening on loopback.
    #[test]
    fn a_wildcard_bind_is_probed_on_loopback_not_at_the_wildcard() {
        assert_eq!(format_client_addr("0.0.0.0", 8799), "127.0.0.1:8799");
        assert_eq!(format_client_addr("::", 8799), "127.0.0.1:8799");
        // An empty / whitespace bind is the same "nothing useful named"
        // case, not a reason to build `:8799`.
        assert_eq!(format_client_addr("", 8799), "127.0.0.1:8799");
        assert_eq!(format_client_addr("   ", 8799), "127.0.0.1:8799");
    }

    /// A SPECIFIC bind is honored verbatim — an operator who bound one
    /// interface meant that interface, and quietly probing loopback instead
    /// would recreate the issue's own "the client looks somewhere the
    /// daemon isn't" failure from the other direction.
    #[test]
    fn a_specific_bind_is_used_verbatim_and_ipv6_is_bracketed() {
        assert_eq!(format_client_addr("127.0.0.1", 8765), "127.0.0.1:8765");
        assert_eq!(format_client_addr("100.64.0.2", 8799), "100.64.0.2:8799");
        // Bracketed so the result parses as a `SocketAddr` — an unbracketed
        // `::1:8799` is ambiguous and every probe on it would fail closed.
        assert_eq!(format_client_addr("::1", 8799), "[::1]:8799");
        assert!(format_client_addr("::1", 8799).parse::<std::net::SocketAddr>().is_ok());
        // A hostname is not an IP literal and is passed through for the
        // caller to resolve.
        assert_eq!(format_client_addr("localhost", 8799), "localhost:8799");
    }

    /// (#2782 MF2) The LISTEN address keeps a wildcard as a wildcard — the
    /// one behavior that separates it from [`format_client_addr`], and the
    /// reason both exist.
    ///
    /// `doctor`'s `serve address` row printed the client address under a
    /// label built from the BIND's provenance, so `0.0.0.0` rendered as
    /// `127.0.0.1:8765 (… bind from DARKMUX_SERVE_BIND env)` and the value
    /// the operator set appeared nowhere. Collapsing here would put that
    /// defect back one layer down, where nothing above could see it.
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
        // Everywhere else the two agree, which is why the doctor row prints
        // one address in the common case rather than two.
        for bind in ["127.0.0.1", "192.0.2.10", "::1", "localhost"] {
            assert_eq!(
                format_listen_addr(bind, 8799),
                format_client_addr(bind, 8799),
                "a specific bind is both where it listens and where a client goes: {bind}"
            );
        }
        // An empty bind is "nothing useful named", not a reason to build `:8765`.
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

    /// The promise: a daemon started with `--port N` is found by every client.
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

    /// The whole point of #2765: the address a CLIENT probes and the port
    /// the DAEMON is told to bind resolve from the same place, so they
    /// cannot disagree. A fix that only gave the server a config tier would
    /// have left the defect exactly where it was.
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

    // ── (#3453) rec, the Flint engine's command: env, then
    //    `engines.flint.bin`, then the bare name, anchored like `lms_bin`.
    #[serial_test::serial]
    #[test]
    fn flint_bin_resolves_env_then_config_then_the_bare_name() {
        let k = "DARKMUX_FLINT_BIN";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // The bare name, or rec's install on a machine whose PATH lacks it
        // (#3706; pinned in `a_bare_rec_from_any_tier_is_looked_up_and_a_path_is_kept`).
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

    // ── (#3448) the Tensorfold binary: env, then `engines.tensorfold.bin`,
    //    then the bare name, with a relative path anchored like `lms_bin`.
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
