//! (#3832) A run's `isolation` as the bundle shares it.

use super::*;
use serde_json::json;

fn manifest(isolation: Value) -> Value {
    json!({"ok": true, "isolation": isolation})
}

fn workload(image: Option<&str>, runtimes: Value) -> Value {
    json!({"workload": {"id": "pg", "image": image, "runtimes": runtimes}})
}

fn shared(manifest: &Value, workload: &Value) -> Value {
    let mut why = Vec::new();
    let v = isolation_from(manifest, Some(workload), &mut why);
    assert!(why.is_empty(), "{why:?}");
    v
}

fn entry(name: &str, version: &str, series: &str, from: &str, used_by: &[&str]) -> Value {
    json!({"name": name, "version": version, "series": series, "from": from, "used_by": used_by})
}

/// The central claim: two runs of one eval that differ only in sandbox, or
/// only in a runtime's series, differ in the bundle's `isolation`, and every
/// runtime named is one the run measured or was given.
#[test]
fn runs_differing_in_sandbox_or_runtime_series_differ_in_documented_fields() {
    let doc = workload(Some("node:24@sha256:aa"), json!({"node": "24"}));
    let seatbelt = shared(
        &manifest(
            json!({"sandbox": "seatbelt", "tests": "seatbelt", "image_not_used": "node:24@sha256:aa", "runtimes": {"node": "24.22.3"}}),
        ),
        &doc,
    );
    let docker = shared(
        &manifest(
            json!({"sandbox": "docker", "tests": "docker:node:24@sha256:aa", "image_runtimes": {"node": "24.11.0"}}),
        ),
        &doc,
    );
    assert_eq!(
        seatbelt,
        json!({"sandbox": "seatbelt", "tests": "seatbelt", "image": null,
            "runtimes": [entry("node", "24.22.3", "24", "darkmux", &["model", "tests"])]})
    );
    assert_eq!(
        docker,
        json!({"sandbox": "docker", "tests": "docker", "image": "node:24@sha256:aa",
            "runtimes": [entry("node", "24.11.0", "24", "image", &["model", "tests"])]})
    );
    let node22 = shared(
        &manifest(
            json!({"sandbox": "seatbelt", "tests": "seatbelt", "runtimes": {"node": "22.21.1"}}),
        ),
        &workload(None, json!({"node": "22"})),
    );
    assert_eq!(node22["runtimes"][0]["series"], "22");
    assert_ne!(
        node22["runtimes"][0]["series"],
        seatbelt["runtimes"][0]["series"]
    );
}

/// (#3832 review) A declaration is never published as a runtime: a Docker
/// run that recorded no measurement (a run from before darkmux measured the
/// image), and a run on the host's own toolchain, name none, whatever the
/// workload declares. An empty list, never a guess.
#[test]
fn a_declaration_is_never_a_runtime() {
    let doc = workload(Some("node:24"), json!({"node": "24"}));
    for (sandbox, tests) in [
        ("seatbelt", "seatbelt"),
        ("landlock", "landlock"),
        ("docker", "docker:node:24"),
    ] {
        let v = shared(&manifest(json!({"sandbox": sandbox, "tests": tests})), &doc);
        assert_eq!(v["runtimes"], json!([]), "{sandbox}");
    }
    let one_call = shared(&manifest(json!({"image_not_used": "node:24"})), &doc);
    assert_eq!(
        one_call,
        json!({"sandbox": null, "tests": null, "image": null, "runtimes": []}),
        "a one-call dispatch ran in none"
    );
}

/// A run from before run manifest 1.4 recorded no `isolation`: the bundle
/// says null (the site buckets it as not recorded), never a placement.
#[test]
fn a_run_with_no_isolation_shares_null() {
    let mut why = Vec::new();
    assert_eq!(
        isolation_from(
            &json!({"ok": true}),
            Some(&workload(None, json!({}))),
            &mut why
        ),
        Value::Null
    );
    assert_eq!(
        isolation_from(&json!({"isolation": "seatbelt"}), None, &mut why),
        Value::Null,
        "not an object"
    );
}

/// `runtime.tests_on_host`: under a sandbox on the host darkmux's build
/// serves both the model's work and the tests. (#3832 review) Under Docker
/// the image's measured runtime serves the model and darkmux's build the
/// tests: both are listed, each saying which part of the run it describes.
#[test]
fn each_runtime_says_which_part_of_the_run_used_it() {
    let doc = workload(Some("node:24"), json!({"node": "24"}));
    let seatbelt = shared(
        &manifest(json!({"sandbox": "seatbelt", "tests": "host", "runtimes": {"node": "24.22.3"}})),
        &doc,
    );
    assert_eq!(seatbelt["tests"], "host");
    assert_eq!(
        seatbelt["runtimes"],
        json!([entry(
            "node",
            "24.22.3",
            "24",
            "darkmux",
            &["model", "tests"]
        )])
    );
    let docker = shared(
        &manifest(
            json!({"sandbox": "docker", "tests": "host", "runtimes": {"node": "24.22.3"}, "image_runtimes": {"node": "24.11.0"}}),
        ),
        &doc,
    );
    assert_eq!(
        (&docker["sandbox"], &docker["tests"], &docker["image"]),
        (&json!("docker"), &json!("host"), &json!("node:24"))
    );
    assert_eq!(
        docker["runtimes"],
        json!([
            entry("node", "24.22.3", "24", "darkmux", &["tests"]),
            entry("node", "24.11.0", "24", "image", &["model"])
        ])
    );
    let dispatches = shared(
        &manifest(json!({"sandbox": "seatbelt", "runtimes": {"node": "24.22.3"}})),
        &doc,
    );
    assert_eq!(
        dispatches["runtimes"],
        json!([entry("node", "24.22.3", "24", "darkmux", &["model"])]),
        "no tests of its own"
    );
    let nothing_declared = shared(
        &manifest(json!({"sandbox": "docker", "tests": "host"})),
        &workload(None, json!({})),
    );
    assert_eq!(
        (&nothing_declared["image"], &nothing_declared["runtimes"]),
        (&json!("darkmux-runtime"), &json!([]))
    );
    let inconsistent = shared(
        &manifest(
            json!({"sandbox": "docker", "tests": "docker:x", "runtimes": {"node": "24.22.3"}}),
        ),
        &doc,
    );
    assert_eq!(
        inconsistent["runtimes"],
        json!([]),
        "darkmux's build used by no part of a Docker run is not named"
    );
    let stray = shared(
        &manifest(
            json!({"sandbox": "seatbelt", "tests": "seatbelt", "image_runtimes": {"node": "22.21.1"}}),
        ),
        &doc,
    );
    assert_eq!(
        stray["runtimes"],
        json!([]),
        "an image's measurement on a run that used no image is not named"
    );
}

/// Under Docker the image is the one the tests ran in, else the workload's
/// pinned image (a run whose only work is dispatches), else darkmux's own
/// runtime image. An image the site would refuse is null, with the reason.
/// Python's series is its major and minor.
#[test]
fn the_image_is_the_one_the_work_ran_in() {
    let tests = shared(
        &manifest(json!({"sandbox": "docker", "tests": "docker:darkmux-runtime"})),
        &workload(None, json!({})),
    );
    assert_eq!(tests["image"], "darkmux-runtime");
    let dispatches = shared(
        &manifest(json!({"sandbox": "docker", "image_runtimes": {"python": "3.13.1"}})),
        &workload(Some("python:3.13-slim"), json!({"python": "3.13"})),
    );
    assert_eq!(
        (&dispatches["tests"], &dispatches["image"]),
        (&Value::Null, &json!("python:3.13-slim"))
    );
    assert_eq!(
        dispatches["runtimes"],
        json!([entry("python", "3.13.1", "3.13", "image", &["model"])])
    );
    let official = shared(
        &manifest(
            json!({"sandbox": "docker", "tests": "docker:docker.io/library/node:24-bookworm"}),
        ),
        &workload(None, json!({})),
    );
    assert_eq!(
        official["image"], "docker.io/library/node:24-bookworm",
        "a registry-qualified official image is not a path"
    );
    let mut why = Vec::new();
    let odd = isolation_from(
        &manifest(json!({"sandbox": "docker", "tests": "docker:two  spaces"})),
        None,
        &mut why,
    );
    assert!(odd["image"].is_null());
    assert!(why.iter().any(|w| w.contains("isolation.image")), "{why:?}");
}

/// A sandbox or tests placement this darkmux does not know is null, never
/// passed through.
#[test]
fn an_unknown_placement_is_null() {
    let v = shared(
        &manifest(json!({"sandbox": "firecracker", "tests": "vm"})),
        &workload(None, json!({})),
    );
    assert_eq!((&v["sandbox"], &v["tests"]), (&Value::Null, &Value::Null));
}

/// (#3832) A run whose recorded grade cannot be shown to be where its tests
/// ran is not shared: a grade recorded elsewhere (a `lab grade --record`
/// under other settings); one recorded for a run that recorded no placement
/// (a run before run manifest 1.4, regraded since); and a grade whose
/// placement an older darkmux's regrade dropped (coding-task schema 11 or
/// later, its tests placed, its grade saying nowhere). A grade that ran where
/// the tests did, or one from before darkmux recorded it, is no refusal.
#[test]
fn a_grade_not_shown_to_be_where_the_tests_ran_is_refused() {
    let graded = |schema: u64, ran_in: Value, tests: Value| {
        let mut m = json!({"schema_version": schema,
            "verify": {"passed": true, "grade": {"passed": true, "checks": []}}});
        if !tests.is_null() {
            m["isolation"] = json!({"sandbox": "seatbelt", "tests": tests});
        }
        if !ran_in.is_null() {
            m["verify"]["grade"]["ran_in"] = ran_in;
        }
        m
    };
    let why =
        regrade_moved(&graded(11, json!("docker:node:22"), json!("seatbelt"))).expect("moved");
    for part in [
        "docker:node:22",
        "seatbelt",
        "lab grade",
        "--record",
        "runtime.sandbox",
        "runtime.tests_on_host",
    ] {
        assert!(why.contains(part), "{part} not in {why}");
    }
    let why =
        regrade_moved(&graded(11, json!("host"), Value::Null)).expect("no placement recorded");
    assert!(
        why.contains("`host`") && why.contains("recorded no placement"),
        "{why}"
    );
    let why = regrade_moved(&graded(11, Value::Null, json!("seatbelt")))
        .expect("dropped by an older darkmux");
    for part in [
        "schema 11",
        "older darkmux",
        "`seatbelt`",
        "darkmux lab grade <run> --record",
    ] {
        assert!(why.contains(part), "{part} not in {why}");
    }
    assert_eq!(
        regrade_moved(&graded(11, json!("seatbelt"), json!("seatbelt"))),
        None
    );
    assert_eq!(
        regrade_moved(&graded(10, Value::Null, json!("seatbelt"))),
        None,
        "graded before darkmux said where"
    );
    assert_eq!(
        regrade_moved(&graded(9, Value::Null, Value::Null)),
        None,
        "an old run, graded by an old darkmux"
    );
    let mut ungraded = graded(11, Value::Null, json!("seatbelt"));
    ungraded["verify"].as_object_mut().unwrap().remove("grade");
    assert_eq!(regrade_moved(&ungraded), None, "no grade, nothing to show");
}
