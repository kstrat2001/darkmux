//! (#3832, bundle format 8) Where a run's isolated work ran, as `lab submit`
//! shares it: each run's `isolation`, so the evals site can keep a Seatbelt
//! run apart from a Docker one, and a run on Node 22 apart from one on 24.
//!
//! The shape, one per run (`null` when the run's manifest recorded no
//! `isolation`: a run before run manifest 1.4):
//!
//! ```json
//! "isolation": {
//!   "sandbox": "seatbelt",
//!   "tests": "seatbelt",
//!   "image": null,
//!   "runtimes": [
//!     { "name": "node", "version": "24.22.3", "series": "24", "from": "darkmux", "used_by": ["model", "tests"] }
//!   ]
//! }
//! ```
//!
//! A Docker run with `runtime.tests_on_host` names its image and lists two
//! entries for Node, `from: "image"` used by the model and `from: "darkmux"`
//! used by the tests: `docs/guide/lab.html` shows it whole.
//!
//! - `sandbox`: the `runtime.sandbox` the run's work ran in (`docker`,
//!   `seatbelt`, `landlock`), or null when it ran in none (a one-call
//!   dispatch) or the setting was refused.
//! - `tests`: where its own tests (and its grader's suite) ran: `docker`,
//!   `seatbelt`, `landlock`, or `host` (`runtime.tests_on_host`); null for a
//!   run with no tests of its own.
//! - `image`: under Docker only, the image the work ran in, as the eval pins
//!   it (its digest included when it pins one), or `darkmux-runtime` when it
//!   pins none; null for any other sandbox, which has no image.
//! - `runtimes`: a list, each entry one build of one runtime the run used.
//!   `version` is always exact and always measured or supplied, never a
//!   declaration: `from: "darkmux"` is darkmux's own pinned build, as the run
//!   recorded it (`isolation.runtimes`); `from: "image"` is what `<runtime>
//!   --version` printed in a Docker run's image at `lab run`'s preflight
//!   (`isolation.image_runtimes`). `series` is the line of releases the site
//!   keeps apart: Node's major (`24`), Python's major and minor (`3.13`); null
//!   for a runtime darkmux does not know a series for. `used_by` says which
//!   part of the run it served, in this order: `model` (the model's work in
//!   its sandbox) and `tests` (its tests and grader). Only a runtime the
//!   workload declares is recorded. Whatever else the run used is not: under
//!   Seatbelt or Landlock, darkmux's default managed Node, picked from the
//!   project's own files (#3861); under Docker, the image's undeclared
//!   runtimes; the host's own tools. So an empty list means none was
//!   recorded (that, or a run before run manifest 1.5), never that none was
//!   used.
//!
//! Nothing here comes from anything but the run's own manifest and the
//! workload document the bundle proves the run used (for a Docker run's
//! image name only). A workload's declaration is never shared as a version.

use serde_json::{json, Map, Value};

/// The bundle format that adds `isolation`.
pub(super) const ISOLATION_SINCE: u64 = 8;
/// A runtime darkmux supplied (its pinned build).
pub const FROM_DARKMUX: &str = "darkmux";
/// A runtime measured in a Docker run's image.
pub const FROM_IMAGE: &str = "image";
/// Tests run on the host itself (`runtime.tests_on_host`).
pub const TESTS_ON_HOST: &str = "host";
/// The part of a run that is the model's work in its sandbox.
pub const USED_BY_MODEL: &str = "model";
/// The part of a run that is its tests and grader.
pub const USED_BY_TESTS: &str = "tests";
/// The sandbox whose work runs in an image, by its setting value (the one
/// spelling of it, the sandbox seam's).
fn docker() -> &'static str {
    darkmux_sandbox::setting_value(darkmux_sandbox::BackendKind::Docker)
}

/// The image of a `docker:<image>` tests placement (`run_isolation`'s).
fn docker_image(tests: &str) -> Option<&str> {
    tests.strip_prefix(docker())?.strip_prefix(':')
}
/// The longest `image` the site takes.
pub(super) const MAX_IMAGE: usize = 200;
/// The coding-task schema from which every grade says where its suite ran.
const RAN_IN_SINCE: u64 = 11;

/// The `runtime.sandbox` values (contract 9's registry).
fn sandbox_tokens() -> &'static [&'static str] {
    <darkmux_types::config::SandboxKind as darkmux_types::config_enum::ConfigEnum>::TOKENS
}

/// The bundle's `isolation` for a run, from its manifest and the workload
/// document it used; notes in `why` what it leaves out. Null when the run
/// recorded none.
pub fn isolation_from(manifest: &Value, workload: Option<&Value>, why: &mut Vec<String>) -> Value {
    let Some(iso) = manifest.get("isolation").filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let sandbox = sandbox_of(iso.get("sandbox").and_then(Value::as_str));
    let tests = tests_of(iso.get("tests").and_then(Value::as_str));
    let docker = sandbox == Some(docker());
    json!({
        "sandbox": sandbox,
        "tests": tests,
        "image": if docker { image_of(iso, workload, why) } else { None },
        "runtimes": runtimes_of(iso, sandbox, tests),
    })
}

/// A sandbox this darkmux knows, by its setting value.
fn sandbox_of(value: Option<&str>) -> Option<&'static str> {
    sandbox_tokens().iter().copied().find(|t| Some(*t) == value)
}

/// Where the tests ran: the host, or a sandbox (`docker:<image>` is Docker;
/// its image is [`image_of`]'s).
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

/// A Docker run's image: the one its tests ran in, else the workload's
/// pinned image (the dispatch's), else darkmux's runtime image. Null, with
/// the reason, when the site would refuse it.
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

/// Which parts of a run a build from `from` served: darkmux's builds serve
/// whatever ran on the host (a sandbox there, or tests there); an image's
/// serve whatever ran in Docker.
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

/// The runtimes the run used: darkmux's builds and the image's measured
/// ones, each as the run recorded it, each naming the parts of the run it
/// served; one that served none is not named.
fn runtimes_of(iso: &Value, sandbox: Option<&str>, tests: Option<&str>) -> Vec<Value> {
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
    out
}

/// One runtime build as the bundle names it.
fn entry(name: &str, version: &str, from: &str, used_by: &[&str]) -> Value {
    json!({
        "name": name,
        "version": version,
        "series": darkmux_crew::managed_toolchain::declared::series_of(name, version),
        "from": from,
        "used_by": used_by,
    })
}

/// Why a run whose recorded grade cannot be shown to be where its tests ran
/// cannot be shared, or `None`: its grade's `ran_in` (darkmux records it
/// since #3832) against the run's `isolation.tests`. A grade from before
/// then claims nothing, unless the run's coding-task schema says a darkmux
/// that records it graded it: then an older darkmux's regrade dropped it.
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

/// A grade recorded in `graded`, for a run whose tests ran in `ran`.
fn moved(graded: &str, ran: &str) -> String {
    format!(
        "its recorded grade ran its suite in `{graded}`, not where its tests ran (`{ran}`), so that verdict is not \
         this run's; grade it again where it ran (`darkmux lab grade <run> --record`, with `runtime.sandbox` and \
         `runtime.tests_on_host` as they were for the run), then submit it"
    )
}

/// A grade that no longer says where it ran, in a manifest at `schema`.
fn dropped(schema: u64, ran: &str) -> String {
    format!(
        "its grade does not say where its suite ran, though the run is at coding-task schema {schema}, which a \
         darkmux that records it wrote: an older darkmux regraded it with --record and dropped that. Grade it again \
         with this darkmux where its tests ran (`{ran}`): `darkmux lab grade <run> --record`, then submit it"
    )
}

/// The keys of a run's `isolation`, every one required.
const KEYS: [&str; 4] = ["sandbox", "tests", "image", "runtimes"];
/// The keys of one runtime's entry, every one required.
const RUNTIME_KEYS: [&str; 5] = ["name", "version", "series", "from", "used_by"];
/// The most runtime entries one run names.
pub(super) const MAX_RUNTIMES: usize = 8;

/// The forms of a runtime entry's strings.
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
    /// (#3832) A run's `isolation` as the site's strict parser reads it: in
    /// format 8 every run carries it, null or the documented object; below 8
    /// it is an unknown key.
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

    /// `used_by`: `model`, `tests` or both, in that order.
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

    /// `o[key]`, or a refusal naming it as missing.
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

    /// A refusal for each key of `o` outside `keys`.
    fn only_keys(&mut self, at: &str, o: &Map<String, Value>, keys: &[&str]) {
        for k in o.keys().filter(|k| !keys.contains(&k.as_str())) {
            self.errs.push(format!("{at}.{k}: unknown key"));
        }
    }

    /// Null or one of `values`.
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
