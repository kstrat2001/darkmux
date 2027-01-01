//! What a bundle leaves out: this machine's other runs of the same setup and eval content, counted before anything
//! is sent. Why: #3395.

use super::{fixture_field, ran, refusal_of, sha256, Input, Stats};
use crate::lab::ending::{EndRecord, Ending};
use crate::lab::lifecycle::{self, LifecycleStatus};
use crate::lab::manifest::{snapshot_matches, HardwareFrom, ModelHardware};
use crate::lab::ran_with::RunHardware;
use anyhow::{Context, Result};
use darkmux_types::ManagedBackend;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(super) const UNSHARED: &str = "unshared";
/// In a run's folder, once a site took it.
const SHARED_FILE: &str = "shared.json";
const MAX_LISTED: usize = 200;

/// Where this machine's runs are, and the site the bundle is for.
#[derive(Debug, Clone)]
pub struct Ledger {
    pub runs_dir: PathBuf,
    /// As [`super::upload::Origin`] writes it.
    pub site: String,
}

/// What the site tells setups apart by, as far as a run recorded it. No run records its model's quantization.
#[derive(Debug, Clone, PartialEq)]
struct Setup {
    workload: Option<String>,
    profile: Option<String>,
    content: [Option<String>; 2],
    eval_inputs: Option<Value>,
    model: Option<String>,
    n_ctx: Option<u64>,
    reply_cap: Option<u64>,
    effort: Option<String>,
    /// Who served the model: an engine darkmux manages, a provider or an endpoint.
    served: Option<Vec<String>>,
    engine: Option<ManagedBackend>,
    /// The inner `None` is a server darkmux did not start.
    engine_args: Option<Option<Vec<String>>>,
    machine: Option<RunHardware>,
    sandbox: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Passed,
    Failed,
    Refused,
}

impl Outcome {
    fn word(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Refused => "refused",
        }
    }
}

struct Left {
    setup: Setup,
    outcome: Outcome,
    key: String,
    started: Option<u64>,
    /// It ended before darkmux wrote what it ran.
    bare: bool,
}

/// An unrecorded value is no difference: the count may hold a run too many, never leave one out unsaid.
fn alike<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
    a.is_none() || b.is_none() || a == b
}

/// A managed entry is named with its model: Flint answers to one name whatever it serves. Why: #3453.
fn served_by(manifest: &Value, dispatched: &str) -> Option<Vec<String>> {
    let managed = |model: &str| format!("managed {model}");
    let Some(snapshot) = manifest.get("model_hardware").and_then(|v| serde_json::from_value::<Vec<ModelHardware>>(v.clone()).ok()) else {
        return dispatched.strip_prefix("darkmux:").map(|model| vec![managed(model)]);
    };
    let of = |e: &ModelHardware| match e.from {
        HardwareFrom::Managed => managed(&e.model),
        HardwareFrom::Provider => format!("provider {}", e.provider.as_deref().unwrap_or_default()),
        HardwareFrom::Endpoint => format!("endpoint {}", e.endpoint.as_deref().unwrap_or_default()),
    };
    let named: BTreeSet<String> = snapshot_matches(&snapshot, dispatched).into_iter().map(of).collect();
    (!named.is_empty()).then(|| named.into_iter().collect())
}

impl Setup {
    /// `dispatched` keeps its namespace, which says who served it.
    fn of(manifest: &Value, dispatched: Option<&str>) -> Self {
        let text = |k: &str| manifest.get(k).and_then(Value::as_str).map(str::to_string);
        let ran = ran::recorded_ran_with(manifest);
        let request = ran.as_ref().and_then(|r| r.request.as_ref());
        Setup {
            workload: text("workload"),
            profile: text("profile"),
            content: ["workload_sha256", "baseline_hash"].map(|k| fixture_field(manifest, k)),
            eval_inputs: manifest.pointer("/fixture/eval_inputs").cloned(),
            model: super::model_id_from(dispatched),
            n_ctx: super::recorded_n_ctx(manifest, &mut Vec::new()),
            reply_cap: request.and_then(|r| r.max_tokens).or_else(|| manifest.get("max_completion_tokens")?.as_u64()),
            effort: request.and_then(|r| r.reasoning_effort.clone()).or_else(|| text("effort")),
            served: served_by(manifest, dispatched.unwrap_or_default()),
            engine: ran.as_ref().and_then(|r| r.engine),
            engine_args: ran.as_ref().map(|r| r.engine_args.clone()),
            machine: ran::recorded_hardware(manifest),
            sandbox: manifest.pointer("/isolation/sandbox").and_then(Value::as_str).map(str::to_string),
        }
    }

    fn same_content(&self, other: &Setup) -> bool {
        self.content == other.content && alike(&self.eval_inputs, &other.eval_inputs)
    }

    fn holds(&self, other: &Setup) -> bool {
        let by_name = self.workload == other.workload && self.profile == other.profile;
        match &other.model {
            // It never reached a model, so its profile is what names one.
            None => by_name,
            model => {
                alike(&self.model, model)
                    && alike(&self.n_ctx, &other.n_ctx)
                    && alike(&self.reply_cap, &other.reply_cap)
                    && alike(&self.effort, &other.effort)
                    && self.same_place(other)
            }
        }
    }

    fn same_place(&self, other: &Setup) -> bool {
        alike(&self.served, &other.served)
            && alike(&self.engine, &other.engine)
            && alike(&self.engine_args, &other.engine_args)
            && alike(&self.machine, &other.machine)
            && alike(&self.sandbox, &other.sandbox)
    }
}

struct Group {
    setup: Setup,
    first: String,
    keys: Vec<String>,
    since: Option<u64>,
    left: Vec<(String, Outcome)>,
}

impl Group {
    fn count(&self, of: Outcome) -> usize {
        self.left.iter().filter(|(_, o)| *o == of).count()
    }

    fn takes(&self, run: &Left) -> bool {
        // A run from before the first one of this content was of another version of the eval.
        let in_time = !run.bare || run.started >= self.since;
        in_time && (run.bare || self.setup.same_content(&run.setup)) && self.setup.holds(&run.setup)
    }

    fn json(&self) -> Value {
        let mut out = Map::new();
        out.insert("runs".into(), json!(self.keys));
        for o in [Outcome::Passed, Outcome::Failed, Outcome::Refused] {
            out.insert(o.word().into(), json!(self.count(o)));
        }
        let listed = self.left.iter().take(MAX_LISTED).map(|(key, o)| json!({ "key": key, "outcome": o.word() }));
        out.insert("listed".into(), listed.collect());
        Value::Object(out)
    }

    fn note(&self) -> String {
        let these = format!("{} ({} in this bundle)", self.first, self.keys.len());
        if self.left.is_empty() {
            return format!("{these}: no other run of this setup and eval on this machine is left unshared");
        }
        format!(
            "{these}: this machine has {} more of this setup and eval that you did not share: {} passed, {} failed, {} \
             that cannot be shared (a run shared before darkmux kept a record of that counts here too)",
            self.left.len(),
            self.count(Outcome::Passed),
            self.count(Outcome::Failed),
            self.count(Outcome::Refused)
        )
    }
}

/// The bundle's `unshared`, and what to tell the user first. `Null` when this machine's runs cannot be read.
pub(super) fn count(ledger: &Ledger, flows_dir: &Path, inputs: &[Input]) -> (Value, Vec<String>) {
    let dirs = match run_dirs(&ledger.runs_dir) {
        Ok(dirs) => dirs,
        Err(e) => return (Value::Null, vec![format!("the runs you did not share could not be counted: {e:#}")]),
    };
    let mut groups = groups_of(inputs);
    let sent: BTreeSet<&str> = inputs.iter().map(|i| i.run_id.as_str()).collect();
    let others = dirs.iter().filter(|d| !sent.contains(name_of(d).as_str()) && !is_shared(d, &ledger.site));
    let mut left: Vec<Left> = others.filter_map(|d| read_left(d, flows_dir, &groups)).collect();
    for g in &mut groups {
        let of_content = left.iter().filter(|l| !l.bare && g.setup.same_content(&l.setup)).filter_map(|l| l.started);
        g.since = of_content.chain(g.since).min();
    }
    for run in left.drain(..) {
        if let Some(g) = groups.iter_mut().find(|g| g.takes(&run)) {
            g.left.push((run.key, run.outcome));
        }
    }
    let notes = groups.iter().map(Group::note).collect();
    (json!({ "reportedBy": "submitter", "setups": groups.iter().map(Group::json).collect::<Vec<_>>() }), notes)
}

/// An older format has no place for the count, so there it is for the submitter to read only.
pub(super) fn add(bundle: &mut Value, (left_out, counted): (Value, Vec<String>)) -> Vec<String> {
    if bundle["formatVersion"] != ran::RAN_SINCE {
        return counted.into_iter().map(|n| format!("{n}; the bundle does not say so")).collect();
    }
    bundle[UNSHARED] = left_out;
    counted
}

fn groups_of(inputs: &[Input]) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for input in inputs {
        let setup = Setup::of(&input.manifest, input.stats.get("model").and_then(Value::as_str));
        let key = sha256::hex(input.run_id.as_bytes());
        match groups.iter_mut().find(|g| g.setup.same_content(&setup) && g.setup.holds(&setup)) {
            Some(g) => {
                g.keys.push(key);
                g.since = g.since.min(input.started());
            }
            None => groups.push(Group { first: input.run_id.clone(), keys: vec![key], since: input.started(), left: Vec::new(), setup }),
        }
    }
    groups
}

fn run_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| Some(e.ok()?.path())).filter(|p| p.is_dir()).collect();
    dirs.sort();
    Ok(dirs)
}

fn name_of(dir: &Path) -> String {
    dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `None` for a folder that is no ended run of a bundle's eval. The numbers, which are slow, are read for those only.
fn read_left(dir: &Path, flows_dir: &Path, groups: &[Group]) -> Option<Left> {
    let life = lifecycle::read(dir);
    if life.as_ref().is_some_and(|l| l.status == LifecycleStatus::Running) {
        return None;
    }
    let key = sha256::hex(name_of(dir).as_bytes());
    let Ok(text) = std::fs::read_to_string(dir.join(crate::lab::manifest::MANIFEST_FILE)) else {
        let life = life?;
        let setup = Setup::of(&json!({ "workload": life.workload, "profile": life.profile }), None);
        return Some(Left { setup, outcome: Outcome::Refused, key, started: Some(life.started_at_ms), bare: true });
    };
    let manifest: Value = serde_json::from_str(&text).ok()?;
    let of_a_group = groups.iter().any(|g| g.setup.same_content(&Setup::of(&manifest, None)));
    // A changed loop is another setup, which no bundle can hold.
    if !of_a_group || super::loop_changed(&manifest).is_some() {
        return None;
    }
    let stats = super::stats_of(dir, flows_dir).ok();
    Some(ended_left(dir, &manifest, stats, key))
}

fn ended_left(dir: &Path, manifest: &Value, stats: Option<Stats>, key: String) -> Left {
    let stats = stats.map(|s| s.value).unwrap_or_default();
    let started = stats.get("started_at_unix_ms").and_then(Value::as_u64);
    let ending = Ending::of(&EndRecord::read(dir, manifest, stats.get("result").and_then(Value::as_str)));
    let passed = ending == Ending::Finished && super::passed_from(manifest);
    let outcome = match (refusal_of(&ending, manifest, &stats), passed) {
        (Some(_), _) => Outcome::Refused,
        (None, true) => Outcome::Passed,
        (None, false) => Outcome::Failed,
    };
    let setup = Setup::of(manifest, stats.get("model").and_then(Value::as_str));
    Left { setup, outcome, key, started, bare: false }
}

fn is_shared(dir: &Path, site: &str) -> bool {
    std::fs::read(dir.join(SHARED_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["sites"].get(site).is_some())
}

/// Written beside each run a site took, so a later submit does not count it as left out. One message per run that
/// could not be marked.
pub fn mark_shared(runs: &[String], site: &str, at_ms: u64) -> Vec<String> {
    let mark = |run: &String| {
        let dir = crate::lab::inspect::resolve_run_dir(run);
        mark_one(&dir, site, at_ms).err().map(|e| format!("{run}: shared, but not marked as shared: {e:#}"))
    };
    runs.iter().filter_map(mark).collect()
}

fn mark_one(dir: &Path, site: &str, at_ms: u64) -> Result<()> {
    let path = dir.join(SHARED_FILE);
    let held = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let mut doc = held.filter(Value::is_object).unwrap_or_else(|| json!({ "schema_version": "1.0", "sites": {} }));
    if !doc["sites"].is_object() {
        doc["sites"] = json!({});
    }
    doc["sites"][site] = json!(super::iso_utc(at_ms));
    std::fs::write(&path, format!("{doc:#}\n")).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
#[path = "unshared_tests.rs"]
mod tests;
