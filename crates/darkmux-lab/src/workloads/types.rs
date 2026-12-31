
use darkmux_types::Profile;
use darkmux_types::session_id::{RunId, SessionId};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct VerifySpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub must_contain: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub must_not_contain: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Line coverage, read only for a fixture with `baseline.test_count`. The `command` must ask for coverage
    /// itself: a missing coverage table fails the gate. Why: #2833.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_min_pct: Option<f32>,
    /// What the reply's first JSON object must hold, field by field (forms: `crate::providers::expect`). A reply
    /// cut off mid-object is not graded from an object nested in it. Why: #3350, #3351.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<serde_json::Map<String, serde_json::Value>>,
    /// Checks on the run's result, each tied to the prompt sentence it grades. Why: #3353.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grade: Option<crate::workloads::grade_spec::GradeSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReplyRoom {
    /// The rest of the context window after the prompt.
    Context,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct ExpectedSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_cluster_seconds: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_cluster_seconds: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_rate: Option<f32>,
    // The baseline test count lives in the fixture's manifest: it is what "untouched" means there. Why: #2833.
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct WorkloadSpec {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A darkmux role id; `None` lets the provider pick its default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "promptFile"
    )]
    pub prompt_file: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "sandboxSeed"
    )]
    pub sandbox_seed: Option<String>,
    /// Written into the sandbox before every dispatch, over any `sandboxSeed` copy, so runs start the same.
    /// Keys must be relative paths inside the sandbox. Why: #339.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        rename = "setupContent"
    )]
    pub setup_content: BTreeMap<String, String>,
    /// Setup refuses an empty sandbox with no `setupContent` instead of dispatching against nothing. Why: #339.
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        rename = "requiresExternalSandbox"
    )]
    pub requires_external_sandbox: bool,
    /// `<name>@<version>`, matched literally against a fixture's `satisfies`, never as a semver range (#871).
    /// Unset uses the workload's default sandbox path. Why: #490.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_fixture: Option<String>,
    /// `context`: the model's window minus the prompt. Absent: the dispatch's own default. Why: #3350.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "replyRoom")]
    pub reply_room: Option<ReplyRoom>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<ExpectedSpec>,
    /// darkmux injects its runtime binary into this image. `None` uses the default runtime image. Why: #703.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Runtime name to version. On the host each comes from `~/.darkmux/toolchains/`, or the run is refused
    /// before a model loads. Under Docker the `image` supplies them. Why: #3831.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runtimes: BTreeMap<String, String>,
    /// `tool-bench` only, as are the next three. Kept as JSON so the provider can name a bad value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trials: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "taskTimeoutSeconds")]
    pub task_timeout_seconds: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "chainDepths")]
    pub chain_depths: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<serde_json::Value>,
    /// Forward-compat overflow: an unknown key lands here so a load survives
    /// it; the unknown-key gate refuses it (`darkmux_types::user_files`).
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct WorkloadManifest {
    /// Absent means written before the marker existed, which is accepted; a newer value is refused. Why: #3035.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub workload: WorkloadSpec,
}

/// The eval document a workload was parsed from, hashed from the bytes that were parsed. Why: #3361, #3776.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvalDocument {
    pub eval_dir: String,
    /// Inside the fixture, with `/` between the parts.
    pub workload_path: String,
    pub workload_sha256: String,
    /// The eval's other files this batch read, by path in the fixture, hashed as read. Why: #3775.
    pub inputs: std::collections::BTreeMap<String, String>,
}

impl EvalDocument {
    /// A path the document names, as a path in the fixture.
    pub(crate) fn beside(&self, rel: &str) -> String {
        let dir = self.workload_path.rsplit_once('/').map_or("", |(dir, _)| dir);
        format!("{dir}/{rel}")
    }
}

/// `source` lets the run banner name the tier that won. Why: #2553.
#[derive(Debug, Clone)]
pub(crate) struct LoadedWorkload {
    pub manifest: WorkloadManifest,
    pub base_dir: std::path::PathBuf,
    pub source: WorkloadSource,
    /// Read once by `lab run`'s preflight, so nothing written into the sandbox changes the role. While `None`,
    /// a workload bound to a fixture is refused. Why: #3363.
    pub lab_inputs: Option<darkmux_crew::dispatch::LabInputs>,
    /// Measured by `lab run`'s preflight in a Docker run's image; empty for any other sandbox. Why: #3832.
    pub image_runtimes: std::collections::BTreeMap<String, String>,
    /// Read once per batch, so every run uses the image the preflight measured. Why: #3832.
    pub placement: Option<crate::providers::coding_task::RunPlacement>,
    /// Set for [`WorkloadSource::Eval`] only. Why: #3776.
    pub eval_document: Option<EvalDocument>,
}

/// The tier that won. `OnDisk` and `Embedded` stay distinct so a surface can report which. Why: #2553.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkloadSource {
    /// The eval's own document, which wins over every other tier. Why: #3361.
    Eval,
    User,
    /// Never the shell's cwd. Why: #2553.
    OnDisk,
    Embedded,
}

impl WorkloadSource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            WorkloadSource::Eval => "eval",
            WorkloadSource::User => "user",
            WorkloadSource::OnDisk => "on-disk",
            WorkloadSource::Embedded => "embedded",
        }
    }
}

impl std::fmt::Display for WorkloadSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct VerifyOutcome {
    pub passed: bool,
    pub details: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RunResult {
    pub ok: bool,
    pub duration_ms: u128,
    pub verify: Option<VerifyOutcome>,
    pub error: Option<String>,
    /// The runtime's `escalation_*` result. `error` stays `None` with it: an escalation is not an error. Why: #3953.
    pub escalation: Option<String>,
    /// Kept so the grader places the suite where the run placed its own tests. Why: #3953.
    pub placement: Option<crate::providers::coding_task::RunPlacement>,
    /// By the model: what setup and the verify command wrote is not its work. `None` when it was not hashed.
    /// Why: #2833.
    pub sandbox_changed: Option<bool>,
}

impl RunResult {
    pub(crate) fn end(&self) -> crate::lab::dispatch_end::DispatchEnd {
        use crate::lab::dispatch_end::DispatchEnd;
        match (&self.escalation, self.ok) {
            (Some(reason), _) => DispatchEnd::Escalated { reason: reason.clone() },
            (None, true) => DispatchEnd::Completed,
            (None, false) => DispatchEnd::Failed,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct InspectionReport {
    pub run_id: String,
    pub workload_id: String,
    pub walltime_ms: u128,
    pub turns: u32,
    pub compactions: u32,
    /// The runtime's rests between turns, summed; 0 when it took none. Why: #2094.
    pub rest_ms: u64,
    pub mode: Option<RunMode>,
    /// `None` is neither pass nor fail: an old manifest, or no verify command. Never render it as a pass.
    /// Why: #2494.
    pub verify: Option<VerifyReport>,
    pub notes: Vec<String>,
}

/// The public twin of `VerifyOutcome`, which is crate-internal. Why: #2494.
#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub passed: bool,
    pub details: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Fast,
    Slow,
}

pub(crate) trait WorkloadProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn setup(&self, loaded: &LoadedWorkload, run_dir: &Path, sandbox_dir: &Path) -> Result<()>;
    /// Lets `lab run` pick the profile for the role the provider dispatches. `None` when there is no single
    /// role. Why: #2902.
    fn dispatch_role(&self, _loaded: &LoadedWorkload) -> Option<String> {
        None
    }
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        loaded: &LoadedWorkload,
        run_dir: &Path,
        sandbox_dir: &Path,
        profile: &Profile,
        profile_name: &str,
        // The `--profiles-file`: the dispatch must resolve its model from it too. Why: #984.
        config_path: Option<&str>,
        // `Some` overrides the profile's compaction fields (the loop lab); `lab run` passes `None`. Why: #986.
        loop_override: Option<&crate::lab::loop_report::LoopCompactionOverride>,
        // `on_session_id` is called at most once, after the session id is minted and before the dispatch. A
        // provider with many sessions (`tool-bench`) never calls it. Why: #2511.
        run: &RunId,
        on_session_id: &mut dyn FnMut(&SessionId),
    ) -> Result<RunResult>;
    fn inspect(&self, loaded: &LoadedWorkload, run_dir: &Path) -> Result<InspectionReport>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_manifest_round_trips() {
        let json = r#"{
            "workload": {
                "id": "quick-q",
                "provider": "prompt",
                "description": "A trivial demonstration workload.",
                "role": "code-reviewer",
                "prompt": "What is one observable difference?",
                "verify": {"must_contain": ["active"]}
            }
        }"#;
        let parsed: WorkloadManifest = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.workload.id, "quick-q");
        assert_eq!(parsed.workload.provider, "prompt");
        assert_eq!(parsed.workload.role.as_deref(), Some("code-reviewer"));
        let v = parsed.workload.verify.as_ref().unwrap();
        assert_eq!(v.must_contain, vec!["active".to_string()]);
    }

    #[test]
    fn workload_manifest_rejects_missing_id() {
        let json = r#"{"workload":{"provider":"prompt"}}"#;
        let result: Result<WorkloadManifest, _> = serde_json::from_str(json);
        assert!(result.is_err());
    }

    #[test]
    fn workload_manifest_unknown_key_still_loads() {
        let json = r#"{"workload":{"id":"x","provider":"custom","customField":"customValue"}}"#;
        let parsed: WorkloadManifest = serde_json::from_str(json).unwrap();
        assert!(parsed.workload.extras.contains_key("customField"));
    }

    #[test]
    fn run_mode_equality() {
        assert_eq!(RunMode::Fast, RunMode::Fast);
        assert_ne!(RunMode::Fast, RunMode::Slow);
    }

    #[test]
    fn workload_source_equality() {
        assert_eq!(WorkloadSource::OnDisk, WorkloadSource::OnDisk);
        assert_ne!(WorkloadSource::OnDisk, WorkloadSource::User);
        assert_ne!(WorkloadSource::OnDisk, WorkloadSource::Embedded);
        assert_ne!(WorkloadSource::Embedded, WorkloadSource::User);
    }

    #[test]
    fn workload_source_label_and_display_agree() {
        for src in [WorkloadSource::User, WorkloadSource::OnDisk, WorkloadSource::Embedded] {
            assert_eq!(src.label(), src.to_string());
        }
        assert_eq!(WorkloadSource::User.label(), "user");
        assert_eq!(WorkloadSource::OnDisk.label(), "on-disk");
        assert_eq!(WorkloadSource::Embedded.label(), "embedded");
    }

    #[test]
    fn verify_outcome_default() {
        let v = VerifyOutcome::default();
        assert!(!v.passed);
        assert!(v.details.is_empty());
    }

    #[test]
    fn expected_spec_parses_clusters() {
        let json = r#"{
            "fast_cluster_seconds": [197, 280],
            "slow_cluster_seconds": [600, 950],
            "slow_rate": 0.33
        }"#;
        let parsed: ExpectedSpec = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.fast_cluster_seconds, Some((197, 280)));
        assert_eq!(parsed.slow_cluster_seconds, Some((600, 950)));
        assert_eq!(parsed.slow_rate, Some(0.33));
    }

    /// Why: #2833.
    #[test]
    fn expected_spec_ignores_retired_test_count_baseline_key() {
        let json = r#"{"slow_rate": 0.5, "test_count_baseline": 14}"#;
        let parsed: ExpectedSpec = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.slow_rate, Some(0.5));
    }

    #[test]
    fn verify_spec_coverage_min_pct_defaults_to_none() {
        let parsed: VerifySpec = serde_json::from_str(r#"{"command": "npm test"}"#).unwrap();
        assert_eq!(parsed.coverage_min_pct, None);
    }

    #[test]
    fn verify_spec_parses_coverage_min_pct() {
        let parsed: VerifySpec =
            serde_json::from_str(r#"{"command": "npm test", "coverage_min_pct": 85.0}"#).unwrap();
        assert_eq!(parsed.coverage_min_pct, Some(85.0));
    }
}
