use super::super::tests::{bench, bench_with, Bench};
use super::super::{site_refusals, Built, Stated, DEFAULT_SITE};
use super::*;

const NEW: fn() -> Value = || json!({ "ran_with": { "request": { "max_tokens": 4096 }, "limits": null } });

fn with(extra: Value) -> Value {
    let mut m = NEW();
    m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    m
}

fn failed() -> Value {
    json!({ "verify": { "passed": false, "details": "1 failed" } })
}

fn gathered(b: &Bench, runs: &[String]) -> Built {
    b.gather(&b.machine(Some(b.provenance())), runs, &Stated::default()).unwrap().0
}

fn counts(built: &Built, setup: usize) -> [u64; 3] {
    ["passed", "failed", "refused"].map(|k| built.bundle["unshared"]["setups"][setup][k].as_u64().unwrap())
}

fn life(run_dir: &Path, status: &str, started: u64) {
    let doc = json!({ "schema_version": "1.1", "run_id": "x", "kind": "lab", "workload": "pg", "profile": "p", "started_at_ms": started, "status": status });
    std::fs::write(run_dir.join("lifecycle.json"), doc.to_string()).unwrap();
}

#[test]
fn the_runs_left_out_are_counted_by_how_they_ended() {
    let b = bench();
    let shared = b.run("a-shared", "darkmux:m1", with(json!({ "workload": "pg" })));
    b.run("b-passed", "darkmux:m1", with(json!({})));
    b.run("c-failed", "darkmux:m1", with(failed()));
    b.run("d-looped", "darkmux:m1", with(json!({ "ok": false, "escalation": "escalation_cycle_unbroken" })));
    b.run("d-tokens", "darkmux:m1", with(json!({ "ok": false, "escalation": "escalation_cumulative_tokens_exceeded" })));
    b.run("e-server", "darkmux:m1", with(json!({ "ok": false, "verify": null })));
    let bare = b.root.path().join("runs/f-stopped");
    std::fs::create_dir(&bare).unwrap();
    life(&bare, "interrupted", b.start + 1);

    let built = gathered(&b, &[shared]);
    assert_eq!(counts(&built, 0), [2, 2, 2]);
    let unshared = &built.bundle["unshared"];
    assert_eq!(unshared["reportedBy"], "submitter");
    assert_eq!(unshared["setups"][0]["runs"], json!([sha256::hex(b"a-shared")]));
    let listed = unshared["setups"][0]["listed"].as_array().unwrap();
    assert_eq!((listed.len(), &listed[0]), (6, &json!({ "key": sha256::hex(b"b-passed"), "outcome": "passed" })));
    let note = built.notes.iter().find(|n| n.starts_with("a-shared (1 in this bundle): ")).unwrap();
    assert!(note.contains("6 more of this setup and eval that you did not share: 2 passed, 2 failed, 2 that cannot be shared"), "{note}");
    assert_eq!(site_refusals(&built.bundle), Vec::<String>::new());
}

#[test]
fn only_the_same_setup_and_eval_content_counts() {
    let b = bench();
    let shared = b.run("a", "darkmux:m1", with(json!({ "workload": "pg" })));
    b.run("other-model", "darkmux:m2", with(json!({})));
    b.run("other-window", "darkmux:m1", with(json!({ "n_ctx": 8192 })));
    b.run("other-cap", "darkmux:m1", json!({ "ran_with": { "request": { "max_tokens": 9 } } }));
    b.run("other-effort", "darkmux:m1", with(json!({ "effort": "high" })));
    b.run("changed-loop", "darkmux:m1", with(json!({ "loop_changes": ["injected context"] })));
    let other_eval = b.fixture_record("eval/workloads/pg.json", b"another document");
    b.run("other-eval", "darkmux:m1", with(json!({ "fixture": other_eval })));
    for (name, status, started) in [("running", "running", b.start + 1), ("before-this-eval", "error", b.start - 1)] {
        let dir = b.root.path().join("runs").join(name);
        std::fs::create_dir(&dir).unwrap();
        life(&dir, status, started);
    }
    let built = gathered(&b, std::slice::from_ref(&shared));
    assert_eq!(counts(&built, 0), [1, 0, 0], "an effort only one of them recorded is no difference: {:?}", built.notes);

    let strong = b.run("b", "darkmux:m1", with(json!({ "ran_with": { "request": { "max_tokens": 4096, "reasoning_effort": "low" } } })));
    let built = gathered(&b, &[strong]);
    assert_eq!(counts(&built, 0), [1, 0, 0], "`a`, and not the run at high effort");
}

#[test]
fn a_run_the_site_took_is_not_left_out() {
    let b = bench();
    let shared = b.run("a", "darkmux:m1", NEW());
    let before = b.run("b", "darkmux:m1", NEW());
    let elsewhere = b.run("c", "darkmux:m1", NEW());
    assert_eq!(mark_shared(std::slice::from_ref(&before), DEFAULT_SITE, 0), Vec::<String>::new());
    assert!(mark_shared(&[elsewhere], "https://preview.example.com", 0).is_empty());
    let built = gathered(&b, std::slice::from_ref(&shared));
    assert_eq!(counts(&built, 0), [1, 0, 0], "only the one another site has");
    mark_shared(std::slice::from_ref(&before), "https://preview.example.com", 0);
    let marks: Value = serde_json::from_slice(&std::fs::read(Path::new(&before).join("shared.json")).unwrap()).unwrap();
    assert_eq!(marks["sites"].as_object().unwrap().len(), 2, "{marks}");
    let gone = mark_shared(&["/no/such/run".into()], DEFAULT_SITE, 0);
    assert!(gone[0].starts_with("/no/such/run: shared, but not marked as shared"), "{gone:?}");
}

#[test]
fn a_bundle_of_two_setups_counts_each_and_one_with_nothing_left_says_so() {
    let b = bench();
    let (one, two) = (b.run("a", "darkmux:m1", NEW()), b.run("b", "darkmux:m2", NEW()));
    let built = gathered(&b, &[one, two]);
    assert_eq!((counts(&built, 0), counts(&built, 1)), ([0, 0, 0], [0, 0, 0]));
    assert!(built.notes.iter().any(|n| n.starts_with("b (1 in this bundle): no other run of this setup and eval")), "{:?}", built.notes);
}

#[test]
fn a_folder_that_cannot_be_read_is_said_not_counted_as_none() {
    let b = bench();
    let run = b.run("a", "darkmux:m1", NEW());
    let mut machine = b.machine(Some(b.provenance()));
    machine.ledger.runs_dir = b.root.path().join("no-such");
    let (built, _) = b.gather(&machine, &[run], &Stated::default()).unwrap();
    assert_eq!(built.bundle["unshared"], Value::Null);
    assert!(built.notes.iter().any(|n| n.starts_with("the runs you did not share could not be counted")), "{:?}", built.notes);
}

/// Today's site reads no `unshared`, so the runs it takes are counted for the user only.
#[test]
fn an_older_format_tells_the_user_and_sends_nothing_of_it() {
    let b = bench();
    let run = b.run("a", "darkmux:m1", json!({}));
    b.run("b", "darkmux:m1", failed());
    let built = gathered(&b, &[run]);
    assert!(built.bundle["formatVersion"].as_u64().unwrap() < 10 && built.bundle.get("unshared").is_none());
    assert!(built.notes.iter().any(|n| n.contains("1 more of this setup and eval") && n.ends_with("the bundle does not say so")), "{:?}", built.notes);
}

#[test]
fn two_evals_of_one_bundle_are_counted_apart() {
    let doc = br#"{"workload":{"id":"hard"}}"#;
    let b = bench_with(&[("eval/workloads/hard.json", doc)]);
    let hard = || with(json!({ "fixture": b.fixture_record("eval/workloads/hard.json", doc) }));
    let (one, two) = (b.run("a", "darkmux:m1", NEW()), b.run("b", "darkmux:m1", hard()));
    b.run("c", "darkmux:m1", hard());
    let built = gathered(&b, &[one, two]);
    assert_eq!((counts(&built, 0), counts(&built, 1)), ([0, 0, 0], [1, 0, 0]));
}

/// Why: #3395. Two engines' runs of one model are two rows on the site.
#[test]
fn runs_of_another_engine_machine_or_sandbox_are_another_setup() {
    let b = bench();
    let served = |by: Value| json!([{ "model": "m1", "from": by["from"], "provider": by["provider"], "endpoint": by["endpoint"], "hardware": "submitting-machine" }]);
    let of = |by: Value, extra: Value| {
        let mut m = with(json!({ "model_hardware": served(by), "isolation": { "sandbox": "seatbelt" } }));
        m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        m
    };
    let managed = || json!({ "from": "managed" });
    let args = |list: Value| json!({ "ran_with": { "request": { "max_tokens": 4096 }, "engine_args": list } });
    let engine = |name: &str| json!({ "ran_with": { "request": { "max_tokens": 4096 }, "engine": name } });
    let shared = b.run("a", "darkmux:m1", of(managed(), engine("lmstudio")));
    b.run("same", "darkmux:m1", of(managed(), json!({})));
    b.run("old-and-silent", "darkmux:m1", json!({ "hardware": null }));
    b.run("on-an-endpoint", "m1", of(json!({ "from": "endpoint", "endpoint": "splash" }), json!({})));
    b.run("by-tensorfold", "darkmux:m1", of(managed(), engine("tensorfold")));
    b.run("with-flags", "darkmux:m1", of(managed(), args(json!(["--flash-attn"]))));
    b.run("in-docker", "darkmux:m1", of(managed(), json!({ "isolation": { "sandbox": "docker" } })));
    b.run("on-another-mac", "darkmux:m1", of(managed(), json!({ "hardware": { "chip": "Apple M1", "ram_gb": 8 } })));
    let built = gathered(&b, &[shared]);
    assert_eq!(counts(&built, 0), [2, 0, 0], "{:?}", built.notes);

    let endpoint = |id: &str| of(json!({ "from": "endpoint", "endpoint": id }), json!({}));
    let (one, two) = (b.run("x", "m1", endpoint("rec")), b.run("y", "m1", endpoint("splash")));
    let built = gathered(&b, &[one, two]);
    assert_eq!(built.bundle["unshared"]["setups"].as_array().unwrap().len(), 2);
    assert_eq!((counts(&built, 0), counts(&built, 1)), ([0, 0, 0], [1, 0, 0]), "{:?}", built.notes);
}

#[test]
fn flint_serves_every_model_under_one_name_and_the_profile_tells_them_apart() {
    let b = bench();
    let of = |model: &str| with(json!({ "model_hardware": [{ "model": model, "from": "managed", "hardware": "submitting-machine" }] }));
    let shared = b.run("a", "flint", of("m1"));
    b.run("same", "flint", of("m1"));
    b.run("another-model", "flint", of("m2"));
    assert_eq!(counts(&gathered(&b, &[shared]), 0), [1, 0, 0]);
}
