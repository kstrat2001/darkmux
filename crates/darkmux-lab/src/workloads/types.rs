//! WorkloadProvider trait + manifest schema.
//!
//! A workload is **any prompt + optional setup + measurement criteria**.
//! Not just coding tasks. The provider determines what setup/run/inspect
//! mean for each kind of workload (prompt-only, coding-task, web-research,
//! document-analysis, creative-writing, etc.).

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
    /// (#2833) Minimum LINE coverage percentage the run's verify command
    /// must report, evaluated only for fixtures that also declare
    /// `baseline.test_count` (see `crate::lab::verify_gate`). `None` (the
    /// default — the `pepper-grinder` eval's workload does NOT set
    /// this) means no coverage rule is applied at all, matching today's
    /// behavior exactly.
    ///
    /// darkmux does NOT append a coverage flag to the declared `command`
    /// itself — the workload/fixture author owns the command shape (npm
    /// script, bare `node --test`, a Makefile target, …) and darkmux has no
    /// reliable way to inject `--experimental-test-coverage` into an
    /// arbitrary shell command. If this threshold is set, the declared
    /// `command` MUST itself request coverage (e.g.
    /// `"npm test -- --experimental-test-coverage"` or
    /// `"node --test --experimental-test-coverage test/*.test.js"`). If the
    /// verify output has no coverage table when this is set, that is a gate
    /// FAILURE with an explicit reason — never a silent pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_min_pct: Option<f32>,
    /// (`prompt`) The answer the reply's first JSON object that parses must
    /// give, field by field: exact values, `{"anyOf": [...]}` for each
    /// accepted answer, `{"includes": [...]}` for a list that may hold
    /// extras. A `{` that is not itself JSON is skipped; a reply cut off
    /// mid-object is not graded from an object nested inside it. The run
    /// passes when every field matches and records fields right out of
    /// fields expected beside the verdict (`crate::providers::expect`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<serde_json::Map<String, serde_json::Value>>,
    /// (`coding-task`, #3353) The grader: checks on the run's result, each
    /// tied to the prompt sentence it grades (`crate::lab::grade`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grade: Option<crate::workloads::grade_spec::GradeSpec>,
}

/// A workload's `replyRoom`.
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
    // (#2833) `test_count_baseline` REMOVED. It was declared here but never
    // read by any code (verified by grep before removal) — the actual
    // source of truth for a coding-task workload's baseline test count is
    // the FIXTURE's own `.fixture.json::baseline.test_count`
    // (`crate::lab::fixture::FixtureManifest`), since the count is a
    // property of the fixture (what "untouched" means), not of the
    // workload (which merely requires a fixture). `crate::lab::verify_gate`
    // reads it from there. A workload document still carrying
    // `"expected": {"test_count_baseline": N}` is refused by the unknown-key
    // gate with that removal named (`user_files::workload_retired`).
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct WorkloadSpec {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Darkmux role manifest id to dispatch the workload through.
    /// Looks up `templates/builtin/roles/<role>.json` for the system
    /// prompt + tool palette. Beat 36 directional principle: DM's
    /// concepts are primary — workloads reference DM roles, not OC
    /// agent personas.
    ///
    /// When `None`, providers fall back to a generic system prompt
    /// (today: `code-reviewer` as the default for prompt-shape
    /// workloads, since it's the role best-suited to single-turn
    /// QA-flavored tasks).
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
    /// Inline sandbox files shipped with the workload manifest itself
    /// — keys are paths relative to the sandbox dir, values are full
    /// file contents. The coding-task provider writes each pair into
    /// the sandbox before dispatch. Lets a workload bring a complete
    /// runnable scaffold without requiring an external project on
    /// disk; works with embedded workloads (unlike `sandboxSeed`,
    /// which needs a sibling directory). Example: a small Python
    /// file + a unittest that pairs with it.
    ///
    /// **Precedence with `sandboxSeed`**: when both are present, the
    /// seed copy runs first and `setupContent` overlays on top — keys
    /// in `setupContent` overwrite same-named files from the seed.
    /// Lets an embedded workload patch a specific file over a copied
    /// external seed.
    ///
    /// **Re-application**: applied on every dispatch (not skip-if-
    /// exists). The sandbox is operator-mutated by each run (the
    /// agent edits files); re-applying gives every dispatch a
    /// deterministic starting point.
    ///
    /// **Path safety**: keys MUST be relative paths under the sandbox.
    /// Absolute paths, `..` components, and Windows drive prefixes are
    /// rejected at setup time by the coding-task provider — prevents
    /// untrusted operator-installed workload manifests from writing
    /// outside the sandbox.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        rename = "setupContent"
    )]
    pub setup_content: BTreeMap<String, String>,
    /// Marks workloads that depend on an external sandbox (a Node
    /// project, a real repo checkout) that the operator must provide.
    /// When true, the coding-task provider checks at setup time
    /// whether the sandbox dir is empty AND no inline `setupContent`
    /// is present; if so, bails loud with an operator-actionable
    /// hint instead of dispatching against an empty workspace.
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        rename = "requiresExternalSandbox"
    )]
    pub requires_external_sandbox: bool,
    /// (#490) Declares which abstract fixture definition this workload
    /// needs at dispatch time. Format: `<name>@<version>` matched
    /// LITERALLY (e.g. `"node-refresh-token-rotation@1.0"`) — the version
    /// is an exact string, NOT a semver range. `@>=1.0`-style operators
    /// are not supported and the resolver rejects them loudly (semver
    /// support tracked in #496). When set, the lab resolver consults
    /// `~/.darkmux/lab-registry.json` for a fixture whose
    /// `.fixture.json::satisfies` equals this string; COW-clones it as
    /// the per-run sandbox source.
    ///
    /// When unset, falls back to the default sandbox path
    /// `{paths.sandboxes}/<workload-id>/` (the current convention for
    /// workloads with `setupContent` or no external dependency).
    ///
    /// Replaces the pre-#490 `DARKMUX_SANDBOX_<WORKLOAD-ID>` env-var
    /// resolution. Per the `no_compat_baggage_pre_1_0` doctrine, no
    /// env-var fallback ships.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_fixture: Option<String>,
    /// (`prompt`) How much room the reply gets. `context`: the profile
    /// model's `n_ctx` minus the prompt, sent as the dispatch's
    /// `max_completion_tokens`. Absent: the dispatch's own default, as before.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "replyRoom")]
    pub reply_room: Option<ReplyRoom>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<ExpectedSpec>,
    /// (#703 Slice 4) Docker image this workload should dispatch into. When
    /// set, darkmux injects its runtime binary into this image so the agent
    /// can compile/test the workload in-sandbox (e.g. `"rust:slim"` for a
    /// Rust fixture). `None` → the default slim runtime image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// (#3831, workload schema 1.3) The runtimes this workload's commands
    /// need, by name and version (`{"node": "24", "python": "3.13"}`): in a
    /// sandbox on the host (Seatbelt, Landlock) and for tests on the host,
    /// darkmux supplies each pinned build from `~/.darkmux/toolchains/`,
    /// first on PATH, or `lab run` refuses the run before any model loads
    /// (`darkmux_crew::managed_toolchain::declared` has the version rule).
    /// Under Docker the `image` supplies the runtimes and this is not used.
    /// Part of the workload document, so the eval's hash covers it; read
    /// once, with the rest of the document, before the run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runtimes: BTreeMap<String, String>,
    /// (`tool-bench`) Trials per task. Read as JSON and parsed by the
    /// provider, which accepts a quoted or integral-float number and names a
    /// bad one (`tool_bench::knob_u64_strict`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trials: Option<serde_json::Value>,
    /// (`tool-bench`) The per-task dispatch timeout override, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "taskTimeoutSeconds")]
    pub task_timeout_seconds: Option<serde_json::Value>,
    /// (`tool-bench`) The chaining ladder's depths.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "chainDepths")]
    pub chain_depths: Option<serde_json::Value>,
    /// (`tool-bench`) The task generator's seed.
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
    /// (#3035) Data-shape version of this file (`darkmux_types::data_version::WORKLOAD_SCHEMA_VERSION`).
    /// Absent means written before the marker existed, which is accepted; a
    /// newer value is refused by the unknown-key gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub workload: WorkloadSpec,
}

/// A loaded workload manifest, plus where it came from on disk so that
/// providers can resolve relative paths (promptFile, sandboxSeed) correctly.
///
/// `source` is consumed by `lab::run::lab_run`'s per-run banner (#2553) so an
/// operator can tell which tier actually won.
#[derive(Debug, Clone)]
pub(crate) struct LoadedWorkload {
    pub manifest: WorkloadManifest,
    pub base_dir: std::path::PathBuf,
    pub source: WorkloadSource,
    /// (#3363) The role this workload's dispatches run, read ONCE by `lab
    /// run` before the run starts (its preflight, `lab::run::read_lab_inputs`):
    /// for a workload bound to a fixture, the eval's own role files as bytes,
    /// so nothing a provider writes into the sandbox can change them. `None`
    /// until then; a provider then uses darkmux's compiled-in role for a
    /// workload bound to no fixture and refuses one bound to a fixture
    /// (`providers::lab_inputs`).
    pub lab_inputs: Option<darkmux_crew::dispatch::LabInputs>,
    /// (#3832) Each declared runtime's version as `lab run`'s preflight
    /// measured it in a Docker run's image (`lab::runtimes::preflight`),
    /// which the run's manifest records as `isolation.image_runtimes`. Empty
    /// for any other sandbox, and until the preflight runs.
    pub image_runtimes: std::collections::BTreeMap<String, String>,
    /// (#3832 re-review F3) The run's placement as `lab run`'s preflight read
    /// it (`RunPlacement::read`, once per batch): every run of the batch
    /// places its work, tests and manifest by it, so the image the preflight
    /// measured is the one each run uses. `None` until the preflight runs; a
    /// provider then reads the settings itself.
    pub placement: Option<crate::providers::coding_task::RunPlacement>,
}

/// Which tier a loaded workload actually resolved from — the WINNING tier of
/// the user → on-disk → embedded search order.
///
/// (#2553) Three DISTINCT variants, mirroring
/// `mission_config::MissionConfigSource`. Before this, `OnDisk` and
/// `Embedded` were folded into a single `Builtin` variant — which is exactly
/// why a workload resolving from the shell's cwd was indistinguishable from
/// the binary-embedded one: no field anywhere recorded which document had
/// actually won, so no surface could report it. Splitting the variant is
/// half of closing #2553; the other half is `workloads::load::builtin_dirs`
/// no longer searching cwd at all (see that function's doc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkloadSource {
    /// (#3361) `<eval_dir>/workloads/<id>.json` of a registered fixture: the
    /// eval's own document, which wins over every other tier.
    Eval,
    /// `<user workloads dir>/<id>.json` (or nested `<id>/workload.json`) —
    /// operator override.
    User,
    /// A `templates/builtin/workloads/<id>.json` (or nested form) found on
    /// disk — the explicit `DARKMUX_TEMPLATES_DIR`/`config.dirs.templates`
    /// override, or the `~/.darkmux/templates/...` / `/usr/local/share/...`
    /// candidates. (#2553) NOT the shell's cwd — see
    /// `workloads::load::builtin_dirs`.
    OnDisk,
    /// Compiled into the binary (`EMBEDDED_WORKLOADS`) — always resolvable
    /// even from a bare `cargo install`, no source tree needed.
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
    /// (F2) The runtime's own `escalation_*` result when the dispatch stopped
    /// on purpose to hand the work to a higher tier. `ok` is false then, but
    /// `error` stays `None`: an escalation is not an error.
    pub escalation: Option<String>,
    /// The run's placement settings, when it read them (a coding-task run):
    /// its grader, in the same run, places the suite where the run placed
    /// its own tests, from that one read.
    pub placement: Option<crate::providers::coding_task::RunPlacement>,
}

impl RunResult {
    /// How this run's dispatch ended, for the surfaces that must tell an
    /// escalation from an error.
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
    /// (#2094) Sum of the internal runtime's inter-turn rests for this run,
    /// from its trajectory. `0` when the run took no rests.
    pub rest_ms: u64,
    pub mode: Option<RunMode>,
    /// (#2494) The workload's own verify outcome, read back from the run
    /// manifest. `None` is a THIRD state, distinct from pass and fail: the
    /// manifest predates schema v4, or the workload declared no verify
    /// command, so nothing was checked. A consumer must not render `None`
    /// as a pass — that conflation is the defect this field closes, where
    /// a run whose tests failed still read green because the only recorded
    /// signal was `ok` (the DISPATCH path's result).
    pub verify: Option<VerifyReport>,
    pub notes: Vec<String>,
}

/// (#2494) The public, manifest-read twin of the crate-internal
/// `VerifyOutcome`. Separate type because `InspectionReport` is public
/// API and `VerifyOutcome` is `pub(crate)`.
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

/// Trait every workload provider implements. Stored as `Box<dyn WorkloadProvider>`
/// in the registry. Methods are sync; long-running operations are still wrapped
/// in `std::process::Command` calls (which block, but darkmux is a single-task
/// CLI so blocking is fine).
pub(crate) trait WorkloadProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn setup(&self, loaded: &LoadedWorkload, run_dir: &Path, sandbox_dir: &Path) -> Result<()>;
    /// (#2902 re-review C3) The role this workload's dispatches run as, so
    /// `lab run` picks the profile (`role_profiles.<role>`) for the SAME role
    /// the provider dispatches, and the A/B brief sizes for its model.
    /// `None` for a provider that dispatches no single role.
    fn dispatch_role(&self, _loaded: &LoadedWorkload) -> Option<String> {
        None
    }
    /// Run the workload through darkmux's in-house container-bounded
    /// runtime, the only dispatch path (#1405). The former `runtime`
    /// parameter (a single-variant enum) retired in #1426 ship-3 along with
    /// the enum itself; there is only one runtime, so the trait no longer
    /// threads it.
    ///
    /// Argument count exceeds clippy's default threshold; the trait shape
    /// mirrors the dispatch contract closely (the profile is inherent to a
    /// dispatch). A `RunContext` struct is a candidate cleanup but out of
    /// scope here.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        loaded: &LoadedWorkload,
        run_dir: &Path,
        sandbox_dir: &Path,
        profile: &Profile,
        profile_name: &str,
        // (#984) The `--profiles-file` the dispatch's model + context-window
        // resolution must load from, so a lab `--profiles-file` actually
        // reaches the dispatch (not just lab run's own profile lookup).
        config_path: Option<&str>,
        // (#986) Per-run compaction overrides for the loop lab. When
        // `Some`, the fields override what `CompactionDispatchArgs::
        // from_profile` derived (the loop-variation axis); `None` (the
        // `lab run` path) leaves the profile's compaction config intact.
        loop_override: Option<&crate::lab::loop_report::LoopCompactionOverride>,
        // (#2511) Called AT MOST ONCE, immediately after minting the
        // dispatch session id and BEFORE dispatching — the lab harness
        // (`lab::run`) wires this to `RunLifecycle::set_session_id`, so the
        // run's still-`Running` lifecycle record becomes joinable to its
        // own flow session while the dispatch is still live, not only once
        // `manifest.json` lands at the end. A provider with no single
        // governing dispatch session (`tool-bench` fans out into many, one
        // per task × trial) never calls it — `None` stays the honest
        // answer for that case, not a fabricated representative id.
        // The lab run this is: every dispatch the provider makes is a
        // session in it.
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

    /// An unknown key still loads (it lands in `extras`); the unknown-key
    /// gate is what refuses it.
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

    /// (#2833) `test_count_baseline` was removed from `ExpectedSpec`. A
    /// still-installed on-disk workload document carrying the old key must
    /// keep parsing (loading never crashes); the unknown-key gate is what
    /// refuses it, naming the removal (`user_files::workload_retired`).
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
