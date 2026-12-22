//! (#3832, bundle format 8) A run's `isolation` as `lab submit` shares it.
//! Its shape is in `docs/guide/lab.html`; what each key may claim is in #3860.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const ISOLATION_SINCE: u64 = 8;
pub const FROM_DARKMUX: &str = "darkmux";
pub const FROM_IMAGE: &str = "image";
pub const TESTS_ON_HOST: &str = "host";
pub const USED_BY_MODEL: &str = "model";
pub const USED_BY_TESTS: &str = "tests";
fn docker() -> &'static str {
    darkmux_sandbox::setting_value(darkmux_sandbox::BackendKind::Docker)
}

fn docker_image(tests: &str) -> Option<&str> {
    tests.strip_prefix(docker())?.strip_prefix(':')
}
pub(super) const MAX_IMAGE: usize = 200;
const RAN_IN_SINCE: u64 = 11;

fn sandbox_tokens() -> &'static [&'static str] {
    <darkmux_types::config::SandboxKind as darkmux_types::config_enum::ConfigEnum>::TOKENS
}

pub fn isolation_from(manifest: &Value, workload: Option<&Value>, why: &mut Vec<String>) -> Value {
    let Some(iso) = manifest.get("isolation").filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let sandbox = sandbox_of(iso.get("sandbox").and_then(Value::as_str));
    let tests = tests_of(iso.get("tests").and_then(Value::as_str));
    let docker = sandbox == Some(docker());
    let tested = tests.filter(|_| !tests_never_started(iso));
    json!({
        "sandbox": sandbox,
        "tests": tests,
        "image": if docker { image_of(iso, workload, why) } else { None },
        "runtimes": runtimes_of(iso, sandbox, tested, why),
    })
}

/// Absent on an older run, whose tests are taken to have run where it placed them. Why: #3861.
fn tests_never_started(iso: &Value) -> bool {
    iso.get("tests_never_started").and_then(Value::as_bool) == Some(true)
}

fn sandbox_of(value: Option<&str>) -> Option<&'static str> {
    sandbox_tokens().iter().copied().find(|t| Some(*t) == value)
}

fn tests_of(value: Option<&str>) -> Option<&'static str> {
    let place = value.map(|t| {
        if docker_image(t).is_some() {
            docker()
        } else {
            t
        }
    });
    match place {
        Some(TESTS_ON_HOST) => Some(TESTS_ON_HOST),
        other => sandbox_of(other),
    }
}

/// The image the tests ran in, else the workload's pinned one, else darkmux's runtime image. Why: #3860.
fn image_of(iso: &Value, workload: Option<&Value>, why: &mut Vec<String>) -> Option<String> {
    let tested = iso
        .get("tests")
        .and_then(Value::as_str)
        .and_then(docker_image);
    let pinned = workload
        .and_then(|w| w.pointer("/workload/image"))
        .and_then(Value::as_str);
    let image = tested
        .or(pinned)
        .unwrap_or(crate::lab::manifest::RUNTIME_IMAGE_TESTS);
    super::stack_string("isolation.image", Some(image.to_string()), MAX_IMAGE, why)
}

fn used_by(from: &str, sandbox: Option<&str>, tests: Option<&str>) -> Vec<&'static str> {
    let served = |place: Option<&str>| match from {
        FROM_DARKMUX => place.is_some_and(|p| p != docker()),
        _ => place == Some(docker()),
    };
    let mut parts = Vec::new();
    if served(sandbox) {
        parts.push(USED_BY_MODEL);
    }
    if served(tests) {
        parts.push(USED_BY_TESTS);
    }
    parts
}

/// An empty list means none recorded, never none used: an image's undeclared runtimes and the host's own tools are
/// not recorded. Why: #3860, #3861.
fn runtimes_of(iso: &Value, sandbox: Option<&str>, tests: Option<&str>, why: &mut Vec<String>) -> Vec<Value> {
    let mut out = Vec::new();
    for (key, from) in [("runtimes", FROM_DARKMUX), ("image_runtimes", FROM_IMAGE)] {
        let parts = used_by(from, sandbox, tests);
        let recorded = iso
            .get(key)
            .and_then(Value::as_object)
            .filter(|_| !parts.is_empty());
        out.extend(
            recorded
                .into_iter()
                .flatten()
                .filter_map(|(name, v)| Some(entry(name, v.as_str()?, from, &parts))),
        );
    }
    out.extend(default_runtimes_of(iso, &used_by(FROM_DARKMUX, sandbox, tests), why));
    out
}

#[derive(Default)]
struct Got<'a> {
    versions: BTreeSet<&'a str>,
    parts: Vec<&'static str>,
}

/// Each names only the parts that got it. Why: #3861.
fn default_runtimes_of(iso: &Value, served: &[&'static str], why: &mut Vec<String>) -> Vec<Value> {
    let mut found: BTreeMap<&str, Got> = BTreeMap::new();
    for &part in served {
        let builds = iso.get("default_runtimes").and_then(|d| d.get(part)).and_then(Value::as_object);
        for (name, versions) in builds.into_iter().flatten() {
            let got = found.entry(name).or_default();
            got.versions.extend(versions.as_array().into_iter().flatten().filter_map(Value::as_str));
            got.parts.push(part);
        }
    }
    found.iter().filter_map(|(name, got)| one_build(name, got, why)).collect()
}

/// The site takes one build of a runtime from one source, so a run that got two names neither. Why: #3861.
fn one_build(name: &str, got: &Got, why: &mut Vec<String>) -> Option<Value> {
    let versions: Vec<&str> = got.versions.iter().copied().collect();
    match versions[..] {
        [] => None,
        [version] => Some(entry(name, version, FROM_DARKMUX, &got.parts)),
        _ => {
            why.push(format!(
                "isolation.runtimes leaves out {name}: the run got more than one build of it ({}), and a bundle names one",
                versions.join(", ")
            ));
            None
        }
    }
}

fn entry(name: &str, version: &str, from: &str, used_by: &[&str]) -> Value {
    json!({
        "name": name,
        "version": version,
        "series": darkmux_crew::managed_toolchain::declared::series_of(name, version),
        "from": from,
        "used_by": used_by,
    })
}

/// A grade that names no placement claims nothing, unless the manifest's schema says one was recorded and since
/// dropped. Why: #3832.
pub fn regrade_moved(manifest: &Value) -> Option<String> {
    manifest
        .pointer("/verify/grade")
        .filter(|g| g.is_object())?;
    let graded = manifest
        .pointer("/verify/grade/ran_in")
        .and_then(Value::as_str);
    let ran = manifest.pointer("/isolation/tests").and_then(Value::as_str);
    let schema = manifest
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    match (graded, ran) {
        (Some(graded), Some(ran)) if graded != ran => Some(moved(graded, ran)),
        (Some(graded), None) => Some(format!(
            "its recorded grade ran its suite in `{graded}`, but the run recorded no placement for its tests (a run \
             from before darkmux recorded one), so no grade can be shown to be where it ran"
        )),
        (None, Some(ran)) if schema >= RAN_IN_SINCE => Some(dropped(schema, ran)),
        _ => None,
    }
}

fn moved(graded: &str, ran: &str) -> String {
    format!(
        "its recorded grade ran its suite in `{graded}`, not where its tests ran (`{ran}`), so that verdict is not \
         this run's; grade it again where it ran (`darkmux lab grade <run> --record`, with `runtime.sandbox` and \
         `runtime.tests_on_host` as they were for the run), then submit it"
    )
}

fn dropped(schema: u64, ran: &str) -> String {
    format!(
        "its grade does not say where its suite ran, though the run is at coding-task schema {schema}, which a \
         darkmux that records it wrote: an older darkmux regraded it with --record and dropped that. Grade it again \
         with this darkmux where its tests ran (`{ran}`): `darkmux lab grade <run> --record`, then submit it"
    )
}

const KEYS: [&str; 4] = ["sandbox", "tests", "image", "runtimes"];
const RUNTIME_KEYS: [&str; 5] = ["name", "version", "series", "from", "used_by"];
pub(super) const MAX_RUNTIMES: usize = 8;

struct RuntimeForms {
    name: regex::Regex,
    series: regex::Regex,
}

impl RuntimeForms {
    fn new() -> Self {
        let re = |p: &str| regex::Regex::new(p).expect("valid pattern");
        RuntimeForms {
            name: re(r"^[a-z][a-z0-9_-]{0,19}$"),
            series: re(r"^[0-9]{1,4}(?:\.[0-9]{1,4})?$"),
        }
    }
}

impl super::Refusals {
    /// Every run carries the key in format 8; below 8 it is unknown to the site. Why: #3860.
    pub(super) fn isolation(&mut self, i: usize, run: &Value, version: u64, forms: &super::Forms) {
        let at = format!("runs[{i}].isolation");
        if version < ISOLATION_SINCE {
            if run.get("isolation").is_some() {
                self.errs
                    .push(format!("{at}: unknown key below format {ISOLATION_SINCE}"));
            }
            return;
        }
        match run.get("isolation") {
            None => self.errs.push(format!(
                "{at}: missing (use null when the run recorded none)"
            )),
            Some(Value::Null) => {}
            Some(Value::Object(o)) => self.isolation_block(&at, o, forms),
            Some(_) => self.errs.push(format!("{at}: expected an object or null")),
        }
    }

    fn isolation_block(&mut self, at: &str, o: &Map<String, Value>, forms: &super::Forms) {
        self.only_keys(at, o, &KEYS);
        let mut places: Vec<&str> = sandbox_tokens().to_vec();
        if let Some(v) = self.required(at, o, "sandbox") {
            self.one_of(v, &format!("{at}.sandbox"), &places);
        }
        places.push(TESTS_ON_HOST);
        if let Some(v) = self.required(at, o, "tests") {
            self.one_of(v, &format!("{at}.tests"), &places);
        }
        if let Some(v) = self.required(at, o, "image") {
            self.stack_text(
                v,
                &format!("{at}.image"),
                MAX_IMAGE,
                Some(&forms.stack_text),
                forms,
            );
        }
        match self.required(at, o, "runtimes") {
            Some(Value::Array(r)) => self.runtimes(&format!("{at}.runtimes"), r, forms),
            Some(_) => self.errs.push(format!("{at}.runtimes: expected a list")),
            None => {}
        }
    }

    fn runtimes(&mut self, at: &str, runtimes: &[Value], forms: &super::Forms) {
        if runtimes.len() > MAX_RUNTIMES {
            self.errs
                .push(format!("{at}: more than {MAX_RUNTIMES} runtimes"));
        }
        let rf = RuntimeForms::new();
        let mut seen = std::collections::BTreeSet::new();
        for (j, entry) in runtimes.iter().enumerate() {
            let here = format!("{at}[{j}]");
            match entry {
                Value::Object(e) => self.runtime(&here, e, &rf, forms),
                _ => self.errs.push(format!("{here}: expected an object")),
            }
            if !seen.insert((entry["name"].to_string(), entry["from"].to_string())) {
                self.errs.push(format!(
                    "{here}: the same runtime from the same source twice"
                ));
            }
        }
    }

    fn runtime(
        &mut self,
        at: &str,
        e: &Map<String, Value>,
        rf: &RuntimeForms,
        forms: &super::Forms,
    ) {
        self.only_keys(at, e, &RUNTIME_KEYS);
        if let Some(v) = self.required(at, e, "name") {
            if !v.as_str().is_some_and(|n| rf.name.is_match(n)) {
                self.errs.push(format!(
                    "{at}.name: not a runtime name the site takes (lowercase, at most 20)"
                ));
            }
        }
        if let Some(v) = self.required(at, e, "version") {
            self.text(
                v,
                &format!("{at}.version"),
                40,
                Some(&forms.semverish),
                false,
            );
        }
        if let Some(v) = self.required(at, e, "series") {
            self.text(v, &format!("{at}.series"), 9, Some(&rf.series), true);
        }
        if let Some(v) = self.required(at, e, "from") {
            if !matches!(v.as_str(), Some(FROM_DARKMUX | FROM_IMAGE)) {
                self.errs.push(format!(
                    "{at}.from: expected \"{FROM_DARKMUX}\" or \"{FROM_IMAGE}\""
                ));
            }
        }
        if let Some(v) = self.required(at, e, "used_by") {
            self.used_by(at, v);
        }
    }

    fn used_by(&mut self, at: &str, v: &Value) {
        let parts: Option<Vec<&str>> = v
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect());
        let allowed = [
            vec![USED_BY_MODEL],
            vec![USED_BY_TESTS],
            vec![USED_BY_MODEL, USED_BY_TESTS],
        ];
        if !parts.is_some_and(|p| allowed.contains(&p)) {
            self.errs.push(format!(
                "{at}.used_by: expected [\"{USED_BY_MODEL}\"], [\"{USED_BY_TESTS}\"] or [\"{USED_BY_MODEL}\", \"{USED_BY_TESTS}\"]"
            ));
        }
    }

    fn required<'a>(
        &mut self,
        at: &str,
        o: &'a Map<String, Value>,
        key: &str,
    ) -> Option<&'a Value> {
        let v = o.get(key);
        if v.is_none() {
            self.errs
                .push(format!("{at}.{key}: missing (use null when not recorded)"));
        }
        v
    }

    fn only_keys(&mut self, at: &str, o: &Map<String, Value>, keys: &[&str]) {
        for k in o.keys().filter(|k| !keys.contains(&k.as_str())) {
            self.errs.push(format!("{at}.{k}: unknown key"));
        }
    }

    fn one_of(&mut self, v: &Value, at: &str, values: &[&str]) {
        if !v.is_null() && !v.as_str().is_some_and(|s| values.contains(&s)) {
            let list = values
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ");
            self.errs
                .push(format!("{at}: expected null or one of {list}"));
        }
    }
}

#[cfg(test)]
#[path = "isolation_tests.rs"]
mod tests;
