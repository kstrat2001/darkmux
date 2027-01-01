//! darkmux-types: the profile registry schema and the workspace-path resolver, shared by every crate.

pub mod checkout;
#[cfg(unix)]
pub mod child_registry;
pub mod client_capability;
pub mod client_code;
pub mod config;
pub mod config_access;
pub mod config_enum;
pub mod daemon_record;
pub mod engine_record;
pub mod data_version;
pub mod default_engine;
pub mod diagnostics;
pub mod dispatch_liveness;
pub mod endpoint;
mod engine_args;
pub mod provider;
#[cfg(any(test, feature = "test-support"))]
pub mod env_audit;
pub mod execution_id;
#[cfg(unix)]
pub mod flock;
pub mod host_git;
#[cfg(unix)]
pub mod interrupt;
pub mod param_scalar;
pub mod panel_audience;
pub mod paths;
pub mod project_files;
pub mod profile_address;
pub mod memory_pressure;
pub mod numeric_env;
pub mod residency_lease;
pub mod residency_lock;
pub mod residency_reservation;
pub mod run_pause;
pub mod session_id;
pub mod sha256;
pub mod shell;
pub mod size;
/// Why: #2695.
#[cfg(any(test, feature = "test-support"))]
pub mod test_isolation;
/// Why: #3488.
#[cfg(all(unix, any(test, feature = "test-support")))]
pub mod test_ports;
pub mod style;
pub use darkmux_trajectory::url_authority;
pub mod user_files;
pub(crate) mod unicode_tables;
pub mod workdir;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use endpoint::{
    AssistantPrefill, CredentialSource, Dialect, Lenient, EndpointAuth, EndpointAuthType, EndpointError, EndpointKind, EndpointSource,
    BudgetPolicy, Hardware, HardwareBasis, ManagedBackend, ModelEndpoint, UsageLimits, UsageWindow, WindowBudget,
};

/// The running build's identifier (`build.rs` bakes `DARKMUX_BUILD_TAG`): `<version> (release)`,
/// `<version> (release <sha>)`, `<version> (<sha>✱)` for a dirty git build, or bare `<version>`. Why: #1129, #3373.
/// A rebuilt dev build can miss the `✱` after an unstaged edit: see `build.rs`. Why: #3807.
pub fn build_version() -> String {
    let v = env!("CARGO_PKG_VERSION");
    match option_env!("DARKMUX_BUILD_TAG") {
        Some(tag) if !tag.is_empty() => format!("{v} ({tag})"),
        _ => v.to_string(),
    }
}

/// What built the running darkmux, as `build.rs` baked it: the record a run
/// keeps of the darkmux that ran it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuildInfo {
    pub version: String,
    /// The full commit; `None` for a build without git AND without a stamped
    /// `DARKMUX_COMMIT` (a release tarball, #3373).
    pub commit: Option<String>,
    /// `None` when the build says neither (a source tarball without the flag
    /// and without the commit env).
    pub build: Option<BuildKind>,
}

/// A release build, or any other: a main checkout, a branch, a dirty tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildKind {
    Release,
    Dev,
}

pub fn build_info() -> BuildInfo {
    build_info_from(
        env!("CARGO_PKG_VERSION"),
        option_env!("DARKMUX_BUILD_COMMIT").unwrap_or_default(),
        option_env!("DARKMUX_BUILD_KIND").unwrap_or_default(),
    )
}

fn build_info_from(version: &str, commit: &str, kind: &str) -> BuildInfo {
    BuildInfo {
        version: version.to_string(),
        commit: (!commit.is_empty()).then(|| commit.to_string()),
        build: match kind {
            "release" => Some(BuildKind::Release),
            "dev" => Some(BuildKind::Dev),
            _ => None,
        },
    }
}

#[cfg(test)]
mod build_info_tests {
    use super::*;

    #[test]
    fn build_info_reads_what_build_rs_baked() {
        let b = build_info_from("5.4.0", "0123456789abcdef0123456789abcdef01234567", "release");
        assert_eq!(b.build, Some(BuildKind::Release));
        assert_eq!(b.commit.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
        let tarball = build_info_from("5.4.0", "", "");
        assert_eq!((tarball.commit, tarball.build), (None, None));
        assert_eq!(build_info_from("5.4.0", "abc1234", "dev").build, Some(BuildKind::Dev));
    }

    #[test]
    fn a_tarball_release_with_env_commit_bakes_full_commit_and_release_kind() {
        // Why: #3373.
        let b = build_info_from("5.6.0", "0123456789abcdef0123456789abcdef01234567", "release");
        assert_eq!(b.build, Some(BuildKind::Release));
        assert_eq!(b.commit.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));

        let no_commit = build_info_from("5.6.0", "", "release");
        assert_eq!((no_commit.commit, no_commit.build), (None, Some(BuildKind::Release)));
    }

    #[test]
    fn this_build_is_consistent_with_its_tag() {
        let b = build_info();
        let tag = build_version();
        match b.build {
            Some(BuildKind::Release) => assert!(tag.contains("(release")),
            Some(BuildKind::Dev) => assert!(!tag.contains("release")),
            None => assert!(b.commit.is_none()),
        }
    }
}

// Why: #3373: `cargo test` does not compile a `#[cfg(test)]` module inside a build script.
#[cfg(test)]
#[allow(dead_code)]
#[path = "../build.rs"]
mod build_script;

/// A model capability a role requests and a profile model offers. An unknown variant fails to
/// deserialize (no silent zero weight). Why: #450.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Code,
    Reasoning,
    InstructionFollowing,
    AgenticToolUse,
}

/// A weighted capability profile; an absent key is weight 0 and only the ratios matter. Why: #450.
pub type CapabilityProfile = BTreeMap<Capability, f32>;

/// The `CapabilityProfile` schema for the unknown-key gate: each `Capability` token is the only valid key.
/// Why: #3906 (schemars drops a documented enum's key type).
pub struct CapabilityProfileSchema;

impl schemars::JsonSchema for CapabilityProfileSchema {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CapabilityProfile".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let enum_schema = schemars::schema_for!(Capability).to_value();
        let tokens = user_files::enum_tokens(&enum_schema);
        schemars::json_schema!({
            "type": "object",
            "additionalProperties": {"type": "number"},
            "propertyNames": {"enum": tokens},
        })
    }
}

// Why: #2310.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProfileModel {
    pub id: String,
    /// Context window: the load parameter for a managed model (required at resolution, `require_n_ctx`),
    /// a declared ceiling for an endpoint model. Why: #1282, #1269.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u32>,
    /// The most output tokens one reply may hold, when the provider caps it below the window. Declared, never guessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    /// Capability vector: `darkmux_crew::select::select_model` scores a role's requested capabilities
    /// against it, so setting it can change which model a dispatch runs on. Why: #450, #1530.
    #[serde(default)]
    #[schemars(with = "CapabilityProfileSchema")]
    pub capabilities: CapabilityProfile,
    /// The `endpoints` id this model is served from; absent is the managed LM Studio default. Why: #2902.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "endpoint::endpoint_field")]
    #[schemars(with = "Option<endpoint::EndpointFieldSchema>")]
    pub endpoint: Option<ModelEndpoint>,
    /// Flags for the server darkmux starts for this model (Tensorfold or Flint only);
    /// `ProfileModel::engine_args_problem` refuses the ones darkmux sets itself. Why: #3448, #3453.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub engine_args: Vec<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// Why: #3448.
pub(crate) fn malformed_engine_arg(arg: &str) -> Option<String> {
    if arg.trim().is_empty() {
        return Some("`engine_args` holds an empty argument; remove it".to_string());
    }
    // A bare `--` would turn darkmux's own flags after it into positional arguments.
    if arg == "--" {
        return Some("`engine_args` holds `--`, which would make darkmux's own flags after it positional; remove it".to_string());
    }
    // A short flag could alias one darkmux sets; neither this check nor doctor's can tell which.
    let mut chars = arg.chars();
    if chars.next() == Some('-') && chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return Some(format!(
            "`engine_args` holds the short flag `{}`; write its long `--` form, which darkmux can check",
            arg.split('=').next().unwrap_or(arg)
        ));
    }
    None
}

const TENSORFOLD_RESERVED: &[(&str, &str)] = &[
    ("--port", "darkmux sets it from the endpoint's `port`"),
    ("--host", "darkmux sets it: the server is bound to loopback"),
    ("--context", "darkmux sets it from the model's `n_ctx`"),
    ("--name", "darkmux sets it to the model's `darkmux:` name (contract 4)"),
    ("--alias", "the server answers only to the model's `darkmux:` name (contract 4)"),
    ("--api-key", "a secret does not belong in profiles.json"),
    ("--api-key-file", "a secret's file does not belong in profiles.json; darkmux serves on loopback with no key"),
];

fn reserved_engine_arg(arg: &str) -> Option<String> {
    if let Some(why) = malformed_engine_arg(arg) {
        return Some(why);
    }
    let flag = arg.split('=').next().unwrap_or(arg);
    if let Some((_, why)) = TENSORFOLD_RESERVED.iter().find(|(r, _)| *r == flag) {
        return Some(format!("`engine_args` names `{flag}`, which is not yours to pass: {why}. Remove it"));
    }
    // An engine that reads an abbreviation as the whole flag would take `--ho` as `--host`.
    let (full, why) = TENSORFOLD_RESERVED.iter().find(|(r, _)| flag.len() > 2 && r.starts_with(flag))?;
    Some(format!(
        "`engine_args` names `{flag}`, which abbreviates `{full}`, which is not yours to pass: {why}. Remove it"
    ))
}

fn variant_identifier_problem(key: &str, base: &str) -> String {
    format!(
        "`identifier` is set on `{key}`, a variant id: LM Studio may list a variant's load under its base key \
         (`{base}`), so an explicit identifier cannot tell this variant's load from another quantization's and the \
         wrong weights could answer. Drop the identifier; darkmux's default `darkmux:{key}` identifies the variant \
         exactly"
    )
}

impl ProfileModel {
    #[cfg(any(test, feature = "test-support"))]
    pub fn hosted_for_test(id: &str, n_ctx: Option<u32>, endpoint_json: serde_json::Value) -> Self {
        let mut ep: ModelEndpoint = serde_json::from_value(endpoint_json).expect("a valid endpoint definition");
        ep.source = EndpointSource::Named("azure".to_string());
        ProfileModel { id: id.to_string(), n_ctx, endpoint: Some(ep), ..Default::default() }
    }

    /// What darkmux does at this model's endpoint: THE classification every consumer reads. Why: #2902.
    pub fn endpoint_kind(&self) -> Result<EndpointKind, EndpointError> {
        match &self.endpoint {
            None => Ok(EndpointKind::Managed(ManagedBackend::Lmstudio)),
            Some(ep) => ep.kind(),
        }
    }

    /// `false` for an unresolvable endpoint too: a model darkmux cannot place is never loaded on a guess.
    pub fn is_managed(&self) -> bool {
        self.endpoint_kind().is_ok_and(EndpointKind::is_managed)
    }

    /// Why this model's `engine_args` cannot be used, or `None`. Never echoes a flag's value (it may be a secret).
    /// Why: #3448.
    pub fn engine_args_problem(&self) -> Option<String> {
        if self.engine_args.is_empty() {
            return None;
        }
        match self.endpoint_kind() {
            Ok(EndpointKind::Managed(ManagedBackend::Tensorfold)) => {}
            // Why: #3453: rec has no `capabilities` command, so Flint's whole flag set is checked here.
            Ok(EndpointKind::Managed(ManagedBackend::Flint)) => return engine_args::flint_problem(&self.engine_args),
            Ok(EndpointKind::Managed(other)) => {
                return Some(format!(
                    "`engine_args` are flags for a server darkmux starts, which needs an endpoint with \
                     `\"managed\": \"tensorfold\"` or `\"managed\": \"flint\"`; this model is loaded into `{}`, which \
                     takes none. Remove them",
                    crate::config_enum::ConfigEnum::token(other)
                ));
            }
            Ok(EndpointKind::Unmanaged) => {
                return Some("`engine_args` are flags for a server darkmux starts, which needs an endpoint with \
                     `\"managed\": \"tensorfold\"` or `\"managed\": \"flint\"`; this model's endpoint is one darkmux \
                     only sends requests to. Remove them"
                    .to_string());
            }
            Err(_) => return None, // the endpoint's own refusal names it
        }
        self.engine_args.iter().find_map(|arg| reserved_engine_arg(arg))
    }

    /// Why an explicit `identifier` cannot be used on LM Studio: one equal to the bare key names the operator's
    /// own load (contract 4), and one on a variant id cannot tell quantizations apart. Why: #3652.
    pub fn identifier_problem(&self) -> Option<String> {
        let identifier = self.identifier.as_deref()?;
        if !self.on_lmstudio() {
            return None;
        }
        let key = self.bare_key();
        if let Some((base, _)) = key.split_once('@') {
            return Some(variant_identifier_problem(key, base));
        }
        (identifier == key).then(|| {
            format!(
                "`identifier` is `{identifier}`, the model key LM Studio names a load of this model made without an \
                 identifier (from its app, or a bare `lms load`), so darkmux could not tell its own instance from \
                 that one and `darkmux machine eject` could not reclaim it. Use `darkmux:{key}`, an identifier \
                 distinct from the model key, or no `identifier` (darkmux then loads under `darkmux:{key}`)"
            )
        })
    }

    fn on_lmstudio(&self) -> bool {
        matches!(self.endpoint_kind(), Ok(EndpointKind::Managed(ManagedBackend::Lmstudio)))
    }

    fn bare_key(&self) -> &str {
        self.id.strip_prefix("darkmux:").unwrap_or(&self.id)
    }

    /// The `darkmux:` identifier and bare key this LM Studio model loads under; two keys under one identifier
    /// would reuse each other's load (`config_enum::shared_darkmux_identifiers`).
    pub fn darkmux_load_name(&self) -> Option<(String, &str)> {
        if !self.on_lmstudio() {
            return None;
        }
        let key = self.bare_key();
        let identifier = self.identifier.clone().unwrap_or_else(|| format!("darkmux:{key}"));
        identifier.starts_with("darkmux:").then_some((identifier, key))
    }

    /// THE n_ctx rule: a managed model must declare the window it is loaded at. Why: #2902.
    pub fn missing_managed_n_ctx(&self) -> bool {
        self.is_managed() && self.n_ctx.is_none()
    }

    /// Every path that loads the model resolves its window here; unmanaged paths must not call this. Why: #1282.
    pub fn require_n_ctx(&self) -> anyhow::Result<u32> {
        self.n_ctx.ok_or_else(|| {
            anyhow::anyhow!(
                "darkmux: model \"{}\" is local (no remote endpoint) but declares no `n_ctx` — \
                 a local load needs a context window. Add `n_ctx` to the model's registry \
                 entry (or an `endpoint` block if it's actually hosted); `darkmux doctor` \
                 lists affected entries. (#1282)",
                self.id
            )
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProfileRuntime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<RuntimeCompactionConfig>,
}

/// Why: #352 (the consumer is a later step).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct Tier1Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eviction_after_unreferenced_turns: Option<u32>,
}

/// Why: #352 (the consumer is a later step).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct Tier2Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slot_caps: BTreeMap<String, u32>,
}

/// Why: #352 (the consumer is a later step).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct ReserveConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bail_after_token_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bail_after_compactions: Option<u32>,
}

/// Profile-level compaction config; typed fields and `extras` serialize at one nest level. Why: #354, #372.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CompactionStrategy {
    Narrative,
    StructuredSlot,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RuntimeCompactionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<CompactionStrategy>,
    /// Absolute compaction trigger in tokens; whichever of this and `threshold_ratio` fires first wins.
    /// Why: #357, #368.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_tokens: Option<u64>,
    /// Compaction trigger as a fraction (0.1 to 0.9) of the loaded window. Why: #368.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier1: Option<Tier1Config>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier2: Option<Tier2Config>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve: Option<ReserveConfig>,
    /// Text appended to the structured-slot compactor's system prompt. Why: #383.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    /// Unrecognized keys, kept so a hand-edited `profiles.json` round-trips; nothing reads them.
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

// Why: #1426 (the `hooks` blocks retired with `swap`; the unknown-key gate refuses one).

/// Machine-level bindings for darkmux's own jobs, apart from any profile. Why: #590.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RegistryInternal {
    /// The machine's utility model (compaction, radio routing). Never selectable for a task, and absent
    /// means compaction is off, not a default. Why: #2914, #2571.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_utility_binding")]
    pub utility: Option<UtilityBinding>,
}

/// The `internal.utility` object; the bare-string spelling was removed in 4.0. Why: #2914.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UtilityBinding {
    pub id: String,
    /// `None` is undeclared: a consumer that needs a window falls back to a named default and says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u32>,
    /// The `endpoints` id the utility model is served from; on an unmanaged endpoint darkmux only sends.
    /// Why: #3207.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

fn bare_utility_line(id: &str) -> String {
    format!(
        "`internal.utility` is a bare string (\"{id}\"), which 5.0 removed: write \
         `\"utility\": {{ \"id\": \"{id}\", \"n_ctx\": <the window it is loaded at> }}`"
    )
}

/// A document's bare-string `internal.utility`: its dotted path and operator line. Reads the document,
/// since such a document does not parse into the typed registry.
pub fn bare_utility_in(doc: &serde_json::Value) -> Option<(&'static str, String)> {
    let id = doc.get("internal")?.get("utility")?.as_str()?;
    Some(("internal.utility", bare_utility_line(id)))
}

/// The object form only: `internal` is not per-entry-quarantined, so a vague error here stops every dispatch.
fn deserialize_utility_binding<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<UtilityBinding>, D::Error> {
    use serde::de::Error;
    match Option::<serde_json::Value>::deserialize(d)? {
        None => Ok(None),
        Some(serde_json::Value::String(id)) => Err(D::Error::custom(bare_utility_line(&id))),
        Some(other) => serde_json::from_value(other).map(Some).map_err(D::Error::custom),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub models: Vec<ProfileModel>,
    /// The default model id `select_model` falls back to on a tie; `None` means the first of `models[]`. Why: #590.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<ProfileRuntime>,
    /// Free-form by contract and read by nothing. Why: #3035.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_when: Option<serde_json::Value>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

impl Profile {
    /// The explicit `default_model`, else the first declared model; `None` only when `models[]` is empty. Why: #590.
    pub fn default_model_id(&self) -> Option<&str> {
        self.default_model
            .as_deref()
            .or_else(|| self.models.first().map(|m| m.id.as_str()))
    }
}

/// Semver of the `profiles.json` shape: an additive key is minor, a retype is major. Loading is lenient;
/// preflight refuses unknown keys (`user_files`). Why: #1222.
// Version history: `CHANGELOG.md` and each bump's issue; the full text is
// `git show 61e9072f1:crates/darkmux-types/src/lib.rs` (lines 816-888).
pub const PROFILES_SCHEMA_VERSION: &str = "2.3";

/// Scopes a review probe seat's draws to some fact families. Why: #1426.
// Why: #2310.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct BundleSelector {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fact_families: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bundles: Option<u32>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// A registry entry whose own typed parse failed, kept out instead of failing the load. Runtime-only.
/// Why: #1282.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantinedEntry {
    pub kind: QuarantinedEntryKind,
    pub name: String,
    pub error: String,
}

/// Why: #1426 (only profiles quarantine since the crews map retired).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuarantinedEntryKind {
    Profile,
    /// Why: #2902.
    Endpoint,
}

impl std::fmt::Display for QuarantinedEntryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuarantinedEntryKind::Profile => write!(f, "profile"),
            QuarantinedEntryKind::Endpoint => write!(f, "endpoint"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProfileRegistry {
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    // Why: #1426.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// Why: #590.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal: Option<RegistryInternal>,
    /// The endpoints profile models name by id. Why: #2902.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub endpoints: BTreeMap<String, ModelEndpoint>,
    // Why: #1426 (the `crews` map retired; review staffing comes from `darkmux_crew::resourcing`).
    /// Runtime-only: quarantined names are absent from `profiles`. Why: #1282.
    #[serde(skip)]
    pub quarantined: Vec<QuarantinedEntry>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

impl ProfileRegistry {
    /// The registry as a command prints it: see [`ModelEndpoint::shown`]. Never written back.
    pub fn shown(&self) -> Self {
        let endpoints = self.endpoints.iter().map(|(id, ep)| (id.clone(), ep.shown())).collect();
        let mut shown = ProfileRegistry { endpoints, ..self.clone() };
        let models = shown.profiles.values_mut().flat_map(|p| &mut p.models);
        models.flat_map(|m| m.extras.values_mut()).for_each(|v| *v = url_authority::REDACTED.into());
        shown
    }

    /// The registered utility model id, trimmed; a blank value is unset, so nothing loads a bare `darkmux:`.
    /// Why: #590, #2571.
    pub fn utility_model_id(&self) -> Option<&str> {
        self.internal
            .as_ref()
            .and_then(|i| i.utility.as_ref())
            .map(|u| u.id.trim())
            .filter(|s| !s.is_empty())
    }

    /// Since #2914 the only source of the compactor's own window.
    pub fn utility_model_n_ctx(&self) -> Option<u32> {
        self.utility_model_id()?;
        self.internal.as_ref().and_then(|i| i.utility.as_ref()).and_then(|u| u.n_ctx)
    }

    /// `internal.utility.endpoint` looked up in `endpoints`; `None` for no binding or a blank id. Why: #3207.
    pub fn utility_endpoint(&self) -> Option<ModelEndpoint> {
        self.utility_model_id()?;
        let id = self
            .internal
            .as_ref()
            .and_then(|i| i.utility.as_ref())
            .and_then(|u| u.endpoint.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some(self.endpoint_named(id))
    }

    pub fn utility_is_unmanaged(&self) -> bool {
        self.utility_endpoint().is_some_and(|ep| ep.is_served_elsewhere())
    }

    /// An unresolvable endpoint, and a registry declaring nothing, count as needing LM Studio. Why: #3207.
    pub fn needs_lmstudio(&self) -> bool {
        // Why: #3448, #3453.
        let elsewhere = |ep: &ModelEndpoint| ep.is_served_elsewhere() || ep.kind().is_ok_and(EndpointKind::starts_servers);
        let mut declared = false;
        for m in self.profiles.values().flat_map(|p| p.models.iter()) {
            declared = true;
            if !m.endpoint.as_ref().is_some_and(elsewhere) {
                return true;
            }
        }
        if self.utility_model_id().is_some() {
            declared = true;
            if !self.utility_endpoint().is_some_and(|ep| elsewhere(&ep)) {
                return true;
            }
        }
        !declared
    }

    /// The requested profile if defined here, else `default_profile`, else `None`. An undefined request
    /// falls through so a machine-agnostic caller can name the profile it wants. Why: #1054.
    pub fn resolve_active<'a>(&'a self, requested: Option<&str>) -> Option<(&'a str, &'a Profile)> {
        if let Some(name) = requested {
            if let Some((k, p)) = self.profiles.get_key_value(name) {
                return Some((k.as_str(), p));
            }
        }
        let default_name = self.default_profile.as_deref()?;
        let profile = self.profiles.get(default_name)?;
        Some((default_name, profile))
    }

    /// Match every `"endpoint": "<id>"` to its `endpoints` definition; an undefined id stays `Unresolved`,
    /// refused at use. Why: #2902.
    pub fn materialize_endpoints(&mut self) {
        let endpoints = std::mem::take(&mut self.endpoints);
        for profile in self.profiles.values_mut() {
            for model in &mut profile.models {
                let Some(ep) = model.endpoint.as_mut() else { continue };
                let Some(id) = ep.named_id().map(str::to_string) else { continue };
                *ep = named_endpoint(&endpoints, &id);
            }
        }
        self.endpoints = endpoints;
    }

    /// Every model and utility binding that names no endpoint is on the default engine `id`. Why: #316.
    pub fn apply_default_engine(&mut self, id: &str) {
        let endpoint = self.endpoint_named(id);
        for model in self.profiles.values_mut().flat_map(|p| p.models.iter_mut()) {
            if model.endpoint.is_none() {
                model.endpoint = Some(endpoint.clone());
            }
        }
        if let Some(utility) = self.internal.as_mut().and_then(|i| i.utility.as_mut()) {
            if utility.endpoint.as_deref().map(str::trim).is_none_or(str::is_empty) {
                utility.endpoint = Some(id.to_string());
            }
        }
    }

    /// THE id lookup, shared by `materialize_endpoints` and a mission step's `config.endpoint`. Why: #2902.
    pub fn endpoint_named(&self, id: &str) -> ModelEndpoint {
        named_endpoint(&self.endpoints, id)
    }

    /// THE registry validation, with no I/O. Assumes `materialize_endpoints` has run. Why: #2902.
    pub fn validate(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (id, def) in &self.endpoints {
            if let Err(reason) = def.validate() {
                out.push(format!("endpoint \"{id}\": {reason}"));
            }
        }
        if let Some(EndpointSource::Unresolved(id)) = self.utility_endpoint().map(|e| e.source) {
            out.push(format!("internal.utility names endpoint \"{id}\", {}", self.unresolved_reason(&id)));
        }
        for (pname, profile) in &self.profiles {
            for m in &profile.models {
                if let Some(EndpointSource::Unresolved(id)) = m.endpoint.as_ref().map(|e| &e.source) {
                    out.push(format!(
                        "profile \"{pname}\" model \"{}\" names endpoint \"{id}\", {}",
                        m.id,
                        self.unresolved_reason(id)
                    ));
                }
                if m.missing_managed_n_ctx() {
                    out.push(format!(
                        "profile \"{pname}\" model \"{}\" is local (no endpoint) but declares no n_ctx: \
                         swap/dispatch on it will fail at resolution",
                        m.id
                    ));
                }
            }
        }
        out
    }

    fn unresolved_reason(&self, id: &str) -> String {
        let entry = self.quarantined.iter().filter(|q| q.kind == QuarantinedEntryKind::Endpoint);
        match entry.clone().find(|q| q.name == id).or_else(|| entry.clone().find(|q| q.name == "endpoints")) {
            Some(q) => format!("whose `endpoints` entry is quarantined ({})", q.error),
            None => "which `endpoints` does not define".to_string(),
        }
    }

    /// Every inline endpoint object in `doc` (refused in 4.0) with a unique id to move it to. Reads the
    /// document, since such a profile does not parse into the typed registry.
    pub fn inline_endpoint_rewrites(doc: &serde_json::Value) -> Vec<InlineEndpointRewrite> {
        let mut found: Vec<(String, ModelEndpoint)> = Vec::new(); // (path, definition)
        let profiles = doc.get("profiles").and_then(|p| p.as_object()).into_iter().flatten();
        for (pname, profile) in profiles {
            let models = profile.get("models").and_then(|m| m.as_array()).into_iter().flatten();
            for (i, model) in models.enumerate() {
                let Some(obj) = model.get("endpoint").filter(|e| e.is_object()) else { continue };
                let ep = serde_json::from_value::<ModelEndpoint>(obj.clone()).unwrap_or_default();
                found.push((format!("profiles.{pname}.models[{i}].endpoint"), ep));
            }
        }
        let taken: std::collections::BTreeSet<String> =
            doc.get("endpoints").and_then(|e| e.as_object()).into_iter().flat_map(|m| m.keys().cloned()).collect();
        let mut defs: Vec<(String, String, String)> = Vec::new(); // (key, host base, last segment)
        for (_, ep) in &found {
            let key = endpoint_key(ep);
            if defs.iter().any(|(k, _, _)| *k == key) {
                continue;
            }
            let base = ep.host().unwrap_or_else(|| "lmstudio".to_string());
            let last = ep
                .url
                .as_deref()
                .and_then(|u| u.split_once("://"))
                .and_then(|(_, rest)| rest.trim_end_matches('/').split_once('/'))
                .and_then(|(_, path)| path.rsplit('/').next())
                .filter(|seg| !seg.is_empty() && !seg.eq_ignore_ascii_case("v1"))
                .unwrap_or_default()
                .to_string();
            defs.push((key, base, last));
        }
        let mut taken = taken;
        let mut ids: BTreeMap<String, String> = BTreeMap::new();
        for (key, base, last) in &defs {
            let shared = defs.iter().filter(|(_, b, _)| b == base).count() > 1;
            let mut id = if shared && !last.is_empty() { format!("{base}-{last}") } else { base.clone() };
            let stem = id.clone();
            let mut n = 2;
            while taken.contains(&id) {
                id = format!("{stem}-{n}");
                n += 1;
            }
            taken.insert(id.clone());
            ids.insert(key.clone(), id);
        }
        found
            .into_iter()
            .map(|(path, ep)| {
                let suggested_id = ids.get(&endpoint_key(&ep)).cloned().unwrap_or_default();
                InlineEndpointRewrite { path, suggested_id }
            })
            .collect()
    }

    pub fn quarantine_error_for(&self, name: &str) -> Option<String> {
        self.quarantined
            .iter()
            .find(|q| q.kind == QuarantinedEntryKind::Profile && q.name == name)
            .map(|q| {
                format!(
                    "darkmux: profile \"{}\" is quarantined — its registry entry failed to \
                     parse: {}. Fix the entry, then verify with `darkmux doctor`. (#1282)",
                    name, q.error
                )
            })
    }
}

fn endpoint_key(ep: &ModelEndpoint) -> String {
    serde_json::to_string(ep).unwrap_or_default()
}

fn named_endpoint(endpoints: &BTreeMap<String, ModelEndpoint>, id: &str) -> ModelEndpoint {
    match endpoints.get(id) {
        Some(def) => ModelEndpoint { source: EndpointSource::Named(id.to_string()), ..def.clone() },
        None => ModelEndpoint::reference(id),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineEndpointRewrite {
    pub path: String,
    pub suggested_id: String,
}

impl InlineEndpointRewrite {
    pub fn line(&self) -> String {
        format!(
            "an inline endpoint object was removed in 5.0: declare it once under `endpoints` and name it by id. \
             Move this object to `endpoints.\"{id}\"` and write `\"endpoint\": \"{id}\"` on the model",
            id = self.suggested_id
        )
    }
}

// Why: #87, #1426.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct LoadedModel {
    pub identifier: String,
    pub model: String,
    pub status: String,
    pub size: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub context: u64,
    /// (#2917) How many requests LM Studio reports WAITING on this
    /// instance (`lms ps --json`'s `queued`, from its CLI's
    /// `modelProcessingStateSchema = {status, queued}`). `None` when the
    /// listing did not carry the field (an older `lms`, or the text
    /// fallback): absent is "not reported", never "zero". Optional on the
    /// wire both ways, so `/machine/status` stays readable by an older peer
    /// and an older peer's payload stays readable here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub queued: Option<u64>,
}

#[cfg(test)]
mod compaction_strategy_tests {
    //! Why: #372.
    use super::*;

    #[test]
    fn strategy_narrative_serializes_kebab() {
        let s = CompactionStrategy::Narrative;
        assert_eq!(serde_json::to_string(&s).unwrap(), "\"narrative\"");
    }

    #[test]
    fn strategy_structured_slot_serializes_kebab() {
        let s = CompactionStrategy::StructuredSlot;
        assert_eq!(serde_json::to_string(&s).unwrap(), "\"structured-slot\"");
    }

    #[test]
    fn strategy_round_trip_through_compaction_config() {
        let cfg = RuntimeCompactionConfig {
            strategy: Some(CompactionStrategy::StructuredSlot),
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"strategy\":\"structured-slot\""));
        let back: RuntimeCompactionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.strategy, Some(CompactionStrategy::StructuredSlot));
    }

    #[test]
    fn strategy_default_unset_is_none() {
        let cfg = RuntimeCompactionConfig::default();
        assert_eq!(cfg.strategy, None);
    }

    #[test]
    fn strategy_unknown_value_errors_at_parse() {
        let json = r#"{"strategy": "fancy-new-thing"}"#;
        let result: Result<RuntimeCompactionConfig, _> = serde_json::from_str(json);
        assert!(
            result.is_err(),
            "unknown strategy must error at parse time, not silently fall back"
        );
    }

    #[test]
    fn strategy_parses_narrative_from_kebab_string() {
        let json = r#"{"strategy": "narrative"}"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.strategy, Some(CompactionStrategy::Narrative));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Why: #1054.
    fn reg(profiles: &[&str], default: Option<&str>) -> ProfileRegistry {
        let mut map = std::collections::BTreeMap::new();
        for name in profiles {
            map.insert((*name).to_string(), Profile::default());
        }
        ProfileRegistry {
            profiles: map,
            default_profile: default.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn resolve_active_prefers_requested_when_defined() {
        let r = reg(&["review", "deep"], Some("deep"));
        let (name, _) = r.resolve_active(Some("review")).expect("review is defined");
        assert_eq!(name, "review");
    }

    #[test]
    fn resolve_active_falls_back_to_default_when_requested_undefined() {
        // A machine that has not defined the requested profile degrades to `default_profile`.
        let r = reg(&["deep"], Some("deep"));
        let (name, _) = r.resolve_active(Some("review")).expect("falls back to default");
        assert_eq!(name, "deep");
    }

    #[test]
    fn resolve_active_uses_default_when_no_request() {
        let r = reg(&["deep"], Some("deep"));
        let (name, _) = r.resolve_active(None).expect("default resolves");
        assert_eq!(name, "deep");
    }

    #[test]
    fn resolve_active_none_when_undefined_request_and_no_default() {
        let r = reg(&["deep"], None);
        assert!(r.resolve_active(Some("review")).is_none());
        assert!(r.resolve_active(None).is_none());
    }

    #[test]
    fn resolve_active_none_when_default_points_at_undefined_profile() {
        // A dangling default_profile resolves to nothing (caller probes)...
        let r = reg(&["deep"], Some("ghost"));
        assert!(r.resolve_active(None).is_none());
        // ...but a defined request still wins over the dangling default.
        let (name, _) = r.resolve_active(Some("deep")).expect("defined request wins");
        assert_eq!(name, "deep");
    }

    /// Why: #1282.
    #[test]
    fn quarantine_error_for_names_error_and_doctor_for_profiles_only() {
        let mut r = reg(&["fast"], Some("fast"));
        r.quarantined.push(QuarantinedEntry {
            kind: QuarantinedEntryKind::Profile,
            name: "broken".to_string(),
            error: "missing field `id`".to_string(),
        });
        let msg = r.quarantine_error_for("broken").expect("quarantined profile has a message");
        assert!(msg.contains("\"broken\""), "got: {msg}");
        assert!(msg.contains("missing field `id`"), "got: {msg}");
        assert!(msg.contains("darkmux doctor"), "got: {msg}");
        assert_eq!(r.quarantine_error_for("fast"), None);
    }

    #[test]
    fn profile_model_round_trips() {
        let m = ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            id: "x".to_string(),
            n_ctx: Some(32_000),
            capabilities: Default::default(),
            identifier: Some("alias".to_string()),
            extras: Default::default(),
        };
        let json = serde_json::to_string(&m).unwrap();
        let back: ProfileModel = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, "x");
        assert_eq!(back.n_ctx, Some(32_000));
        assert_eq!(back.identifier.as_deref(), Some("alias"));
    }

    #[test]
    fn profile_model_omits_none_identifier() {
        let m = ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            id: "x".to_string(),
            n_ctx: Some(1024),
            capabilities: Default::default(),
            identifier: None,
            extras: Default::default(),
        };
        let json = serde_json::to_string(&m).unwrap();
        assert!(!json.contains("identifier"));
    }

    /// Why: #1282.
    #[test]
    fn profile_model_n_ctx_absent_parses_and_round_trips_absent() {
        let json = r#"{
            "id": "gpt-4o",
            "endpoint": "azure"
        }"#;
        let m: ProfileModel = serde_json::from_str(json).unwrap();
        assert_eq!(m.n_ctx, None);
        assert!(!m.is_managed());
        let out = serde_json::to_string(&m).unwrap();
        assert!(!out.contains("n_ctx"), "absent n_ctx must stay absent: {out}");
        let back: ProfileModel = serde_json::from_str(&out).unwrap();
        assert_eq!(back.n_ctx, None);
    }

    #[test]
    fn require_n_ctx_errors_on_local_model_without_one() {
        let m: ProfileModel = serde_json::from_str(r#"{"id":"qwen"}"#).unwrap();
        assert!(m.is_managed());
        let err = m.require_n_ctx().unwrap_err().to_string();
        assert!(err.contains("qwen"), "error names the model: {err}");
        assert!(err.contains("n_ctx"), "error names the field: {err}");
        let ok: ProfileModel =
            serde_json::from_str(r#"{"id":"qwen","n_ctx":32000}"#).unwrap();
        assert_eq!(ok.require_n_ctx().unwrap(), 32_000);
    }

    #[test]
    fn profile_model_parses_capability_vector() {
        // Why: #450.
        let json =
            r#"{"id":"m","n_ctx":32000,"capabilities":{"code":0.9,"reasoning":0.4}}"#;
        let m: ProfileModel = serde_json::from_str(json).unwrap();
        assert_eq!(m.capabilities.get(&Capability::Code), Some(&0.9));
        assert_eq!(m.capabilities.get(&Capability::Reasoning), Some(&0.4));
        assert_eq!(m.capabilities.get(&Capability::AgenticToolUse), None); // sparse-as-zero
        let back: ProfileModel =
            serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back.capabilities, m.capabilities);
    }

    #[test]
    fn profile_model_endpoint_round_trips() {
        let json = r#"{
            "profiles": {"p": {"models": [{"id": "gpt-5.1", "n_ctx": 200000, "endpoint": "azure"}]}},
            "endpoints": {"azure": {
                "url": "https://example-aoai.cognitiveservices.azure.com/openai/deployments/gpt-4o",
                "api_version": "2025-01-01-preview",
                "auth": { "type": "api-key", "keychain": "darkmux-azure-example" }
            }}
        }"#;
        let mut r: ProfileRegistry = serde_json::from_str(json).unwrap();
        r.materialize_endpoints();
        let m = &r.profiles["p"].models[0];
        let ep = m.endpoint.as_ref().expect("endpoint parsed");
        assert_eq!(ep.kind().unwrap(), EndpointKind::Unmanaged);
        assert_eq!(
            ep.url.as_deref(),
            Some("https://example-aoai.cognitiveservices.azure.com/openai/deployments/gpt-4o")
        );
        assert_eq!(ep.api_version.as_deref(), Some("2025-01-01-preview"));
        let auth = ep.auth.as_ref().expect("auth parsed");
        assert_eq!(auth.auth_type, Some(EndpointAuthType::ApiKey));
        assert_eq!(auth.keychain.as_deref(), Some("darkmux-azure-example"));
        let out = serde_json::to_value(&r).unwrap();
        assert_eq!(out["profiles"]["p"]["models"][0]["endpoint"], "azure");
        let mut back: ProfileRegistry = serde_json::from_value(out).unwrap();
        back.materialize_endpoints();
        assert_eq!(back.profiles["p"].models[0].endpoint, m.endpoint);
    }

    /// Why: #316.
    #[test]
    fn the_default_engine_takes_every_model_and_binding_that_names_no_endpoint() {
        let mut r: ProfileRegistry = serde_json::from_value(serde_json::json!({
            "profiles": {"p": {"models": [
                {"id": "local", "n_ctx": 1},
                {"id": "pinned", "n_ctx": 1, "endpoint": "lms"},
            ]}},
            "endpoints": {"mlx": {"url": "http://127.0.0.1:8080/v1"}, "lms": {"managed": "lmstudio"}},
            "internal": {"utility": {"id": "u", "n_ctx": 1}},
        }))
        .unwrap();
        r.materialize_endpoints();
        r.apply_default_engine("mlx");
        let models = &r.profiles["p"].models;
        assert_eq!(models[0].endpoint_kind(), Ok(EndpointKind::Unmanaged));
        assert_eq!(models[0].endpoint.as_ref().and_then(|e| e.named_id()), Some("mlx"));
        assert_eq!(models[1].endpoint_kind(), Ok(EndpointKind::Managed(ManagedBackend::Lmstudio)));
        assert!(r.utility_is_unmanaged());
        assert!(r.needs_lmstudio(), "the pinned managed model still needs LM Studio");
        r.profiles.get_mut("p").unwrap().models.pop();
        assert!(!r.needs_lmstudio(), "with it gone, nothing does");
    }

    #[test]
    fn profile_model_absent_endpoint_is_local_and_omitted() {
        let m: ProfileModel = serde_json::from_str(r#"{"id":"qwen","n_ctx":32000}"#).unwrap();
        assert!(m.endpoint.is_none());
        assert!(!serde_json::to_string(&m).unwrap().contains("endpoint"));
    }

    #[serial_test::serial]
    #[test]
    fn managed_lmstudio_endpoint_uses_the_configured_address() {
        let ep = ModelEndpoint::managed_lmstudio();
        assert_eq!(ep.kind().unwrap(), EndpointKind::Managed(ManagedBackend::Lmstudio));
        let url = ep.chat_url().unwrap();
        assert!(url.contains("://"), "chat_url should be a URL, got {url:?}");
        assert!(ep.validate().is_ok());
    }

    #[test]
    fn endpoint_validate_catches_bad_url_and_authless_keychain() {
        let bad = ModelEndpoint {
            url: Some("example-aoai.azure.com".into()),
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let no_key = ModelEndpoint {
            url: Some("https://x/".into()),
            auth: Some(EndpointAuth {
                auth_type: Some(EndpointAuthType::ApiKey),
                keychain: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(no_key.validate().is_err());
        let ok = ModelEndpoint {
            url: Some("https://x/".into()),
            auth: Some(EndpointAuth {
                auth_type: Some(EndpointAuthType::Bearer),
                keychain: Some("darkmux-openai".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(ok.validate().is_ok());
        // Why: #1312.
        let via_env = ModelEndpoint {
            url: Some("https://x/".into()),
            auth: Some(EndpointAuth {
                auth_type: Some(EndpointAuthType::Bearer),
                keychain: None,
                key_env: Some("OPENAI_API_KEY".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(via_env.validate().is_ok(), "key_env alone should satisfy the credential source");
    }

    #[test]
    fn capability_rejects_unknown_variant() {
        let r: Result<Capability, _> = serde_json::from_str("\"coding\"");
        assert!(r.is_err());
    }

    #[test]
    fn registry_parses_minimal_profile() {
        let json = r#"{
            "profiles": {
                "fast": {
                    "description": "tiny",
                    "models": [
                        {"id": "model-a", "n_ctx": 32000}
                    ]
                }
            }
        }"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert_eq!(reg.profiles.len(), 1);
        let p = reg.profiles.get("fast").unwrap();
        assert_eq!(p.models[0].n_ctx, Some(32_000));
        assert_eq!(p.default_model_id(), Some("model-a"));
        assert_eq!(reg.utility_model_id(), None);
    }

    fn materialized(json: &str) -> ProfileRegistry {
        let mut r: ProfileRegistry = serde_json::from_str(json).unwrap();
        r.materialize_endpoints();
        r
    }

    /// Why: #4010.
    #[test]
    fn an_unfilled_sample_is_still_an_endpoint_lm_studio_does_not_serve() {
        let mut reg: ProfileRegistry = serde_json::from_value(serde_json::json!({
            "profiles": {
                "sample": { "models": [{ "id": "gpt", "endpoint": "hosted" }] },
                "here": { "models": [{ "id": "m", "endpoint": "local" }] }
            },
            "internal": { "utility": { "id": "u", "endpoint": "hosted" } },
            "endpoints": {
                "hosted": { "url": "https://<your-resource>.example.com/v1" },
                "local": { "url": "http://127.0.0.1:9/v1" }
            }
        }))
        .unwrap();
        reg.materialize_endpoints();
        assert!(reg.utility_is_unmanaged(), "init must not rebind it to an LM Studio model");
        assert!(!reg.needs_lmstudio(), "nothing here is served by LM Studio");
    }

    /// Why: #3207.
    #[test]
    fn the_utility_binding_resolves_its_endpoint_by_id() {
        let r = materialized(
            r#"{"profiles":{},"endpoints":{"mlx-local":{"url":"http://127.0.0.1:8080/v1"}},
                "internal":{"utility":{"id":"mlx-util","n_ctx":8192,"endpoint":"mlx-local"}}}"#,
        );
        let ep = r.utility_endpoint().expect("the binding names an endpoint");
        assert_eq!(ep.named_id(), Some("mlx-local"));
        assert_eq!(ep.kind().unwrap(), EndpointKind::Unmanaged);
        assert!(r.utility_is_unmanaged());
        assert!(r.validate().is_empty(), "{:?}", r.validate());
        let back: ProfileRegistry = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back.internal.unwrap().utility.unwrap().endpoint.as_deref(), Some("mlx-local"), "round-trips");

        let none = materialized(r#"{"profiles":{},"internal":{"utility":{"id":"u","n_ctx":8}}}"#);
        assert!(none.utility_endpoint().is_none() && !none.utility_is_unmanaged());
        let blank = materialized(r#"{"profiles":{},"internal":{"utility":{"id":"u","n_ctx":8,"endpoint":"  "}}}"#);
        assert!(blank.utility_endpoint().is_none(), "a blank id is no endpoint");
        let no_binding = materialized(r#"{"profiles":{},"endpoints":{"e":{"url":"http://h/v1"}},"internal":{"utility":{"id":"","endpoint":"e"}}}"#);
        assert!(no_binding.utility_endpoint().is_none(), "no binding, no endpoint");

        let dangling = materialized(r#"{"profiles":{},"internal":{"utility":{"id":"u","n_ctx":8,"endpoint":"nope"}}}"#);
        let ep = dangling.utility_endpoint().unwrap();
        assert!(ep.kind().is_err(), "an undefined id is refused at use, never LM Studio by a guess");
        assert!(!dangling.utility_is_unmanaged());
        let findings = dangling.validate();
        assert!(findings.iter().any(|f| f.contains("internal.utility") && f.contains("\"nope\"")), "{findings:?}");
    }

    /// Why: #3207 (contract 7).
    #[test]
    fn the_unknown_key_gate_knows_the_utility_endpoint() {
        let path = std::path::Path::new("/x/profiles.json");
        let ok = r#"{"profiles":{},"endpoints":{"e":{"url":"http://h/v1"}},"internal":{"utility":{"id":"u","n_ctx":8,"endpoint":"e"}}}"#;
        assert_eq!(
            user_files::check_text::<ProfileRegistry>(user_files::UserFileKind::Profiles, path, ok, &|_| None),
            None
        );
        let typo = r#"{"profiles":{},"internal":{"utility":{"id":"u","n_ctx":8,"endpiont":"e"}}}"#;
        let problem = user_files::check_text::<ProfileRegistry>(user_files::UserFileKind::Profiles, path, typo, &|_| None)
            .expect("a near-miss is refused");
        assert!(format!("{problem:?}").contains("internal.utility.endpiont"), "{problem:?}");
    }

    /// Why: #3207.
    #[test]
    fn needs_lmstudio_reads_every_model_and_the_utility_binding() {
        let eps = r#""endpoints":{"mlx":{"url":"http://h/v1"},"lms":{"managed":"lmstudio"}}"#;
        let reg = |profiles: &str, utility: &str| materialized(&format!(r#"{{"profiles":{profiles},{eps},"internal":{{"utility":{utility}}}}}"#));
        let unmanaged_models = r#"{"p":{"models":[{"id":"m","endpoint":"mlx"}]}}"#;
        assert!(!reg(unmanaged_models, r#"{"id":"u","n_ctx":8,"endpoint":"mlx"}"#).needs_lmstudio());
        assert!(reg(unmanaged_models, r#"{"id":"u","n_ctx":8}"#).needs_lmstudio(), "a binding with no endpoint loads into LM Studio");
        assert!(reg(unmanaged_models, r#"{"id":"u","n_ctx":8,"endpoint":"lms"}"#).needs_lmstudio());
        assert!(reg(unmanaged_models, r#"{"id":"u","n_ctx":8,"endpoint":"nope"}"#).needs_lmstudio(), "an unresolved endpoint assumes nothing away");
        assert!(reg(r#"{"p":{"models":[{"id":"m","n_ctx":8}]}}"#, r#"{"id":"u","n_ctx":8,"endpoint":"mlx"}"#).needs_lmstudio());
        assert!(!reg(unmanaged_models, r#"{"id":""}"#).needs_lmstudio(), "no binding, every model unmanaged");
        assert!(materialized(r#"{"profiles":{}}"#).needs_lmstudio(), "an empty registry is no evidence");
        // Why: #3448.
        let tf = r#""endpoints":{"tf":{"managed":"tensorfold","port":8091}}"#;
        let tf_reg = |utility: &str| {
            materialized(&format!(
                r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":8,"endpoint":"tf"}}]}}}},{tf},"internal":{{"utility":{utility}}}}}"#
            ))
        };
        assert!(!tf_reg(r#"{"id":"u","n_ctx":8,"endpoint":"tf"}"#).needs_lmstudio(), "Tensorfold models and binding need no LM Studio");
        assert!(tf_reg(r#"{"id":"u","n_ctx":8}"#).needs_lmstudio(), "an endpoint-less binding still loads into LM Studio");
    }

    #[test]
    fn registry_parses_machine_internal_utility_binding() {
        // Why: #590.
        let json = r#"{
            "profiles": {
                "fast": { "models": [ {"id": "worker-a", "n_ctx": 32000} ] }
            },
            "internal": { "utility": { "id": "darkmux:qwen3-4b-instruct-2507" } }
        }"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert_eq!(reg.utility_model_id(), Some("darkmux:qwen3-4b-instruct-2507"));
        let back: ProfileRegistry =
            serde_json::from_str(&serde_json::to_string(&reg).unwrap()).unwrap();
        assert_eq!(back.utility_model_id(), Some("darkmux:qwen3-4b-instruct-2507"));
    }

    /// Why: #2914.
    #[test]
    fn a_bare_string_utility_is_refused_naming_the_object_form() {
        let err = serde_json::from_str::<ProfileRegistry>(r#"{ "profiles": {}, "internal": { "utility": "util-4b" } }"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("bare string") && err.contains("removed"), "{err}");
        assert!(err.contains(r#""utility": { "id": "util-4b", "n_ctx": "#), "names the object to write: {err}");
        for ok in [r#"{ "id": "u" }"#, r#"{ "id": "u", "n_ctx": 8 }"#, "null"] {
            let json = format!(r#"{{ "profiles": {{}}, "internal": {{ "utility": {ok} }} }}"#);
            serde_json::from_str::<ProfileRegistry>(&json).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        let wrong = serde_json::from_str::<ProfileRegistry>(r#"{ "profiles": {}, "internal": { "utility": 5 } }"#).unwrap_err();
        assert!(wrong.to_string().contains("invalid type"), "{wrong}");
    }

    #[test]
    fn registry_internal_present_but_utility_absent_is_none() {
        let json = r#"{ "profiles": {}, "internal": {} }"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert!(reg.internal.is_some());
        assert_eq!(reg.utility_model_id(), None);
        // `internal` reserializes as `{}`, never carrying a `utility` key.
        assert!(!serde_json::to_string(&reg).unwrap().contains("utility"));
    }

    #[test]
    fn registry_blank_utility_is_treated_as_unset() {
        // Why: #590.
        for blank in ["\"\"", "\"   \"", "\"\\t\\n\""] {
            let json = format!(r#"{{ "profiles": {{}}, "internal": {{ "utility": {{ "id": {blank} }} }} }}"#);
            let reg: ProfileRegistry = serde_json::from_str(&json).unwrap();
            assert_eq!(reg.utility_model_id(), None, "blank {blank} should be unset");
        }
        let json = r#"{ "profiles": {}, "internal": { "utility": { "id": "  darkmux:util-4b  " } } }"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert_eq!(reg.utility_model_id(), Some("darkmux:util-4b"));
    }

    /// Why: #2914.
    #[test]
    fn registry_internal_utility_accepts_id_and_n_ctx_object() {
        let json = r#"{
            "profiles": {},
            "internal": { "utility": { "id": "darkmux:util-4b", "n_ctx": 120000 } }
        }"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert_eq!(reg.utility_model_id(), Some("darkmux:util-4b"));
        assert_eq!(reg.utility_model_n_ctx(), Some(120_000));
        let back: ProfileRegistry =
            serde_json::from_str(&serde_json::to_string(&reg).unwrap()).unwrap();
        assert_eq!(back.utility_model_id(), Some("darkmux:util-4b"));
        assert_eq!(back.utility_model_n_ctx(), Some(120_000));

        let undeclared: ProfileRegistry =
            serde_json::from_str(r#"{ "profiles": {}, "internal": { "utility": { "id": "util-4b" } } }"#).unwrap();
        assert_eq!(undeclared.utility_model_id(), Some("util-4b"));
        assert_eq!(undeclared.utility_model_n_ctx(), None);

        let blank: ProfileRegistry =
            serde_json::from_str(r#"{ "profiles": {}, "internal": { "utility": { "id": "  " } } }"#).unwrap();
        assert_eq!(blank.utility_model_id(), None);
        assert_eq!(blank.utility_model_n_ctx(), None, "no id, no binding, no window");
        let padded: ProfileRegistry =
            serde_json::from_str(r#"{ "profiles": {}, "internal": { "utility": { "id": " util-4b ", "n_ctx": 8 } } }"#).unwrap();
        assert_eq!(padded.utility_model_id(), Some("util-4b"));
        assert_eq!(padded.utility_model_n_ctx(), Some(8));
    }


    /// Why: #357.
    #[test]
    fn runtime_compaction_config_default_round_trips_empty() {
        let cfg = RuntimeCompactionConfig::default();
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(json, "{}");
        let back: RuntimeCompactionConfig = serde_json::from_str(&json).unwrap();
        assert!(back.strategy.is_none());
        assert!(back.threshold_tokens.is_none());
        assert!(back.tier1.is_none());
        assert!(back.tier2.is_none());
        assert!(back.reserve.is_none());
        assert!(back.extras.is_empty());
    }

    #[test]
    fn runtime_compaction_config_v0_1_shape_round_trips() {
        let json = r#"{
            "strategy": "structured-slot",
            "threshold_tokens": 60000,
            "tier1": {"eviction_after_unreferenced_turns": 5},
            "tier2": {
                "schema_version": "0.1",
                "slot_caps": {"objective": 1024, "current_truth.active_files": 4096}
            },
            "reserve": {"bail_after_token_count": 95000, "bail_after_compactions": 3}
        }"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.strategy, Some(CompactionStrategy::StructuredSlot));
        assert_eq!(cfg.threshold_tokens, Some(60000));
        let t1 = cfg.tier1.as_ref().expect("tier1 set");
        assert_eq!(t1.eviction_after_unreferenced_turns, Some(5));
        let t2 = cfg.tier2.as_ref().expect("tier2 set");
        assert_eq!(t2.schema_version.as_deref(), Some("0.1"));
        assert_eq!(t2.slot_caps.get("objective"), Some(&1024));
        assert_eq!(t2.slot_caps.get("current_truth.active_files"), Some(&4096));
        let r = cfg.reserve.as_ref().expect("reserve set");
        assert_eq!(r.bail_after_token_count, Some(95000));
        assert_eq!(r.bail_after_compactions, Some(3));
        let reserialized = serde_json::to_string(&cfg).unwrap();
        let back: RuntimeCompactionConfig = serde_json::from_str(&reserialized).unwrap();
        assert_eq!(back.strategy, cfg.strategy);
        assert_eq!(back.tier2.as_ref().unwrap().slot_caps, t2.slot_caps);
    }

    /// Why: #2578 (the omission path an operator writes; red-proven by dropping `default`).
    #[test]
    fn tier2_config_with_slot_caps_omitted_round_trips() {
        let json = r#"{"tier2": {"schema_version": "0.1"}}"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(json)
            .unwrap_or_else(|e| panic!("an operator profile with slot_caps omitted must still deserialize: {e}"));
        let t2 = cfg.tier2.as_ref().expect("tier2 set");
        assert_eq!(t2.schema_version.as_deref(), Some("0.1"));
        assert!(t2.slot_caps.is_empty(), "an omitted slot_caps must default to empty, not fail to parse");

        let out = serde_json::to_value(&cfg).unwrap();
        assert!(
            out["tier2"].as_object().unwrap().get("slot_caps").is_none(),
            "BTreeMap::is_empty should have skipped slot_caps on re-serialize"
        );
    }

    /// Why: #2578.
    #[test]
    fn bundle_selector_with_fact_families_omitted_round_trips() {
        let json = r#"{"max_bundles": 2}"#;
        let sel: BundleSelector = serde_json::from_str(json)
            .unwrap_or_else(|e| panic!("a selector with fact_families omitted must still deserialize: {e}"));
        assert!(sel.fact_families.is_empty(), "an omitted fact_families must default to empty");
        assert_eq!(sel.max_bundles, Some(2));

        let out = serde_json::to_value(&sel).unwrap();
        assert!(
            out.as_object().unwrap().get("fact_families").is_none(),
            "Vec::is_empty should have skipped fact_families on re-serialize"
        );
    }

    /// Why: #357.
    #[test]
    fn runtime_compaction_config_unknown_keys_land_in_extras() {
        let json = r#"{
            "mode": "default",
            "model": "lmstudio/qwen3-4b-instruct-2507",
            "customInstructions": "preserve test outcomes",
            "maxHistoryShare": 0.35,
            "recentTurnsPreserve": 5
        }"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.strategy.is_none());
        assert!(cfg.threshold_tokens.is_none());
        assert_eq!(
            cfg.extras.get("mode").and_then(|v| v.as_str()),
            Some("default")
        );
        assert!(cfg.extras.get("model").is_some());
        assert!(cfg.extras.get("customInstructions").is_some());
        assert_eq!(
            cfg.extras.get("maxHistoryShare").and_then(|v| v.as_f64()),
            Some(0.35)
        );
        assert_eq!(
            cfg.extras
                .get("recentTurnsPreserve")
                .and_then(|v| v.as_u64()),
            Some(5)
        );
        let out: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        let obj = out.as_object().expect("object shape");
        assert!(obj.contains_key("mode"));
        assert!(!obj.contains_key("extras"));
    }

    /// Why: #357.
    #[test]
    fn runtime_compaction_config_mixed_serializes_flat() {
        let json = r#"{
            "strategy": "structured-slot",
            "model": "lmstudio/qwen3-4b-instruct-2507",
            "threshold_tokens": 60000,
            "maxHistoryShare": 0.35
        }"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(json).unwrap();
        let out: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        let obj = out.as_object().expect("object shape");
        assert!(obj.contains_key("strategy"));
        assert!(obj.contains_key("threshold_tokens"));
        assert!(obj.contains_key("model"));
        assert!(obj.contains_key("maxHistoryShare"));
        assert!(!obj.contains_key("extras"));
    }

    #[test]
    fn tier2_slot_caps_accept_unknown_keys() {
        let json = r#"{
            "tier2": {"slot_caps": {"custom_coder_slot": 8192, "objective": 2048}}
        }"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(json).unwrap();
        let t2 = cfg.tier2.as_ref().unwrap();
        assert_eq!(t2.slot_caps.get("custom_coder_slot"), Some(&8192));
        assert_eq!(t2.slot_caps.get("objective"), Some(&2048));
    }

    /// Why: #357.
    #[test]
    fn pre_357_json_round_trips_byte_equivalent() {
        let pre_357 = r#"{
            "mode": "default",
            "model": "lmstudio/qwen3-4b-instruct-2507",
            "customInstructions": "preserve test outcomes",
            "maxHistoryShare": 0.35,
            "recentTurnsPreserve": 5
        }"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(pre_357).unwrap();
        let original: serde_json::Value = serde_json::from_str(pre_357).unwrap();
        let reserialized = serde_json::to_value(&cfg).unwrap();
        assert_eq!(original, reserialized);
    }

    #[test]
    fn registry_parses_profile_with_typed_compaction() {
        let json = r#"{
            "profiles": {
                "balanced": {
                    "models": [{"id": "primary", "n_ctx": 60000}],
                    "runtime": {
                        "compaction": {
                            "strategy": "structured-slot",
                            "threshold_tokens": 60000,
                            "tier1": {"eviction_after_unreferenced_turns": 5},
                            "model": "lmstudio/qwen3-4b-instruct-2507"
                        }
                    }
                }
            }
        }"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        let p = reg.profiles.get("balanced").unwrap();
        let rt = p.runtime.as_ref().unwrap();
        let comp = rt.compaction.as_ref().unwrap();
        assert_eq!(comp.strategy, Some(CompactionStrategy::StructuredSlot));
        assert_eq!(comp.threshold_tokens, Some(60000));
        assert_eq!(
            comp.tier1
                .as_ref()
                .unwrap()
                .eviction_after_unreferenced_turns,
            Some(5)
        );
        assert!(comp.extras.contains_key("model"));
    }

    #[test]
    fn loaded_model_equality() {
        let a = LoadedModel {
            identifier: "x".into(),
            model: "x".into(),
            status: "idle".into(),
            size: "1G".into(),
            context: 1000,
            queued: None,
        };
        let mut b = a.clone();
        assert_eq!(a, b);
        b.context = 2000;
        assert_ne!(a, b);
    }

    /// Why: #383.
    #[test]
    fn custom_instructions_round_trips() {
        let json = r#"{"custom_instructions":"Preserve verbatim X / list active files"}"#;
        let cfg: RuntimeCompactionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            cfg.custom_instructions.as_deref(),
            Some("Preserve verbatim X / list active files")
        );
        let out: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            out["custom_instructions"],
            "Preserve verbatim X / list active files"
        );

        let json2 = r#"{"strategy":"structured-slot"}"#;
        let cfg2: RuntimeCompactionConfig = serde_json::from_str(json2).unwrap();
        assert!(cfg2.custom_instructions.is_none());
        let out2: serde_json::Value = serde_json::to_value(&cfg2).unwrap();
        assert!(!out2.as_object().unwrap().contains_key("custom_instructions"));
    }


    /// Why: #694.
    #[test]
    fn registry_default_serializes_empty() {
        let reg = ProfileRegistry::default();
        let json = serde_json::to_string(&reg).unwrap();
        assert_eq!(json, r#"{"profiles":{}}"#);
        let back: ProfileRegistry = serde_json::from_str(&json).unwrap();
        assert!(back.profiles.is_empty());
        assert!(back.schema_version.is_none());
        assert!(back.default_profile.is_none());
        assert!(back.internal.is_none());
        assert!(back.extras.is_empty());
    }

    /// Why: #694.
    #[test]
    fn registry_unknown_keys_land_in_extras_and_reserialize_flat() {
        let json = r#"{"profiles":{},"future_knob":7,"nested_future":{"a":1}}"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert_eq!(reg.profiles.len(), 0);
        assert_eq!(reg.extras.get("future_knob").and_then(|v| v.as_u64()), Some(7));
        let out: serde_json::Value = serde_json::to_value(&reg).unwrap();
        let obj = out.as_object().unwrap();
        assert!(!obj.contains_key("extras"), "extras must flatten, not nest");
        assert!(obj.contains_key("future_knob"), "unknown key re-serializes flat");
    }

    #[test]
    fn registry_full_shape_round_trips() {
        let json = r#"{"schema_version":"2.0","profiles":{"fast":{"description":"tiny profile","models":[{"id":"model-a","n_ctx":32000}],"default_model":"model-a"}},"hooks":{"pre_swap":[{"command":"echo swap-start","condition":"always"}],"post_swap":[{"command":"echo swap-end"}]},"default_profile":"fast","internal":{"utility":{"id":"darkmux:util-4b"}},"future_field":true}"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert_eq!(reg.schema_version.as_deref(), Some("2.0"));
        assert_eq!(reg.profiles.len(), 1);
        let p = reg.profiles.get("fast").unwrap();
        assert_eq!(p.description.as_deref(), Some("tiny profile"));
        assert_eq!(p.default_model_id(), Some("model-a"));
        // Why: #1426.
        assert!(reg.extras.contains_key("hooks"));
        assert_eq!(reg.default_profile.as_deref(), Some("fast"));
        assert!(reg.internal.is_some());
        assert_eq!(reg.utility_model_id(), Some("darkmux:util-4b"));
        assert!(reg.extras.contains_key("future_field"));

        let round = serde_json::to_string(&reg).unwrap();
        let back: ProfileRegistry = serde_json::from_str(&round).unwrap();
        assert_eq!(back.schema_version, reg.schema_version);
        assert_eq!(back.profiles.len(), 1);
        let p2 = back.profiles.get("fast").unwrap();
        assert_eq!(p2.description, p.description);
        assert_eq!(back.default_profile, reg.default_profile);
        assert_eq!(back.internal.as_ref().unwrap().utility, reg.internal.as_ref().unwrap().utility);
        assert!(back.extras.contains_key("future_field"));
    }
}


#[cfg(test)]
mod resourcing_residue_tests {
    //! Why: #1426.
    use super::*;

    #[test]
    fn legacy_crews_key_overflows_into_extras_and_round_trips() {
        let json = r#"{"profiles":{},"crews":{"review-deep":{"seats":{"review-probe":[{"profile":"fast"}]}}}}"#;
        let reg: ProfileRegistry = serde_json::from_str(json).unwrap();
        assert!(reg.extras.contains_key("crews"), "crews key must land in extras");
        let out: serde_json::Value = serde_json::to_value(&reg).unwrap();
        assert!(
            out.as_object().unwrap().contains_key("crews"),
            "crews residue re-serializes flat, harmless"
        );
    }

    #[test]
    fn bundle_selector_unknown_keys_are_preserved() {
        let json = r#"{"fact_families":["auth"],"max_bundles":2,"future_knob":"x"}"#;
        let sel: BundleSelector = serde_json::from_str(json).unwrap();
        let out: serde_json::Value = serde_json::to_value(&sel).unwrap();
        assert!(out.as_object().unwrap().contains_key("future_knob"));
    }
}
