//! A lab run's `manifest.json`. Unknown keys survive in `extras`, and `null` ("checked, nothing to report") stays
//! distinct from absent ("predates the field"). Why: #3035.

use anyhow::{Context, Result};
use darkmux_flow::payload::lenient;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

pub const MANIFEST_FILE: &str = "manifest.json";

/// Keeps an explicit `null` (`Some(None)`) apart from a missing or wrong-typed key (`None`).
fn present<'de, T: serde::de::DeserializeOwned, D: Deserializer<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    let v = Value::deserialize(d)?;
    if v.is_null() {
        return Ok(Some(None));
    }
    Ok(serde_json::from_value(v).ok().map(Some))
}

fn failed_unless_true<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(d)?.as_bool().unwrap_or(false))
}

fn text_or_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Value::deserialize(d)?.as_str().unwrap_or_default().to_string())
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RunManifest {
    /// 4 added `fixture`, 5 `verify`, 6 the work gate, 7 dropped `metrics.json`, 8 added `escalation`.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u64>,
    /// A newer value than this build knows is refused (#3035).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub manifest_schema_version: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub profile_description: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The dispatch path completed; the workload's own result is `verify`.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Absent: the run predates the field. `null`: the workload declares no verify command.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub verify: Option<Option<ManifestVerify>>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// `null` when it could not be hashed.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub final_hash: Option<Option<String>>,
    /// Written only when the dispatch stopped on purpose (#3039).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub escalation: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub refused_artifacts: Option<Vec<RefusedArtifactRecord>>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub fixture: Option<ManifestFixture>,
    /// Absent on a run from before 5.4.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub darkmux: Option<darkmux_types::BuildInfo>,
    /// Recorded at the run: a rolling release has no install time to infer it from later (#3953).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// From the profile the run loaded, a `--profiles-file` included.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u32>,
    /// An estimate: one per two UTF-8 bytes plus the template overhead. The endpoint's own count is on the trajectory.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_counted: Option<u32>,
    /// (#3397) From the registry as loaded at the start, so a later edit never rewrites an old run.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub model_hardware: Option<Vec<ModelHardware>>,
    /// (#3397) Absent when the replies named no model, or more than one.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    /// (#3397) As sent, byte for byte. Always absent with tools: the container's runtime never sends one.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// (#3112) A measured variable, so a Seatbelt run is never read as a Docker one.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub isolation: Option<RunIsolation>,
    /// Absent: the run predates it. Why: #3395.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub ran_with: Option<super::ran_with::RanWith>,
    /// Absent: the run predates it. Why: #3320.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub hardware: Option<super::ran_with::RunHardware>,
    /// What darkmux itself ended the run for. Why: #3999.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub killed_by: Option<darkmux_flow::payload::KilledBy>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// What `darkmux lab loop` changed about a run, by flag name; absent when nothing was. Why: #3775.
pub const LOOP_CHANGES: &str = "loop_changes";

/// Recorded by name; the run's own log names the tag.
pub const RUNTIME_IMAGE_TESTS: &str = "darkmux-runtime";

/// (#3861) Each runtime's exact versions: more than one when a run's starts picked different builds.
pub type Builds = std::collections::BTreeMap<String, std::collections::BTreeSet<String>>;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunIsolation {
    /// Absent when the setting was refused (#3112).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// `docker:<image>`, `seatbelt` or `host` (#3112).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<String>,
    /// The workload's pinned image, when a host sandbox did not use it (#3112).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_not_used: Option<String>,
    /// (#3831) Builds darkmux supplied, by name and exact version. Absent under Docker, where the image has them.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub runtimes: std::collections::BTreeMap<String, String>,
    /// (#3832) Measured in the run's image, never copied from the declaration. A Docker run with tests on the host
    /// uses both this and `runtimes`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub image_runtimes: std::collections::BTreeMap<String, String>,
    /// (#3861) Builds a host sandbox got that the workload does not declare, under the part that ran them: `model`, `tests`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub default_runtimes: std::collections::BTreeMap<String, Builds>,
    /// (#3861) Written only when true: no test command and no suite of this run started, so its tests used no build.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tests_never_started: bool,
    /// (#3312) What the model's sandbox reached: `model-endpoint` or `open`. Absent when the model had no sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// (#3831) Kept, so an older darkmux rewriting the manifest never drops a newer field.
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HardwareFrom {
    /// Always the submitting machine (#3397).
    Managed,
    /// A host the built-in provider registry lists: always `unknown` (#3397).
    Provider,
    /// Its own declared `hardware`, or none (#3397).
    Endpoint,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelHardware {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    pub from: HardwareFrom,
    /// `None` only for an endpoint that declared none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<darkmux_types::Hardware>,
    /// Only for [`HardwareFrom::Provider`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// For a message; never shared (#3397).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

/// `darkmux:<id>` names a managed model, and also an endpoint's model of that whole id, as another Mac's darkmux lists
/// its own; a bare name is an endpoint's. Several can match: decide from what they agree on. Why: #3644, #3397.
pub fn by_wire_name<'a, T>(
    items: &'a [T],
    dispatched: &str,
    names: impl Fn(&T, &str) -> bool,
    managed: impl Fn(&T) -> bool,
) -> Vec<&'a T> {
    let id = dispatched.strip_prefix("darkmux:");
    let whole = |t: &T| names(t, dispatched) && (id.is_some() || !managed(t));
    let of_id = |t: &T| id.is_some_and(|id| managed(t) && names(t, id));
    let named: Vec<&T> = items.iter().filter(|t| whole(t) || of_id(t)).collect();
    if !named.is_empty() {
        return named;
    }
    items.iter().filter(|t| names(t, id.unwrap_or(dispatched))).collect()
}

/// A managed Flint server answers to `flint` whatever its model id, so that name matches every managed entry; all
/// of them are this machine's. Why: #3953.
pub fn snapshot_matches<'a>(snapshot: &'a [ModelHardware], dispatched: &str) -> Vec<&'a ModelHardware> {
    let managed = |e: &ModelHardware| e.from == HardwareFrom::Managed;
    let names = |e: &ModelHardware, id: &str| {
        e.model == id
            || e.identifier.as_deref() == Some(id)
            || (id == darkmux_profiles::engine::flint::SERVED_NAME && managed(e))
    };
    by_wire_name(snapshot, dispatched, names, managed)
}

/// (#3397) `None` when the replies disagree. A compactor's calls never count: it is not the model being measured.
pub fn served_model_in(trajectory: &str) -> Option<String> {
    let mut names = served_models_in(trajectory).into_iter();
    names.next().filter(|_| names.next().is_none())
}

/// Every model the run's replies named. Why: #3397.
pub fn served_models_in(trajectory: &str) -> std::collections::BTreeSet<String> {
    use darkmux_trajectory::event::{parse_line, TrajectoryEvent};
    trajectory
        .lines()
        .filter_map(parse_line)
        .filter_map(|e| match e {
            TrajectoryEvent::ModelCompleted(c) => c.reported_model.filter(|m| !m.trim().is_empty()),
            _ => None,
        })
        .collect()
}

pub fn model_hardware_of(profile: &darkmux_types::Profile) -> Vec<ModelHardware> {
    use darkmux_types::HardwareBasis;
    profile
        .models
        .iter()
        .filter_map(|m| {
            let basis = m.endpoint.as_ref().map_or(HardwareBasis::Managed, |e| e.hardware_basis());
            let from = match basis {
                HardwareBasis::Managed => HardwareFrom::Managed,
                HardwareBasis::Provider(_) => HardwareFrom::Provider,
                HardwareBasis::Declared(_) | HardwareBasis::Undeclared => HardwareFrom::Endpoint,
                // Preflight refuses an unreadable host before a run starts.
                HardwareBasis::Unusable | HardwareBasis::UnreadableHost => return None,
            };
            Some(ModelHardware {
                model: m.id.clone(),
                identifier: m.identifier.clone(),
                from,
                hardware: basis.hardware(),
                provider: match basis {
                    HardwareBasis::Provider(p) => Some(p.name.to_string()),
                    _ => None,
                },
                endpoint: m.endpoint.as_ref().and_then(|e| e.named_id()).map(str::to_string),
            })
        })
        .collect()
}

/// Older runs wrote a bare string and a hand edit can leave anything; reading never fails on it (#3035).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ManifestVerify {
    Report(Box<ManifestVerifyReport>),
    Legacy(String),
    Unrecognized(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestVerifyReport {
    /// Missing or not a boolean reads as failed, never passed (#2833).
    #[serde(default, deserialize_with = "failed_unless_true")]
    pub passed: bool,
    #[serde(default, deserialize_with = "text_or_empty")]
    pub details: String,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub work_gate: Option<WorkGate>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub grade: Option<GradeRecord>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct GradeRecord {
    pub passed: bool,
    pub checks: Vec<GradeCheck>,
    /// From the grader's own run of the suite (#3353).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_passed: Option<u64>,
    /// The verdict before grading, so a regrade ANDs with it and not with itself (#3353).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ungraded_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ungraded_details: Option<String>,
    /// (#3386) In the workload's declared order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Vec<CriterionResult>>,
    /// (#3832) In `isolation.tests`'s words. `lab submit` refuses a run graded elsewhere than its tests ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_in: Option<String>,
    /// (#3776) SHA-256 of the eval document that graded; absent for a workload of no eval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grader_sha256: Option<String>,
    /// (#3776) Its author's reason, when another grader than the run's own recorded this verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regraded_because: Option<String>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CriterionResult {
    pub id: String,
    /// Also false when `not_graded`, so a reader that does not know that key fails closed.
    pub passed: bool,
    /// (#3994) The planted bugs that decide it could not be run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_graded: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct GradeCheck {
    pub id: String,
    pub passed: bool,
    pub evidence: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<String>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkGate {
    /// Failed closed: the gate could not be applied (#2833).
    Forced { forced_failure_reason: String },
    Evidence(Box<WorkGateEvidence>),
}

/// `null` marks a measurement the gate could not read; an absent key was never written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkGateEvidence {
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub baseline_test_count: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub tests_total: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub tests_passed: Option<Option<u64>>,
    /// Signed: a shrinking suite is visible.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub tests_added: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub tests_failed: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub tests_skipped: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub tests_todo: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub sandbox_changed: Option<Option<bool>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub coverage_min_pct: Option<Option<f64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<Option<f64>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub command_tampered: Option<Option<String>>,
    /// The command's own exit, apart from the gated `passed` (#2833).
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub command_passed: Option<Option<bool>>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ManifestFixture {
    /// `null` for a self-contained workload.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub source_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub baseline_hash: Option<Option<String>>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefusedArtifactRecord {
    pub file: String,
    pub reason: String,
}

impl RunManifest {
    pub fn read(run_dir: &Path) -> Result<Self> {
        let path = run_dir.join(MANIFEST_FILE);
        let raw = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
    }

    /// A corrupt manifest is still an error.
    pub fn read_or_default(run_dir: &Path) -> Result<Self> {
        if run_dir.join(MANIFEST_FILE).exists() {
            Self::read(run_dir)
        } else {
            Ok(Self::default())
        }
    }

    pub fn read_lenient(run_dir: &Path) -> Option<Self> {
        Self::read(run_dir).ok()
    }

    /// Replaced whole, so a crash or a full disk keeps the old one. Why: #945.
    pub fn write(&self, run_dir: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        crate::lab::sandbox_write::write_file(run_dir, Path::new(MANIFEST_FILE), text.as_bytes())
            .with_context(|| format!("writing {}", run_dir.join(MANIFEST_FILE).display()))
    }

    /// Never lowers it: a provider may have written a higher one.
    pub fn raise_schema_version(&mut self, to: u64) {
        self.schema_version = Some(self.schema_version.unwrap_or(0).max(to));
    }

    pub fn verify_report(&self) -> Option<&ManifestVerifyReport> {
        match self.verify.as_ref()?.as_ref()? {
            ManifestVerify::Report(r) => Some(r.as_ref()),
            _ => None,
        }
    }

    /// `None` when nothing was checked, or when an older shape names no verdict.
    pub fn verify_passed(&self) -> Option<bool> {
        self.verify_report().map(|r| r.passed)
    }

    pub fn final_hash_value(&self) -> Option<&str> {
        self.final_hash.as_ref()?.as_deref()
    }

    pub fn baseline_hash(&self) -> Option<&str> {
        self.fixture.as_ref()?.baseline_hash.as_ref()?.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn round_trips(raw: Value) -> RunManifest {
        let typed: RunManifest = serde_json::from_value(raw.clone()).expect("reads");
        assert_eq!(serde_json::to_value(&typed).unwrap(), raw, "writes back the JSON it read");
        typed
    }

    /// Why: #945.
    #[test]
    fn a_rewrite_replaces_the_manifest_so_a_reader_or_a_failed_write_keeps_the_old_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let named = |id: &str| RunManifest { run_id: Some(id.into()), ..Default::default() };
        named("first").write(tmp.path()).unwrap();
        let mut held = fs::File::open(tmp.path().join(MANIFEST_FILE)).unwrap();
        named("second").write(tmp.path()).unwrap();
        let mut seen = String::new();
        std::io::Read::read_to_string(&mut held, &mut seen).unwrap();
        assert!(seen.contains("first"), "a reader holding the old manifest still reads it whole: {seen}");
        assert_eq!(RunManifest::read(tmp.path()).unwrap().run_id.as_deref(), Some("second"));

        let blocked = tmp.path().join("blocked");
        fs::create_dir_all(blocked.join(MANIFEST_FILE)).unwrap();
        assert!(named("x").write(&blocked).is_err(), "a folder is in the manifest's place");
        for dir in [tmp.path(), blocked.as_path()] {
            let left: Vec<_> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name()).filter(|n| n != "blocked").collect();
            assert_eq!(left, [MANIFEST_FILE], "no temp file is left behind");
        }
    }

    #[test]
    fn every_shape_the_run_store_holds_writes_back_the_json_it_read() {
        round_trips(json!({"schema_version": 7, "manifest_schema_version": "1.0", "run_id": "r-1", "workload": "w",
            "provider": "coding-task", "profile": "p", "profile_description": "d", "duration_ms": 12, "ok": true,
            "verify": null, "session_id": "s", "sandbox": "/x", "final_hash": null,
            "fixture": {"source_path": null, "baseline_hash": null}}));
        let legacy = round_trips(json!({"durationMs": 5, "ok": false, "profile": "p", "profileDescription": "d",
            "provider": "prompt", "runId": "r", "schemaVersion": 3, "sessionId": "s", "workload": "w"}));
        assert_eq!(legacy.duration_ms, None, "a camelCase key is kept, not read as the snake_case field");
        assert_eq!(round_trips(json!({"verify": "pass"})).verify_passed(), None, "a bare word names no verdict");
        assert_eq!(round_trips(json!({"verify": {"passed": true, "details": "ok"}})).verify_passed(), Some(true));
        let gated = round_trips(json!({"verify": {"passed": false, "details": "no work", "work_gate": {
            "baseline_test_count": 14, "tests_total": 14, "tests_passed": 14, "tests_added": 0, "tests_failed": 0,
            "tests_skipped": 0, "tests_todo": 0, "sandbox_changed": false, "coverage_min_pct": 85.5,
            "coverage_pct": null, "command_tampered": null, "command_passed": true}}}));
        assert!(matches!(gated.verify_report().unwrap().work_gate, Some(WorkGate::Evidence(_))));
        let forced = round_trips(json!({"verify": {"passed": false, "details": "x", "work_gate": {"forced_failure_reason": "x"}}}));
        assert!(matches!(forced.verify_report().unwrap().work_gate, Some(WorkGate::Forced { .. })));
        round_trips(json!({"refused_artifacts": [{"file": "f", "reason": "symlink"}], "escalation": "escalation_x",
            "a_later_key": {"nested": [1, 2]}}));
    }

    #[test]
    fn a_verify_that_is_absent_stays_absent_and_one_that_is_null_stays_null() {
        assert_eq!(round_trips(json!({"ok": true})).verify, None);
        assert_eq!(round_trips(json!({"ok": true, "verify": null})).verify, Some(None));
        assert_eq!(round_trips(json!({"final_hash": null})).final_hash, Some(None));
    }

    /// Why: #3035.
    #[test]
    fn a_wrong_typed_field_costs_that_field_and_nothing_around_it() {
        let m: RunManifest = serde_json::from_value(json!({"ok": "true", "workload": "w", "provider": "p",
            "duration_ms": "9", "schema_version": [], "fixture": {"source_path": 3, "baseline_hash": "h"},
            "escalation": 4})).unwrap();
        assert_eq!((m.ok, m.duration_ms, m.schema_version, m.escalation.clone()), (None, None, None, None));
        assert_eq!((m.workload.as_deref(), m.provider.as_deref()), (Some("w"), Some("p")));
        assert_eq!(m.baseline_hash(), Some("h"));
        let m: RunManifest = serde_json::from_value(json!({"verify": {"passed": true, "details": "d",
            "work_gate": {"tests_total": "14", "tests_passed": 14, "command_passed": true}}, "final_hash": 5})).unwrap();
        assert_eq!(m.verify_passed(), Some(true), "an explicit pass survives a bad nested key");
        let Some(WorkGate::Evidence(g)) = &m.verify_report().unwrap().work_gate else { panic!("evidence") };
        assert_eq!((g.tests_total, g.tests_passed), (None, Some(Some(14))));
        assert_eq!(m.final_hash, None);
        let m: RunManifest = serde_json::from_value(json!({"verify": {"passed": true, "work_gate": 7}})).unwrap();
        assert_eq!(m.verify_passed(), Some(true));
    }

    #[test]
    fn a_partial_gate_and_a_float_rewrite_as_they_were() {
        round_trips(json!({"verify": {"passed": true, "details": "d", "work_gate": {"tests_total": 3, "command_passed": true}},
            "fixture": {"baseline_hash": "h"}}));
        round_trips(json!({"verify": {"passed": true, "details": "d", "work_gate": {"coverage_min_pct": 85.3,
            "coverage_pct": 91.25}}}));
    }

    /// Why: #2833.
    #[test]
    fn a_verify_with_no_passed_key_reads_as_failed() {
        let m: RunManifest = serde_json::from_value(json!({"verify": {"details": "no passed key at all"}})).unwrap();
        assert_eq!(m.verify_passed(), Some(false));
        let m: RunManifest = serde_json::from_value(json!({"verify": {"passed": "yes", "details": 4}})).unwrap();
        assert_eq!(m.verify_passed(), Some(false));
    }

    /// Why: #3397.
    #[test]
    fn the_model_hardware_snapshot_reads_the_registry_as_loaded() {
        let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(json!({
            "profiles": {"p": {"models": [
                {"id": "qwen", "n_ctx": 1},
                {"id": "haiku", "identifier": "claude-haiku", "endpoint": "claude"},
                {"id": "flint", "endpoint": "studio"},
                {"id": "bare", "endpoint": "bare"},
                {"id": "gone", "endpoint": "missing"}]}},
            "endpoints": {"claude": {"url": "https://api.anthropic.com/v1"},
                "studio": {"url": "http://studio.local:8080/v1", "hardware": "unknown"},
                "bare": {"url": "http://127.0.0.1:8080/v1"}}})).unwrap();
        reg.materialize_endpoints();
        let snap = model_hardware_of(&reg.profiles["p"]);
        let row = |m: &str| snap.iter().find(|r| r.model == m).cloned();
        use darkmux_types::Hardware::{SubmittingMachine, Unknown};
        assert_eq!(row("qwen").map(|r| (r.from, r.hardware)), Some((HardwareFrom::Managed, Some(SubmittingMachine))));
        let haiku = row("haiku").unwrap();
        assert_eq!((haiku.from, haiku.hardware, haiku.provider.as_deref()), (HardwareFrom::Provider, Some(Unknown), Some("Anthropic API")));
        assert_eq!(haiku.identifier.as_deref(), Some("claude-haiku"));
        assert_eq!(row("flint").map(|r| (r.from, r.hardware, r.endpoint)), Some((HardwareFrom::Endpoint, Some(Unknown), Some("studio".into()))));
        assert_eq!(row("bare").map(|r| (r.from, r.hardware)), Some((HardwareFrom::Endpoint, None)), "undeclared stays undeclared");
        assert!(row("gone").is_none(), "an endpoint darkmux cannot use says nothing");
        let m = RunManifest { model_hardware: Some(snap.clone()), ..RunManifest::default() };
        let back: RunManifest = serde_json::from_value(serde_json::to_value(&m).unwrap()).unwrap();
        assert_eq!(back.model_hardware, Some(snap));
        let raw = serde_json::to_value(&m).unwrap();
        assert!(!raw.to_string().contains("anthropic.com") && !raw.to_string().contains("studio.local"), "no host: {raw}");
    }

    /// Why: #3397.
    #[test]
    fn the_served_model_is_the_one_name_the_replies_agree_on() {
        let completed = |m: Option<&str>| {
            let mut v = json!({"type": "model.completed", "seq": 1, "ts": 1, "finish_reason": "stop"});
            if let Some(m) = m {
                v["reported_model"] = json!(m);
            }
            v.to_string()
        };
        let compaction = json!({"type": "compaction.call", "generation": 1, "ts": 1, "requested_model": "util",
            "reported_model": "util-4b"}).to_string();
        let doc = |lines: &[String]| lines.join("\n");
        assert_eq!(served_model_in(&doc(&[completed(Some("a-1")), completed(Some("a-1")), compaction.clone()])).as_deref(), Some("a-1"));
        assert_eq!(served_model_in(&doc(&[completed(Some("a-1")), completed(None)])).as_deref(), Some("a-1"), "a reply that named none adds no name");
        assert_eq!(served_model_in(&doc(&[completed(Some("a-1")), completed(Some("a-2"))])), None, "more than one");
        assert_eq!(served_model_in(&doc(&[completed(None), compaction])), None, "none, and the compactor's name is not the run's");
        assert_eq!(served_model_in(&doc(&[completed(Some(" "))])), None);
    }

    /// Why: #3831.
    #[test]
    fn an_unknown_isolation_key_survives_a_rewrite() {
        let written = json!({"run_id": "r", "isolation": {"sandbox": "seatbelt", "runtimes": {"node": "24.22.3"}, "later": {"x": 1}}});
        let read: RunManifest = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap()["isolation"], written["isolation"]);
    }

    /// Why: #3112.
    #[test]
    fn the_isolation_block_round_trips() {
        let m = RunManifest {
            isolation: Some(RunIsolation { extras: Default::default(), runtimes: Default::default(), image_runtimes: Default::default(), default_runtimes: Default::default(), tests_never_started: false, network: None, sandbox: Some("seatbelt".into()), tests: Some("seatbelt".into()), image_not_used: Some("node:22".into()) }),
            ..RunManifest::default()
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["isolation"], json!({"sandbox": "seatbelt", "tests": "seatbelt", "image_not_used": "node:22"}));
        assert_eq!(serde_json::from_value::<RunManifest>(v).unwrap(), m);
        assert_eq!(serde_json::from_value::<RunManifest>(json!({"run_id": "r"})).unwrap().isolation, None);
    }

    /// Why: #3861.
    #[test]
    fn tests_that_never_started_are_written_only_when_so() {
        let wrote = |tests_never_started| serde_json::to_value(RunIsolation { tests_never_started, ..Default::default() }).unwrap();
        assert_eq!(wrote(false), json!({}));
        assert_eq!(wrote(true), json!({"tests_never_started": true}));
        assert!(serde_json::from_value::<RunIsolation>(wrote(true)).unwrap().tests_never_started);
    }

    #[test]
    fn the_schema_version_is_only_raised() {
        let mut m = RunManifest { schema_version: Some(8), ..RunManifest::default() };
        m.raise_schema_version(4);
        assert_eq!(m.schema_version, Some(8));
        m.raise_schema_version(9);
        assert_eq!(m.schema_version, Some(9));
        let mut none = RunManifest::default();
        none.raise_schema_version(4);
        assert_eq!(none.schema_version, Some(4));
    }

    /// Operator-run, not CI: point it at a real run store and add `--run-ignored only`.
    #[test]
    #[ignore = "reads an operator's own run store: set DARKMUX_ROUNDTRIP_LAB"]
    fn real_run_manifests_round_trip() {
        let root = std::env::var("DARKMUX_ROUNDTRIP_LAB").expect("names a lab directory");
        let (mut n, mut bad) = (0, Vec::new());
        for entry in fs::read_dir(&root).unwrap().flatten() {
            let Ok(raw) = fs::read_to_string(entry.path().join(MANIFEST_FILE)) else { continue };
            let want: Value = serde_json::from_str(&raw).unwrap();
            n += 1;
            match serde_json::from_str::<RunManifest>(&raw) {
                Ok(typed) if serde_json::to_value(&typed).unwrap() == want => {}
                Ok(_) => bad.push(format!("{}: writes back different JSON", entry.path().display())),
                Err(e) => bad.push(format!("{}: {e}", entry.path().display())),
            }
        }
        println!("manifests {n}, mismatches {}", bad.len());
        assert!(bad.is_empty(), "{bad:#?}");
        assert!(n > 0);
    }
}
