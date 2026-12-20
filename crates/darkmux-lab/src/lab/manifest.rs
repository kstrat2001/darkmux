//! A lab run's `manifest.json`, typed (#3035).
//!
//! Three providers write it and three later steps enrich it (the fixture
//! provenance, the write-the-tests work gate, an escalation), so its shape
//! used to live in each writer's `json!` literal and every reader's string
//! keys. This is the one definition.
//!
//! It reads leniently: every field is optional (a manifest predates each field
//! that was added to it), a key this type does not name lands in `extras` and
//! re-serializes flat, and a field a version wrote as an explicit `null`
//! (`verify`, `final_hash`) stays distinguishable from one it never wrote,
//! because `null` there means "checked, nothing to report" while absent means
//! "predates the feature".

use anyhow::{Context, Result};
use darkmux_flow::payload::lenient;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

/// The file a run's manifest is written to.
pub const MANIFEST_FILE: &str = "manifest.json";

/// [`lenient`] for a key whose `null` means something: `Some(None)` for an explicit `null`,
/// `Some(Some(v))` for a value, and `None` (absent) for a key that is missing or wrong-typed.
fn present<'de, T: serde::de::DeserializeOwned, D: Deserializer<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    let v = Value::deserialize(d)?;
    if v.is_null() {
        return Ok(Some(None));
    }
    Ok(serde_json::from_value(v).ok().map(Some))
}

/// `true` only for a JSON `true`.
fn failed_unless_true<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(d)?.as_bool().unwrap_or(false))
}

/// The string, or empty for anything else.
fn text_or_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Value::deserialize(d)?.as_str().unwrap_or_default().to_string())
}

/// What a lab run recorded about itself.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RunManifest {
    /// The manifest's own revision (4 added `fixture`, 5 `verify`, 6 the work
    /// gate, 7 dropped `metrics.json`, 8 `escalation`). The enrichers only
    /// raise it.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u64>,
    /// The run-manifest data version a newer darkmux is refused on.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub manifest_schema_version: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The profile NAME the run was requested under.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub profile_description: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Whether the dispatch path completed (not whether the workload's own
    /// verify passed: that is `verify`).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Absent: the run predates `verify`. `null`: the workload declares no
    /// verify command, so nothing was checked.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub verify: Option<Option<ManifestVerify>>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// The sandbox's content hash after the run; `null` when it could not be hashed.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub final_hash: Option<Option<String>>,
    /// The runtime's `escalation_*` result, written only when the dispatch
    /// stopped on purpose.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub escalation: Option<String>,
    /// Runtime artifacts the run refused to preserve; present only when something was.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub refused_artifacts: Option<Vec<RefusedArtifactRecord>>,
    /// What the run started from, stamped by the lab after the provider finishes.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub fixture: Option<ManifestFixture>,
    /// The darkmux that ran it: version, commit and whether it was a release
    /// build (run manifest 1.1). Absent on a run from before 5.4.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub darkmux: Option<darkmux_types::BuildInfo>,
    /// The OS name at the run (run manifest 1.2). A later submit reads this
    /// instead of guessing from the machine's install time, which a rolling
    /// release does not have. Absent on a run from before it was recorded.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// The context window of the model the run dispatched, from the profile
    /// it loaded, including a `--profiles-file` (run manifest 1.2).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u32>,
    /// Prompt tokens counted for `replyRoom`: one per two UTF-8 bytes of the
    /// system prompt and the message, plus the chat-template overhead (run
    /// manifest 1.2). The endpoint's own count stays on the trajectory.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_counted: Option<u32>,
    /// (run manifest 1.3, #3397) Which machine served each model of the
    /// run's profile, taken from the registry as it was loaded when the run
    /// started, so editing an endpoint later never rewrites an old run.
    /// `lab submit` reads it. Absent on a run from before it was recorded.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub model_hardware: Option<Vec<ModelHardware>>,
    /// (run manifest 1.3, #3397) The model the endpoint said answered, read
    /// from the run's own replies once it ends ([`served_model_in`]): one
    /// name, or absent when the replies named none or more than one.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    /// (run manifest 1.3, #3397) The `reasoning_effort` the run's dispatch
    /// sent, byte for byte, as its hosted call reported it. Absent when it
    /// sent none, which is every dispatch with tools: the container's runtime
    /// never sends one.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// (run manifest 1.4, #3112) Where the run's isolated work ran: the
    /// sandbox, the tests' placement, and a pinned image that was not used.
    /// A measured variable (the lab loop: one variable at a time), so a
    /// Seatbelt run is never read as a Docker one. Absent on a run from
    /// before it was recorded.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub isolation: Option<RunIsolation>,
    /// A key this type does not name (an older run's camelCase spelling, a newer
    /// darkmux's field), kept and re-serialized flat.
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// The image a Docker run's tests use when the workload pins none: the
/// darkmux runtime image (recorded by name; the run's own log names the tag).
pub const RUNTIME_IMAGE_TESTS: &str = "darkmux-runtime";

/// (run manifest 1.4, #3112) Where a run's isolated work ran.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunIsolation {
    /// The `runtime.sandbox` in effect (`docker` or `seatbelt`); absent when
    /// the setting was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Where model-written tests ran: `docker:<image>`, `seatbelt` (this
    /// machine's own toolchain, sandboxed), or `host` (`runtime.tests_on_host`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<String>,
    /// The workload's pinned image when it was not used (a Seatbelt sandbox,
    /// or the host, has no images).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_not_used: Option<String>,
    /// (run manifest 1.5, #3831) The runtimes darkmux supplied this run from
    /// the workload's `runtimes`, each by name with its exact version
    /// (`{"node": "24.22.3"}`): the builds first on PATH in its sandbox on the
    /// host, and for its tests there or on the host. Absent under Docker,
    /// where the image supplies the runtimes, and for a workload that
    /// declares none.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub runtimes: std::collections::BTreeMap<String, String>,
    /// (run manifest 1.5, #3832) Under Docker, each runtime the workload
    /// declares as measured in the image the run's work ran in (`node
    /// --version` there, at `lab run`'s preflight), by name with its exact
    /// version. Kept apart from `runtimes` (darkmux's own builds): a Docker
    /// run with `runtime.tests_on_host` uses both, the image's for the model's
    /// work and darkmux's for its tests. Absent for any other sandbox and
    /// for a workload that declares none; never a declaration.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub image_runtimes: std::collections::BTreeMap<String, String>,
    /// (#3831 review) A key this type does not name (a newer darkmux's
    /// field), kept and re-serialized flat, as [`RunManifest::extras`] is, so
    /// an older darkmux rewriting the manifest never drops it.
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// (#3397) How darkmux knew which machine served a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HardwareFrom {
    /// A managed (LM Studio) model: always the submitting machine.
    Managed,
    /// An endpoint on a host the built-in provider registry lists: always
    /// `unknown`, served by `provider`.
    Provider,
    /// Any other endpoint: its own `hardware`, or none when it declared none.
    Endpoint,
}

/// (#3397) One model of a run's profile and the machine that served it, as
/// the profile registry said when the run started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelHardware {
    /// The profile model's id.
    pub model: String,
    /// The profile model's explicit `identifier`, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    pub from: HardwareFrom,
    /// `None` only for an endpoint that declared no `hardware`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<darkmux_types::Hardware>,
    /// The provider's name, for [`HardwareFrom::Provider`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The `endpoints` id the model named, for a message (never shared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

/// Every item a dispatched model name could be. The wire name says which
/// kind: `darkmux:<id>` is a managed model (darkmux's namespace in LM
/// Studio), a bare name an endpoint's. The items of that kind that `names`
/// the id are taken; with none, every item naming the id without the
/// namespace. Several can come back (a profile may list one id twice):
/// the caller decides from what they say, never from their order.
pub fn by_wire_name<'a, T>(
    items: &'a [T],
    dispatched: &str,
    names: impl Fn(&T, &str) -> bool,
    managed: impl Fn(&T) -> bool,
) -> Vec<&'a T> {
    let (id, wire_managed) = match dispatched.strip_prefix("darkmux:") {
        Some(id) => (id, true),
        None => (dispatched, false),
    };
    let named: Vec<&T> = items.iter().filter(|t| names(t, id)).collect();
    let of_kind: Vec<&T> = named.iter().copied().filter(|t| managed(t) == wire_managed).collect();
    if of_kind.is_empty() { named } else { of_kind }
}

/// The snapshot entries a dispatched model name could be ([`by_wire_name`]).
/// A managed Flint server answers to `flint` whatever its model's id (rec
/// has no `--name`), so that name also names every managed entry: the
/// snapshot does not record which managed engine an entry ran on, and
/// every managed entry is this machine's, so reading them together never
/// changes the answer. An endpoint's model with the literal id `flint` is
/// still taken first, by the wire name's kind.
pub fn snapshot_matches<'a>(snapshot: &'a [ModelHardware], dispatched: &str) -> Vec<&'a ModelHardware> {
    let managed = |e: &ModelHardware| e.from == HardwareFrom::Managed;
    let names = |e: &ModelHardware, id: &str| {
        e.model == id
            || e.identifier.as_deref() == Some(id)
            || (id == darkmux_profiles::engine::flint::SERVED_NAME && managed(e))
    };
    by_wire_name(snapshot, dispatched, names, managed)
}

/// (#3397) The model a run's replies say answered, from its trajectory's
/// `model.completed` events (`reported_model`): the one name they agree on,
/// `None` when they named none, or more than one. A compactor's calls are
/// their own events (`compaction.call`) and never count: the compactor is
/// not the model being measured.
pub fn served_model_in(trajectory: &str) -> Option<String> {
    use darkmux_trajectory::event::{parse_line, TrajectoryEvent};
    let names: std::collections::BTreeSet<String> = trajectory
        .lines()
        .filter_map(parse_line)
        .filter_map(|e| match e {
            TrajectoryEvent::ModelCompleted(c) => c.reported_model.filter(|m| !m.trim().is_empty()),
            _ => None,
        })
        .collect();
    match names.len() {
        1 => names.into_iter().next(),
        _ => None,
    }
}

/// (#3397) The snapshot for a run on `profile`: one entry per model whose
/// endpoint darkmux can use, in the profile's order. Read through the one
/// classification, [`darkmux_types::ModelEndpoint::hardware_basis`].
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

/// A run's verify result. A run from before the object form wrote a bare
/// string, and a hand edit can leave anything, so a reading never fails on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ManifestVerify {
    Report(Box<ManifestVerifyReport>),
    /// The pre-object spelling: one word.
    Legacy(String),
    /// A shape no darkmux version wrote.
    Unrecognized(Value),
}

/// The `{passed, details}` verify object, plus the work gate's evidence once it has run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestVerifyReport {
    /// Missing or not a boolean reads as FAILED, never passed (#2833): a verdict that cannot
    /// be read is not one.
    #[serde(default, deserialize_with = "failed_unless_true")]
    pub passed: bool,
    #[serde(default, deserialize_with = "text_or_empty")]
    pub details: String,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub work_gate: Option<WorkGate>,
    /// (#3353) The grader's verdict and one row per check, when the workload
    /// declares `verify.grade`.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub grade: Option<GradeRecord>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// What the grader (`crate::lab::grade`) recorded: the verdict, and each check
/// with the prompt sentences it grades and the evidence it saw.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct GradeRecord {
    pub passed: bool,
    pub checks: Vec<GradeCheck>,
    /// Passing tests in the grader's own run of the suite, when it was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_passed: Option<u64>,
    /// The verdict before grading (the verify command and the work gate),
    /// kept so grading the same run again ANDs with it, not with itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ungraded_passed: Option<bool>,
    /// Why the ungraded verdict failed, when it did, kept for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ungraded_details: Option<String>,
    /// (#3386) Each criterion the workload declares (`verify.grade.criteria`),
    /// met or missed, in its order; none when it declares none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Vec<CriterionResult>>,
    /// (#3832) Where the grader's suite was placed, in `isolation.tests`'s
    /// words (`seatbelt`, `host`, `docker:<image>`): the run's own placement
    /// for a grade in the run, the settings' at the time for a regrade
    /// (`lab grade --record`). `lab submit` refuses a run whose grade ran
    /// elsewhere than its tests. Absent on a grade from before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_in: Option<String>,
    /// A key this type does not name (a newer darkmux's field), kept.
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// (#3386) One criterion, met or missed: what `lab submit` shares as the run's
/// `criteria` (bundle format 6).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CriterionResult {
    pub id: String,
    pub passed: bool,
}

/// One grader check.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct GradeCheck {
    pub id: String,
    pub passed: bool,
    pub evidence: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<String>,
    /// A key this type does not name (a newer darkmux's field), kept.
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// What the write-the-tests work gate recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkGate {
    /// The gate could not be applied and failed the run closed.
    Forced { forced_failure_reason: String },
    Evidence(Box<WorkGateEvidence>),
}

/// The gate's measurements. The gate writes every key, `null` for one it could not read;
/// each field is `Some(None)` for such a `null` and `None` for a key that is not there.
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
    /// Whether the verify command itself exited 0, kept apart from the gated `passed`.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub command_passed: Option<Option<bool>>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// What a run started from.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ManifestFixture {
    /// The canonical source directory; `null` for a self-contained workload with none.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub source_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub baseline_hash: Option<Option<String>>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// One runtime artifact the run refused to copy, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefusedArtifactRecord {
    pub file: String,
    pub reason: String,
}

impl RunManifest {
    /// Read `<run_dir>/manifest.json`.
    pub fn read(run_dir: &Path) -> Result<Self> {
        let path = run_dir.join(MANIFEST_FILE);
        let raw = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
    }

    /// [`Self::read`], except that a run with no manifest reads as an empty one (a corrupt
    /// manifest is still an error).
    pub fn read_or_default(run_dir: &Path) -> Result<Self> {
        if run_dir.join(MANIFEST_FILE).exists() {
            Self::read(run_dir)
        } else {
            Ok(Self::default())
        }
    }

    /// [`Self::read`] for a reader that treats a missing or unreadable manifest as none.
    pub fn read_lenient(run_dir: &Path) -> Option<Self> {
        Self::read(run_dir).ok()
    }

    /// Write `<run_dir>/manifest.json`, pretty-printed.
    pub fn write(&self, run_dir: &Path) -> Result<()> {
        let path = run_dir.join(MANIFEST_FILE);
        fs::write(&path, serde_json::to_string_pretty(self)?).with_context(|| format!("writing {}", path.display()))
    }

    /// Raise `schema_version` to at least `to`, never lower it: an enricher mints its
    /// own version for the field it adds, after a provider may have written a higher one.
    pub fn raise_schema_version(&mut self, to: u64) {
        self.schema_version = Some(self.schema_version.unwrap_or(0).max(to));
    }

    /// The verify report, when the run recorded one.
    pub fn verify_report(&self) -> Option<&ManifestVerifyReport> {
        match self.verify.as_ref()?.as_ref()? {
            ManifestVerify::Report(r) => Some(r.as_ref()),
            _ => None,
        }
    }

    /// Whether the run's verify command passed: `None` for "not checked" (null or
    /// absent), and for a legacy or unrecognized shape that names no verdict.
    pub fn verify_passed(&self) -> Option<bool> {
        self.verify_report().map(|r| r.passed)
    }

    /// The content hash the run's sandbox had at the end, when one was recorded.
    pub fn final_hash_value(&self) -> Option<&str> {
        self.final_hash.as_ref()?.as_deref()
    }

    /// The content hash of the fixture the run started from, when one was recorded.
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

    /// Every spelling the run store holds: the current object form, the older camelCase one
    /// (kept whole in `extras`), a `verify` that is `null`, absent or a bare word, the work
    /// gate's two shapes, a fixture with no source, a refusal list, and a key a newer darkmux
    /// wrote.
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

    /// `null` and absent are different statements: an old run that never recorded `verify` must
    /// not read as one the workload declared none for.
    #[test]
    fn a_verify_that_is_absent_stays_absent_and_one_that_is_null_stays_null() {
        assert_eq!(round_trips(json!({"ok": true})).verify, None);
        assert_eq!(round_trips(json!({"ok": true, "verify": null})).verify, Some(None));
        assert_eq!(round_trips(json!({"final_hash": null})).final_hash, Some(None));
    }

    /// (#3035, contract 7) Leniency is per FIELD: a wrong-typed key costs that key, never the
    /// manifest, and never a verdict a sibling key states plainly.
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

    /// A partial `work_gate` or `fixture` rewrites as the keys it had, and a float keeps the
    /// digits it was written with.
    #[test]
    fn a_partial_gate_and_a_float_rewrite_as_they_were() {
        round_trips(json!({"verify": {"passed": true, "details": "d", "work_gate": {"tests_total": 3, "command_passed": true}},
            "fixture": {"baseline_hash": "h"}}));
        round_trips(json!({"verify": {"passed": true, "details": "d", "work_gate": {"coverage_min_pct": 85.3,
            "coverage_pct": 91.25}}}));
    }

    /// A verdict that cannot be read is a failure, never a pass (#2833).
    #[test]
    fn a_verify_with_no_passed_key_reads_as_failed() {
        let m: RunManifest = serde_json::from_value(json!({"verify": {"details": "no passed key at all"}})).unwrap();
        assert_eq!(m.verify_passed(), Some(false));
        let m: RunManifest = serde_json::from_value(json!({"verify": {"passed": "yes", "details": 4}})).unwrap();
        assert_eq!(m.verify_passed(), Some(false));
    }

    /// (#3397) The snapshot names each model's machine as the registry
    /// says: managed is the submitting machine, a listed host its provider's,
    /// any other endpoint its own declaration or none. An unusable endpoint
    /// is left out, and the snapshot round-trips through the manifest.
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

    /// (#3397) The served model is the one name the replies agree on: none
    /// named, or two different, is none; a compactor's call never counts.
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

    /// (#3831 review) A key of `isolation` this darkmux does not name (a newer
    /// one's field) survives a read and a write, as the manifest's own do.
    #[test]
    fn an_unknown_isolation_key_survives_a_rewrite() {
        let written = json!({"run_id": "r", "isolation": {"sandbox": "seatbelt", "runtimes": {"node": "24.22.3"}, "later": {"x": 1}}});
        let read: RunManifest = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap()["isolation"], written["isolation"]);
    }

    /// (run manifest 1.4, #3112 review) The isolation block round-trips,
    /// and a manifest without it reads as `None` (a run from before it).
    #[test]
    fn the_isolation_block_round_trips() {
        let m = RunManifest {
            isolation: Some(RunIsolation { extras: Default::default(), runtimes: Default::default(), image_runtimes: Default::default(), sandbox: Some("seatbelt".into()), tests: Some("seatbelt".into()), image_not_used: Some("node:22".into()) }),
            ..RunManifest::default()
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["isolation"], json!({"sandbox": "seatbelt", "tests": "seatbelt", "image_not_used": "node:22"}));
        assert_eq!(serde_json::from_value::<RunManifest>(v).unwrap(), m);
        assert_eq!(serde_json::from_value::<RunManifest>(json!({"run_id": "r"})).unwrap().isolation, None);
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

    /// Operator-run evidence, not CI: `DARKMUX_ROUNDTRIP_LAB=~/.darkmux/lab cargo nextest run -p
    /// darkmux-lab --run-ignored only real_run_manifests` reads every `manifest.json` in a real
    /// run store and checks it writes back the JSON it was read from.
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
