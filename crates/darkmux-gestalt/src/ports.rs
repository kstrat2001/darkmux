//! The seam between the pure core and the world. An unmanaged endpoint never gets a [`ModelHost`]. Why: #1177.

use crate::estimator::ArchFacts;
use crate::facts::{CatalogFact, Pools, ResidentFact};
use crate::plan::OwnedTarget;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// Required on every mutating call, never optional: loading an unknown model id can hang forever. Why: #1276.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline(pub Duration);

impl Deadline {
    pub fn from_secs(secs: u64) -> Self {
        Deadline(Duration::from_secs(secs))
    }
}

/// Data the executor matches on, so not `anyhow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// Only the client call was killed: the host may still finish and leave a `darkmux:*` resident, which the next
    /// plan sees, and reuses or unloads. Why: #3952.
    Timeout { phase: &'static str, waited: Duration },
    UnknownModel { model_key: String },
    /// Why: #1139.
    InsufficientResources { detail: String },
    /// Why: #1279.
    NotResident { identifier: String },
    CommandFailed { detail: String },
    /// Refused before anything was unloaded or loaded. Why: #3639.
    ContextBeyondModel { model_key: String, asked: u32, limit: u64 },
    /// Less context than was asked, so a dispatch on it would run truncated. The instance is left loaded.
    /// Why: #3639.
    ContextShort { model_key: String, identifier: String, asked: u32, got: u64, limit: Option<u64> },
}

impl HostError {
    /// For a caller that kept only the text, to tell a timeout from a failure.
    pub const TIMED_OUT: &'static str = "host call timed out";
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HostError::Timeout { phase, waited } => {
                write!(f, "{} (phase: {phase}, waited {waited:?})", Self::TIMED_OUT)
            }
            HostError::UnknownModel { model_key } => {
                write!(f, "host does not know model \"{model_key}\"")
            }
            HostError::InsufficientResources { detail } => {
                write!(f, "host refused: insufficient resources ({detail})")
            }
            HostError::NotResident { identifier } => {
                write!(f, "\"{identifier}\" is not resident: nothing to unload")
            }
            HostError::CommandFailed { detail } => write!(f, "host command failed: {detail}"),
            HostError::ContextBeyondModel { model_key, asked, limit } => write!(
                f,
                "`{model_key}` takes at most {limit} tokens of context, as the engine's catalog states, \
                 and n_ctx={asked} was asked, so it was not loaded: set the profile's `n_ctx` to {limit} or less"
            ),
            HostError::ContextShort { model_key, identifier, asked, got, limit } => write!(
                f,
                "`{identifier}` loaded at context {got}, below the n_ctx={asked} asked{}. It is left loaded \
                 (`darkmux machine eject` unloads it); set the profile's `n_ctx` to {got} or less to run on it",
                short_cause(model_key, *asked, *limit)
            ),
        }
    }
}

fn short_cause(model_key: &str, asked: u32, limit: Option<u64>) -> String {
    match limit {
        Some(limit) if limit < u64::from(asked) => format!(": `{model_key}` takes at most {limit}"),
        Some(limit) => format!(
            ", though `{model_key}` states a maximum of {limit}: the engine capped the load (check its settings for this model)"
        ),
        None => format!(
            ": the engine caps a load at the model's own maximum, and `{model_key}` may take less than was asked"
        ),
    }
}

impl std::error::Error for HostError {}

/// The load as the host reports it (#1257). `extras` can hold floats, so this is no part of plan equality.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LoadReport {
    pub resolved_ctx: Option<u64>,
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// `unload` takes only an [`OwnedTarget`], so a user's model cannot reach the host through it. Why: #1284.
pub trait ModelHost {
    fn list_resident(&mut self) -> Result<Vec<ResidentFact>, HostError>;
    /// One fact per name a load may use.
    fn list_catalog(&mut self) -> Result<Vec<CatalogFact>, HostError>;
    /// The catalog with the sizes of `model_keys`, where naming one takes more reading. Why: #3729.
    fn catalog_for(&mut self, model_keys: &[&str]) -> Result<Vec<CatalogFact>, HostError> {
        let _ = model_keys;
        self.list_catalog()
    }
    fn load(
        &mut self,
        model_key: &str,
        identifier: &str,
        min_ctx: u32,
        deadline: Deadline,
    ) -> Result<LoadReport, HostError>;
    fn unload(&mut self, target: &OwnedTarget, deadline: Deadline) -> Result<(), HostError>;
    /// `None` when the catalog states none. Read before a load is decided ([`crate::refuse_beyond_limit`]).
    /// Why: #3639.
    fn context_limit(&mut self, model_key: &str) -> Option<u64> {
        let _ = model_key;
        None
    }
    /// What a host cannot read it leaves out, and the estimate falls back to the catalog size. Why: #3508.
    fn arch_facts(&mut self, model_keys: &[&str]) -> ModelArch {
        let _ = model_keys;
        ModelArch::default()
    }
    /// A double answers `false`, so it is never planned against the test machine's memory. Why: #3514.
    fn on_this_machine(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelArch {
    pub facts: BTreeMap<String, ArchFacts>,
    /// From a GGUF header: llama.cpp allocates the whole KV cache at load, where MLX grows it as the context fills.
    /// Why: #3508.
    pub kv_at_load: std::collections::BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    Unavailable { detail: String },
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::Unavailable { detail } => write!(f, "resource probe unavailable: {detail}"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// The core branches on pools, never on the platform. Why: #1274.
pub trait ResourceProbe {
    fn pools(&mut self) -> Result<Pools, ProbeError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_probe_errors_render_their_fields() {
        let cases = [
            (
                HostError::Timeout { phase: "load", waited: Duration::from_secs(3) },
                "host call timed out (phase: load, waited 3s)",
            ),
            (HostError::UnknownModel { model_key: "m".into() }, "host does not know model \"m\""),
            (
                HostError::InsufficientResources { detail: "no RAM".into() },
                "host refused: insufficient resources (no RAM)",
            ),
            (
                HostError::NotResident { identifier: "darkmux:m".into() },
                "\"darkmux:m\" is not resident: nothing to unload",
            ),
            (HostError::CommandFailed { detail: "exit 1".into() }, "host command failed: exit 1"),
        ];
        for (err, want) in cases {
            assert_eq!(err.to_string(), want);
        }
        assert_eq!(
            ProbeError::Unavailable { detail: "no vm_stat".into() }.to_string(),
            "resource probe unavailable: no vm_stat"
        );
        assert_eq!(Deadline::from_secs(7), Deadline(Duration::from_secs(7)));
    }
}
