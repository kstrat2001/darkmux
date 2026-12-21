//! Which runtime knob a cap-hit, salvage, detector, continuation or inactivity
//! record names, and which tier resolved its value: #2165.

use serde::Serialize;
use std::sync::OnceLock;

/// `MaxTurns`/`MaxTokens` are in the wire contract, but no runtime record names
/// them yet: #2165.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BoundKind {
    ReasoningCheckpointInterval,
    /// Bounds any call that does not carry the reasoning bound: #2171.
    GenerationCheckpointInterval,
    MaxTokensPerCall,
    // kept: part of the wire contract, see the enum doc
    #[allow(dead_code)]
    MaxTurns,
    // kept: part of the wire contract, see the enum doc
    #[allow(dead_code)]
    MaxTokens,
    InactivityTimeout,
}

impl BoundKind {
    /// The stderr clause naming the knob, e.g. "the reasoning check-in interval".
    fn label(self) -> &'static str {
        match self {
            BoundKind::ReasoningCheckpointInterval => "the reasoning check-in interval",
            BoundKind::GenerationCheckpointInterval => "the generation check-in interval",
            BoundKind::MaxTokensPerCall => "the per-call token cap",
            BoundKind::MaxTurns => "the max-turns cap",
            BoundKind::MaxTokens => "the cumulative max-tokens cap",
            BoundKind::InactivityTimeout => "the inactivity timeout",
        }
    }
}

/// `Cli` is a fourth tier, for a bound named at dispatch (`--timeout`): #2480.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BoundSource {
    #[default]
    BuiltIn,
    Config,
    Env,
    Cli,
}

impl BoundSource {
    pub fn as_str(self) -> &'static str {
        match self {
            BoundSource::BuiltIn => "built-in",
            BoundSource::Config => "config",
            BoundSource::Env => "env",
            BoundSource::Cli => "cli",
        }
    }

    /// Anything unrecognized falls to `BuiltIn`: a malformed provenance hint never
    /// aborts a dispatch.
    pub fn from_cli_str(s: &str) -> Self {
        match s {
            "config" => BoundSource::Config,
            "env" => BoundSource::Env,
            "cli" => BoundSource::Cli,
            _ => BoundSource::BuiltIn,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct BoundRef {
    pub kind: BoundKind,
    pub value: u64,
    pub source: BoundSource,
}

impl BoundRef {
    pub fn new(kind: BoundKind, value: u64, source: BoundSource) -> Self {
        Self { kind, value, source }
    }

    /// The stderr clause, e.g. "the reasoning check-in interval (built-in 1000)".
    pub fn describe(&self) -> String {
        format!("{} ({} {})", self.kind.label(), self.source.as_str(), self.value)
    }
}

/// Set once from `lib.rs`; unset (a test that skips `lib.rs`) reads as all-`BuiltIn`.
/// Why process-wide rather than a parameter: #3894.
#[derive(Debug, Clone, Copy, Default)]
pub struct BoundSources {
    pub reasoning_checkpoint_interval: BoundSource,
    pub max_tokens_per_call: BoundSource,
    /// Why: #2171.
    pub generation_checkpoint_interval: BoundSource,
}

static BOUND_SOURCES: OnceLock<BoundSources> = OnceLock::new();

/// A second call is a silent no-op: never abort a dispatch over an observability path.
pub fn set_bound_sources(sources: BoundSources) {
    let _ = BOUND_SOURCES.set(sources);
}

pub fn bound_sources() -> BoundSources {
    BOUND_SOURCES.get().copied().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_names_kind_source_and_value() {
        let b = BoundRef::new(BoundKind::ReasoningCheckpointInterval, 1000, BoundSource::BuiltIn);
        assert_eq!(b.describe(), "the reasoning check-in interval (built-in 1000)");
    }

    #[test]
    fn kind_serializes_to_spec_strings() {
        assert_eq!(
            serde_json::to_value(BoundKind::ReasoningCheckpointInterval).unwrap(),
            serde_json::json!("reasoning_checkpoint_interval")
        );
        assert_eq!(
            serde_json::to_value(BoundKind::MaxTokensPerCall).unwrap(),
            serde_json::json!("max_tokens_per_call")
        );
        assert_eq!(
            serde_json::to_value(BoundKind::GenerationCheckpointInterval).unwrap(),
            serde_json::json!("generation_checkpoint_interval")
        );
        assert_eq!(serde_json::to_value(BoundKind::MaxTurns).unwrap(), serde_json::json!("max_turns"));
        assert_eq!(serde_json::to_value(BoundKind::MaxTokens).unwrap(), serde_json::json!("max_tokens"));
        assert_eq!(
            serde_json::to_value(BoundKind::InactivityTimeout).unwrap(),
            serde_json::json!("inactivity_timeout")
        );
    }

    #[test]
    fn source_serializes_to_spec_strings() {
        assert_eq!(serde_json::to_value(BoundSource::BuiltIn).unwrap(), serde_json::json!("built-in"));
        assert_eq!(serde_json::to_value(BoundSource::Config).unwrap(), serde_json::json!("config"));
        assert_eq!(serde_json::to_value(BoundSource::Env).unwrap(), serde_json::json!("env"));
        assert_eq!(serde_json::to_value(BoundSource::Cli).unwrap(), serde_json::json!("cli"));
    }

    #[test]
    fn from_cli_str_round_trips_and_falls_back_to_built_in() {
        assert_eq!(BoundSource::from_cli_str("config"), BoundSource::Config);
        assert_eq!(BoundSource::from_cli_str("env"), BoundSource::Env);
        assert_eq!(BoundSource::from_cli_str("built-in"), BoundSource::BuiltIn);
        // Why: #2480.
        assert_eq!(BoundSource::from_cli_str("cli"), BoundSource::Cli);
        assert_eq!(BoundSource::from_cli_str("bogus"), BoundSource::BuiltIn);
        assert_eq!(BoundSource::from_cli_str(""), BoundSource::BuiltIn);
    }

    /// A `--timeout 45` on a machine whose env says 1200 must not read as "(env 45)": #2480.
    #[test]
    fn describe_names_the_cli_tier_for_a_per_dispatch_override() {
        let b = BoundRef::new(BoundKind::InactivityTimeout, 45, BoundSource::Cli);
        assert_eq!(b.describe(), "the inactivity timeout (cli 45)");
    }

    #[test]
    fn bound_ref_json_shape_matches_the_issue_spec() {
        let b = BoundRef::new(BoundKind::MaxTokensPerCall, 4000, BoundSource::Config);
        let v = serde_json::to_value(b).unwrap();
        assert_eq!(v["kind"], serde_json::json!("max_tokens_per_call"));
        assert_eq!(v["value"], serde_json::json!(4000));
        assert_eq!(v["source"], serde_json::json!("config"));
    }
}
