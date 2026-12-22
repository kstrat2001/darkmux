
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

/// Why: #3832.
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

/// Why: #3860.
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

/// Why: #3832.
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

/// Why: #3860.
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

/// Why: #3861.
#[test]
fn a_default_runtime_is_shared_for_the_parts_that_got_it() {
    let doc = workload(None, json!({}));
    let run = |sandbox: &str, tests: &str, builds: Value| {
        manifest(json!({"sandbox": sandbox, "tests": tests, "default_runtimes": builds}))
    };
    let both = json!({"model": {"node": ["24.22.3"]}, "tests": {"node": ["24.22.3"]}});
    let model = json!({"model": {"node": ["22.23.5"]}});
    for (m, want) in [
        (run("seatbelt", "seatbelt", both.clone()), json!([entry("node", "24.22.3", "24", "darkmux", &["model", "tests"])])),
        (run("landlock", "host", model.clone()), json!([entry("node", "22.23.5", "22", "darkmux", &["model"])])),
        (run("seatbelt", "seatbelt", json!({"tests": {"node": ["26.13.1"]}})), json!([entry("node", "26.13.1", "26", "darkmux", &["tests"])])),
        (run("docker", "docker:x", both), json!([])),
        (run("seatbelt", "seatbelt", json!({"model": {"node": "24.22.3"}})), json!([])),
    ] {
        assert_eq!(shared(&m, &doc)["runtimes"], want, "{m}");
    }
    let beside = manifest(json!({"sandbox": "seatbelt", "tests": "seatbelt", "runtimes": {"python": "3.13.18"}, "default_runtimes": model}));
    assert_eq!(
        shared(&beside, &workload(None, json!({"python": "3.13"})))["runtimes"],
        json!([
            entry("python", "3.13.18", "3.13", "darkmux", &["model", "tests"]),
            entry("node", "22.23.5", "22", "darkmux", &["model"])
        ])
    );
}

/// Why: #3861.
#[test]
fn a_run_whose_tests_never_started_shares_no_tests_use() {
    let (ours, image) = (json!({"node": "24.22.3"}), json!({"node": "24.11.0"}));
    let by_model = |version: &str, from: &str| json!([entry("node", version, "24", from, &["model"])]);
    for (iso, want) in [
        (json!({"sandbox": "seatbelt", "tests": "seatbelt", "runtimes": ours}), by_model("24.22.3", "darkmux")),
        (json!({"sandbox": "docker", "tests": "docker:x", "image_runtimes": image}), by_model("24.11.0", "image")),
        (json!({"sandbox": "docker", "tests": "host", "runtimes": ours, "image_runtimes": image}), by_model("24.11.0", "image")),
    ] {
        let mut marked = iso.clone();
        marked["tests_never_started"] = json!(true);
        let v = shared(&manifest(marked), &workload(None, json!({})));
        assert_eq!(v["runtimes"], want, "{iso}");
        let started = shared(&manifest(iso.clone()), &workload(None, json!({})));
        assert_eq!(v["tests"], started["tests"], "the placement is shared as before");
        assert!(started["runtimes"].to_string().contains("tests"), "{started}");
    }
}

/// The site refuses a bundle that names one runtime from one source twice. Why: #3861.
#[test]
fn a_run_that_got_two_builds_of_a_runtime_names_neither_and_says_why() {
    for builds in [
        json!({"model": {"node": ["24.22.3"]}, "tests": {"node": ["22.23.5"]}}),
        json!({"model": {"node": ["22.23.5", "24.22.3"]}}),
    ] {
        let mut why = Vec::new();
        let m = manifest(json!({"sandbox": "seatbelt", "tests": "seatbelt", "default_runtimes": builds}));
        assert_eq!(isolation_from(&m, None, &mut why)["runtimes"], json!([]));
        assert!(why.len() == 1 && why[0].contains("node") && why[0].contains("22.23.5, 24.22.3"), "{why:?}");
    }
}

/// Why: #3860.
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

#[test]
fn an_unknown_placement_is_null() {
    let v = shared(
        &manifest(json!({"sandbox": "firecracker", "tests": "vm"})),
        &workload(None, json!({})),
    );
    assert_eq!((&v["sandbox"], &v["tests"]), (&Value::Null, &Value::Null));
}

/// Why: #3832.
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
