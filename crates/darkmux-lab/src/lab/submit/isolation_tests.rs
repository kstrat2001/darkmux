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

/// The central claim: two runs of one eval that differ only in sandbox, or
/// only in a runtime's major version, differ in the bundle's `isolation`.
#[test]
fn runs_differing_in_sandbox_or_runtime_major_differ_in_documented_fields() {
    let doc = workload(Some("node:24@sha256:aa"), json!({"node": "24"}));
    let seatbelt = shared(
        &manifest(
            json!({"sandbox": "seatbelt", "tests": "seatbelt", "image_not_used": "node:24@sha256:aa", "runtimes": {"node": "24.22.3"}}),
        ),
        &doc,
    );
    let docker = shared(
        &manifest(json!({"sandbox": "docker", "tests": "docker:node:24@sha256:aa"})),
        &doc,
    );
    assert_eq!(
        seatbelt,
        json!({"sandbox": "seatbelt", "tests": "seatbelt", "image": null,
            "runtimes": {"node": {"version": "24.22.3", "major": "24", "from": "darkmux"}}})
    );
    assert_eq!(
        docker,
        json!({"sandbox": "docker", "tests": "docker", "image": "node:24@sha256:aa",
            "runtimes": {"node": {"version": null, "major": "24", "from": "image"}}})
    );
    let node22 = shared(
        &manifest(
            json!({"sandbox": "seatbelt", "tests": "seatbelt", "runtimes": {"node": "22.21.1"}}),
        ),
        &workload(None, json!({"node": "22"})),
    );
    assert_eq!(node22["runtimes"]["node"]["major"], "22");
    assert_ne!(
        node22["runtimes"]["node"]["major"],
        seatbelt["runtimes"]["node"]["major"]
    );
}

/// A declared runtime is named only for a Docker run, whose image supplied
/// it. A run on the host's own toolchain that recorded no runtime (a
/// manifest from before 1.5, or a workload darkmux supplied none for) names
/// none, whatever the workload declares: an empty object, never a guess.
#[test]
fn a_declaration_is_never_a_runtime_outside_docker() {
    let doc = workload(Some("node:24"), json!({"node": "24"}));
    for sandbox in ["seatbelt", "landlock"] {
        let v = shared(
            &manifest(json!({"sandbox": sandbox, "tests": sandbox})),
            &doc,
        );
        assert_eq!(v["runtimes"], json!({}), "{sandbox}");
        assert!(v["image"].is_null(), "no image in a sandbox on the host");
    }
    let one_call = shared(&manifest(json!({"image_not_used": "node:24"})), &doc);
    assert_eq!(
        one_call,
        json!({"sandbox": null, "tests": null, "image": null, "runtimes": {}}),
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

/// `runtime.tests_on_host`: the tests ran on the host on darkmux's pinned
/// build, under a sandbox on the host and under Docker alike. Under Docker
/// the image is still named (the model's work ran in it), and the runtimes
/// are darkmux's, which ran the tests, never the image's declaration.
#[test]
fn tests_on_the_host_share_host_and_darkmuxs_build() {
    let doc = workload(Some("node:24"), json!({"node": "24"}));
    let seatbelt = shared(
        &manifest(json!({"sandbox": "seatbelt", "tests": "host", "runtimes": {"node": "24.22.3"}})),
        &doc,
    );
    assert_eq!(seatbelt["tests"], "host");
    assert_eq!(seatbelt["runtimes"]["node"]["from"], "darkmux");
    let docker = shared(
        &manifest(json!({"sandbox": "docker", "tests": "host", "runtimes": {"node": "24.22.3"}})),
        &doc,
    );
    assert_eq!(
        (&docker["sandbox"], &docker["tests"], &docker["image"]),
        (&json!("docker"), &json!("host"), &json!("node:24"))
    );
    assert_eq!(
        docker["runtimes"],
        json!({"node": {"version": "24.22.3", "major": "24", "from": "darkmux"}})
    );
    let nothing_declared = shared(
        &manifest(json!({"sandbox": "docker", "tests": "host"})),
        &workload(None, json!({})),
    );
    assert_eq!(
        (&nothing_declared["image"], &nothing_declared["runtimes"]),
        (&json!("darkmux-runtime"), &json!({}))
    );
}

/// Under Docker the image is the one the tests ran in, else the workload's
/// pinned image (a run whose only work is dispatches), else darkmux's own
/// runtime image. An image the site would refuse is null, with the reason.
#[test]
fn the_image_is_the_one_the_work_ran_in() {
    let tests = shared(
        &manifest(json!({"sandbox": "docker", "tests": "docker:darkmux-runtime"})),
        &workload(None, json!({})),
    );
    assert_eq!(tests["image"], "darkmux-runtime");
    let dispatches = shared(
        &manifest(json!({"sandbox": "docker"})),
        &workload(Some("python:3.13-slim"), json!({"python": "3.13"})),
    );
    assert_eq!(
        (&dispatches["tests"], &dispatches["image"]),
        (&Value::Null, &json!("python:3.13-slim"))
    );
    assert_eq!(
        dispatches["runtimes"],
        json!({"python": {"version": null, "major": "3", "from": "image"}})
    );
    let recorded_none = shared(
        &manifest(json!({"sandbox": "docker", "runtimes": {}})),
        &workload(Some("python:3.13-slim"), json!({"python": "3.13"})),
    );
    assert_eq!(recorded_none["runtimes"], dispatches["runtimes"], "an empty record is no build of darkmux's");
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

#[test]
fn the_major_is_the_first_number() {
    assert_eq!(major_of("24.22.3").as_deref(), Some("24"));
    assert_eq!(major_of("24").as_deref(), Some("24"));
    assert_eq!(major_of("3.13").as_deref(), Some("3"));
    for none in ["", "lts", ".1", "v24", "12345.1"] {
        assert_eq!(major_of(none), None, "{none}");
    }
}

/// (#3832) A run whose recorded grade ran its suite elsewhere than its own
/// tests ran (a `lab grade --record` under other settings) is not shared:
/// its verdict is not the run's. A grade that ran where the tests did, or
/// one recorded before darkmux said where (no `ran_in`), is no refusal.
#[test]
fn a_grade_recorded_elsewhere_than_the_runs_tests_is_refused() {
    let graded = |ran_in: Value, tests: Value| {
        json!({"isolation": {"sandbox": "seatbelt", "tests": tests},
        "verify": {"passed": true, "grade": {"passed": true, "checks": [], "ran_in": ran_in}}})
    };
    let why = regrade_moved(&graded(json!("docker:node:22"), json!("seatbelt"))).expect("refused");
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
    assert_eq!(
        regrade_moved(&graded(json!("seatbelt"), json!("seatbelt"))),
        None
    );
    assert_eq!(
        regrade_moved(&graded(Value::Null, json!("seatbelt"))),
        None,
        "graded before darkmux said where"
    );
    assert_eq!(
        regrade_moved(&graded(json!("host"), Value::Null)),
        None,
        "the run recorded no placement to claim"
    );
}
