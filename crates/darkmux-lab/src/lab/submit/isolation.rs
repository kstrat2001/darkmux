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
//!   "runtimes": { "node": { "version": "24.22.3", "major": "24", "from": "darkmux" } }
//! }
//! ```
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
//! - `runtimes`: by name. `from: "darkmux"` is darkmux's own pinned build, its
//!   exact `version` as the run recorded it (`isolation.runtimes`). `from:
//!   "image"` is a Docker run's runtime as the eval's workload declares it for
//!   its image: `version` null (darkmux did not probe the image), `major` the
//!   declaration's. `major` is the version's first number. An empty object
//!   means none was recorded (the machine's own toolchain, or a run before
//!   run manifest 1.5), never that none was used.
//!
//! Nothing here is inferred from anything but the run's own manifest and the
//! workload document the bundle proves the run used: a declared runtime is
//! named only for a Docker run, whose image supplied it.

use serde_json::{json, Map, Value};

/// The bundle format that adds `isolation`.
pub(super) const ISOLATION_SINCE: u64 = 8;
/// A runtime darkmux supplied (its pinned build).
pub const FROM_DARKMUX: &str = "darkmux";
/// A runtime a Docker run's image supplied, as the workload declares it.
pub const FROM_IMAGE: &str = "image";
/// Tests run on the host itself (`runtime.tests_on_host`).
pub const TESTS_ON_HOST: &str = "host";
/// The sandbox whose work runs in an image.
const DOCKER: &str = "docker";
/// The longest `image` the site takes.
pub(super) const MAX_IMAGE: usize = 200;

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
    let docker = sandbox == Some(DOCKER);
    json!({
        "sandbox": sandbox,
        "tests": tests_of(iso.get("tests").and_then(Value::as_str)),
        "image": if docker { image_of(iso, workload, why) } else { None },
        "runtimes": runtimes_of(iso, workload, docker),
    })
}

/// A sandbox this darkmux knows, by its setting value.
fn sandbox_of(value: Option<&str>) -> Option<&'static str> {
    sandbox_tokens().iter().copied().find(|t| Some(*t) == value)
}

/// Where the tests ran: the host, or a sandbox (`docker:<image>` is Docker;
/// its image is [`image_of`]'s).
fn tests_of(value: Option<&str>) -> Option<&'static str> {
    let place = value.map(|t| if t.starts_with("docker:") { DOCKER } else { t });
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
        .and_then(|t| t.strip_prefix("docker:"));
    let pinned = workload
        .and_then(|w| w.pointer("/workload/image"))
        .and_then(Value::as_str);
    let image = tested
        .or(pinned)
        .unwrap_or(crate::lab::manifest::RUNTIME_IMAGE_TESTS);
    super::stack_string("isolation.image", Some(image.to_string()), MAX_IMAGE, why)
}

/// The runtimes the run used: darkmux's builds as the run recorded them;
/// with none recorded, a Docker run's as the workload declares them for its
/// image; otherwise none (the machine's own toolchain, which no one recorded).
fn runtimes_of(iso: &Value, workload: Option<&Value>, docker: bool) -> Map<String, Value> {
    let declared = || {
        workload
            .and_then(|w| w.pointer("/workload/runtimes"))
            .and_then(Value::as_object)
    };
    match iso
        .get("runtimes")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    {
        Some(supplied) => entries(supplied, FROM_DARKMUX),
        None if docker => declared().map_or_else(Map::new, |d| entries(d, FROM_IMAGE)),
        None => Map::new(),
    }
}

/// Each `name: version` as the bundle's entry: an exact version only for
/// darkmux's own build; a declaration gives only its major.
fn entries(versions: &Map<String, Value>, from: &str) -> Map<String, Value> {
    let exact = from == FROM_DARKMUX;
    versions
        .iter()
        .filter_map(|(name, v)| {
            let v = v.as_str()?;
            Some((
                name.clone(),
                json!({"version": exact.then_some(v), "major": major_of(v), "from": from}),
            ))
        })
        .collect()
}

/// A version's first number (`24` of `24.22.3`, `3` of `3.13`), or `None`.
pub fn major_of(version: &str) -> Option<String> {
    let major = version.split('.').next()?;
    let digits = !major.is_empty() && major.len() <= 4 && major.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| major.to_string())
}

/// Why a run whose recorded grade ran its suite somewhere other than its
/// own tests cannot be shared, or `None`: the grade's `ran_in` (darkmux
/// records it since #3832) against the run's `isolation.tests`. A grade
/// from before then, or a run that recorded no placement, claims nothing.
pub fn regrade_moved(manifest: &Value) -> Option<String> {
    let graded = manifest.pointer("/verify/grade/ran_in")?.as_str()?;
    let ran = manifest.pointer("/isolation/tests")?.as_str()?;
    (graded != ran).then(|| {
        format!(
            "its recorded grade ran its suite in `{graded}`, not where its tests ran (`{ran}`), so that verdict is not \
             this run's; grade it again where it ran (`darkmux lab grade <run> --record`, with `runtime.sandbox` and \
             `runtime.tests_on_host` as they were for the run), then submit it"
        )
    })
}

/// The keys of a run's `isolation`, every one required.
const KEYS: [&str; 4] = ["sandbox", "tests", "image", "runtimes"];
/// The keys of one runtime's entry, every one required.
const RUNTIME_KEYS: [&str; 3] = ["version", "major", "from"];
/// The most runtimes one run names.
pub(super) const MAX_RUNTIMES: usize = 8;

/// The forms of a runtime entry's strings.
struct RuntimeForms {
    name: regex::Regex,
    major: regex::Regex,
}

impl RuntimeForms {
    fn new() -> Self {
        let re = |p: &str| regex::Regex::new(p).expect("valid pattern");
        RuntimeForms {
            name: re(r"^[a-z][a-z0-9_-]{0,19}$"),
            major: re(r"^[0-9]{1,4}$"),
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
            Some(Value::Object(r)) => self.runtimes(&format!("{at}.runtimes"), r, forms),
            Some(_) => self.errs.push(format!("{at}.runtimes: expected an object")),
            None => {}
        }
    }

    fn runtimes(&mut self, at: &str, runtimes: &Map<String, Value>, forms: &super::Forms) {
        if runtimes.len() > MAX_RUNTIMES {
            self.errs
                .push(format!("{at}: more than {MAX_RUNTIMES} runtimes"));
        }
        let rf = RuntimeForms::new();
        for (name, entry) in runtimes {
            let here = format!("{at}.{name}");
            if !rf.name.is_match(name) {
                self.errs.push(format!(
                    "{here}: not a runtime name the site takes (lowercase, at most 20)"
                ));
            }
            match entry {
                Value::Object(e) => self.runtime(&here, e, &rf, forms),
                _ => self.errs.push(format!("{here}: expected an object")),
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
        let version = self.required(at, e, "version");
        if let Some(v) = version {
            self.text(
                v,
                &format!("{at}.version"),
                40,
                Some(&forms.semverish),
                true,
            );
        }
        if let Some(v) = self.required(at, e, "major") {
            self.text(v, &format!("{at}.major"), 4, Some(&rf.major), true);
        }
        let from = self.required(at, e, "from");
        if let Some(v) = from {
            self.one_of(v, &format!("{at}.from"), &[FROM_DARKMUX, FROM_IMAGE]);
        }
        if from.and_then(Value::as_str) == Some(FROM_DARKMUX) && version.is_some_and(Value::is_null)
        {
            self.errs.push(format!(
                "{at}.version: darkmux's build is named by its exact version"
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
