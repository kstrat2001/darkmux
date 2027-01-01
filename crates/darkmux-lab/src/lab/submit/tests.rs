//! `golden/site_bundle_v4.json` is what darklyenergized's `lab_run.ts` wrote for these inputs and its
//! `parseBundle` accepted: a change on either side that drifts from the other fails here. Why: #3350.

use super::*;
use serde_json::json;
use std::process::Command;

fn golden() -> Value {
    serde_json::from_str(include_str!("golden/site_bundle_v3.json")).unwrap()
}

fn manifest() -> Value {
    json!({
        "ok": true, "profile": "p",
        "verify": { "passed": true, "details": "pytest: 14 passed in /Users/kain/x", "work_gate": {
            "baseline_test_count": 10, "tests_total": 14, "tests_passed": 14, "tests_added": 4, "tests_failed": 0,
            "sandbox_changed": true, "coverage_pct": 91.234, "coverage_min_pct": 80, "command_passed": true,
            "forced_failure_reason": null } },
        "fixture": { "source_path": "/x", "baseline_hash": "b" },
    })
}

fn stats() -> Value {
    json!({
        "run": "r", "model": "darkmux:qwen3-coder-30b", "verify": "pass", "ok": true,
        "started_at_unix_ms": 1_761_120_000_123u64, "active_ms": 123_456, "tok_per_s": 41.27, "verify_ungated": false,
        "wall_ms": 150_049, "rest_ms": 26_593, "turns": 12, "tool_calls_total": 30, "tool_calls_failed": 2,
        "completion_tokens": 9000, "reasoning_tokens": 3000, "samples_busy": 40, "pkg_w_busy": 31.26,
        "cpu_w_busy": 5.04, "gpu_w_busy": 24.95, "gpu_duty_pct": 87.5, "pkg_j_per_1k_tokens": 410.33,
        "mem_pct_busy_max": 62, "thermal_states_busy": { "nominal": 38, "fair": 2, "Bad": 1 },
        "cpu_speed_limit_min": 100, "throttled_samples": 0,
        "compactions": 2, "context_peak_tokens": 48_211, "first_token_ms_median": 1_840,
        "first_token_ms_max": 9_120, "decode_tok_per_s": 58.44,
        "checks": { "all_streams_billed": true },
    })
}

pub(super) fn stack() -> Stack {
    Stack {
        chip: Some("Apple M5 Max".into()),
        ram_gb: Some(128),
        accelerator: Some("Metal".into()),
        os: Some("macOS 26.1".into()),
        engine: Some("LM Studio".into()),
        engine_backend: Some("MLX".into()),
        engine_version: Some("mlx-llm 1.13.1".into()),
        model: Some("qwen3-coder-30b".into()),
        weights_hash: None,
        quant: Some("4bit".into()),
        context_length: Some(65_536),
        cpu_cores: vec![("Super".into(), 6), ("Performance".into(), 12)],
        gpu_cores: Some(40),
        model_id: Some("Mac17,7".into()),
        hardware: darkmux_types::Hardware::SubmittingMachine,
        served_model: None,
        effort: None,
    }
}

/// JavaScript writes `150` where serde writes `150.0`.
fn same(a: &Value, b: &Value, at: &str) {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => assert_eq!(x.as_f64(), y.as_f64(), "{at}"),
        (Value::Object(x), Value::Object(y)) => {
            assert_eq!(x.keys().collect::<BTreeSet<_>>(), y.keys().collect::<BTreeSet<_>>(), "{at}: keys");
            for (k, v) in x {
                same(v, &y[k], &format!("{at}.{k}"));
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            assert_eq!(x.len(), y.len(), "{at}: length");
            x.iter().zip(y).enumerate().for_each(|(i, (p, q))| same(p, q, &format!("{at}[{i}]")));
        }
        _ => assert_eq!(a, b, "{at}"),
    }
}

#[test]
fn the_bundle_is_the_one_the_site_writes_and_accepts() {
    let g = golden();
    assert_eq!(g["ok"], true, "the site's parser accepted its own bundle");
    let ran_by = RanBy { version: Some("5.4.0".into()), commit: Some("abc1234".into()), build: Some("release".into()) };
    let run = bundle_run("pepper-grinder-p-1761120000-1", &manifest(), &stats(), &ran_by, &stack(), &[]);
    let bundle = assemble(
        "kstrat2001/pepper-grinder",
        &"a".repeat(40),
        &json!({ "name": "pepper-grinder", "version": "2.0", "verify_command": "pytest" }),
        vec![run],
    )
    .unwrap();
    same(&bundle, &g["bundle"], "bundle");
}

/// Why: #3350.
#[test]
fn a_structured_output_bundle_is_the_one_the_site_writes_and_accepts() {
    let g: Value = serde_json::from_str(include_str!("golden/site_bundle_v4.json")).unwrap();
    assert_eq!(g["ok"], true, "the site's parser accepted its own bundle");
    let mut m = manifest();
    m["verify"] = json!({"passed": false, "details": "7/8 fields in /Users/kain/x",
        "fields_correct": 7, "fields_expected": 8, "fields_missed": ["hours"]});
    m["max_completion_tokens"] = json!(2048);
    m.as_object_mut().unwrap().remove("fixture");
    let mut st = stats();
    st["verify"] = json!("fail");
    let ran_by = RanBy { version: Some("5.4.0".into()), commit: Some("abc1234".into()), build: Some("release".into()) };
    let run = bundle_run("biz-scrape-easy-p-1761120000-1", &m, &st, &ran_by, &stack(), &[]);
    let fixture = json!({ "name": "biz-scrape-fixture", "version": "1.0", "satisfies": "biz-scrape-easy@1.0" });
    let bundle = assemble("kstrat2001/biz-scrape-fixture", &"a".repeat(40), &fixture, vec![run]).unwrap();
    same(&bundle, &g["bundle"], "bundle");
}

/// Why: #3350.
#[test]
fn format_4_only_when_a_run_carries_what_it_added() {
    let mut m = manifest();
    m["verify"] = json!({"passed": true, "details": "d", "fields_correct": 2, "fields_expected": 2, "fields_missed": []});
    let structured = bundle_run("r", &m, &stats(), &RanBy::default(), &stack(), &[]);
    let plain = bundle_run("q", &manifest(), &stats(), &RanBy::default(), &stack(), &[]);
    let fixture = json!({ "name": "biz", "version": "1.0" });
    let four = assemble("kstrat2001/biz", &"a".repeat(40), &fixture, vec![structured, plain.clone()]).unwrap();
    assert_eq!(four["formatVersion"], 4);
    assert!(four["runs"][1]["stack"].get("maxCompletionTokens").is_some_and(Value::is_null), "the other run says null");
    let three = assemble("kstrat2001/biz", &"a".repeat(40), &fixture, vec![plain]).unwrap();
    assert_eq!(three["formatVersion"], 3, "nothing format 4 added: still format 3");
    assert!(three["runs"][0]["stack"].get("maxCompletionTokens").is_none());
    assert!(three["runs"][0]["detail"]["verify"].get("fieldsExpected").is_none());
}

/// Why: #3386.
#[test]
fn format_6_only_when_a_run_carries_criteria() {
    let mut m = manifest();
    m["verify"] = json!({"passed": false, "details": "d", "grade": {"passed": false, "checks": [],
        "criteria": [{"id": "raw-body", "passed": false}, {"id": "timestamp-tolerance", "passed": true}]}});
    let mut graded = bundle_run("r", &m, &stats(), &RanBy::default(), &stack(), &[]);
    graded["workloadPath"] = json!("eval/workloads/w.json");
    graded["workloadSha256"] = json!("b".repeat(64));
    let mut plain = bundle_run("q", &manifest(), &stats(), &RanBy::default(), &stack(), &[]);
    plain["workloadPath"] = json!("eval/workloads/w.json");
    plain["workloadSha256"] = json!("b".repeat(64));
    let fixture = json!({ "name": "webhook-forgery", "version": "1.2" });
    let six = assemble("kstrat2001/webhook-forgery-eval", &"a".repeat(40), &fixture, vec![graded, plain.clone()]).unwrap();
    assert_eq!(six["formatVersion"], 6);
    assert_eq!(
        six["runs"][0]["criteria"],
        json!([{"id": "raw-body", "passed": false}, {"id": "timestamp-tolerance", "passed": true}])
    );
    assert!(six["runs"][1]["criteria"].is_null(), "the other run says null");
    let five = assemble("kstrat2001/webhook-forgery-eval", &"a".repeat(40), &fixture, vec![plain]).unwrap();
    assert_eq!(five["formatVersion"], 5, "no criteria: still format 5");
    assert!(five["runs"][0].get("criteria").is_none());
}

/// Why: #3350.
#[test]
fn a_fields_count_that_does_not_add_up_is_left_out() {
    let detail = |c: Value, e: Value, m: Value| {
        let v = json!({"passed": false, "fields_correct": c, "fields_expected": e, "fields_missed": m});
        let d = verify_detail_from(&json!({ "verify": v }), &[]);
        (d["fieldsCorrect"].clone(), d["fieldsExpected"].clone(), d["fieldsMissed"].clone())
    };
    assert_eq!(detail(json!(7), json!(8), json!(["hours"])), (json!(7), json!(8), json!(["hours"])));
    let null = (Value::Null, Value::Null, Value::Null);
    for (c, e, m) in [
        (json!(9), json!(8), json!([])),
        (json!(0), json!(0), json!([])),
        (json!(6), json!(8), json!(["hours"])),
        (json!(6), json!(8), json!(["hours", "hours"])),
        (json!(7), json!(8), json!(["/Users/kain/x"])),
        (json!(7), json!(8), Value::Null),
    ] {
        assert_eq!(detail(c.clone(), e.clone(), m.clone()), null, "{c} {e} {m}");
    }
}

#[test]
fn the_weights_hash_is_the_sites() {
    let files = vec![
        ("model-00002.safetensors".to_string(), "b".repeat(64)),
        ("config.json".to_string(), "c".repeat(64)),
        ("Z/\u{e9}.gguf".to_string(), "d".repeat(64)),
    ];
    assert_eq!(weights_hash_of(&files).as_deref(), golden()["weights"].as_str());
    assert_eq!(weights_hash_of(&[]), None);
}

#[test]
fn paths_are_found_as_the_site_finds_them() {
    let cases = ["/Users/kain", "C:\\x", "file:///a", "%2FUsers%2Fk", "~/x", "pytest ok", "50/50 passed", "a\\\\b"];
    let want: Vec<bool> = golden()["paths"].as_array().unwrap().iter().map(|v| v.as_bool().unwrap()).collect();
    assert_eq!(cases.iter().map(|c| looks_like_path(c)).collect::<Vec<_>>(), want);
    let mut found = Vec::new();
    paths_in(&json!({"a": ["ok", "/home/me"], "/tmp/x": 1}), "b", &mut found);
    found.sort();
    assert_eq!(found, vec!["b./tmp/x", "b.a[1]"]);
}

#[test]
fn a_rate_over_part_of_the_generation_is_not_quoted() {
    let mut s = stats();
    s["checks"]["all_streams_billed"] = json!(false);
    let run = bundle_run("r", &manifest(), &s, &RanBy::default(), &stack(), &[]);
    assert_eq!(run["tokensPerSecond"], Value::Null);
    assert_eq!(run["darkmuxVersion"], Value::Null);
    s["decode_tok_per_s"] = json!(80.0);
    assert_eq!(detail_from(&manifest(), &s, &[], darkmux_types::Hardware::SubmittingMachine)["decodeTokensPerSecond"], Value::Null);
    s["checks"]["all_streams_billed"] = json!(true);
    assert_eq!(detail_from(&manifest(), &s, &[], darkmux_types::Hardware::SubmittingMachine)["decodeTokensPerSecond"], json!(80.0));
}

#[test]
fn host_figures_need_busy_samples() {
    let mut s = stats();
    s["samples_busy"] = json!(0);
    let d = detail_from(&manifest(), &s, &[], darkmux_types::Hardware::SubmittingMachine);
    for k in ["packageWatts", "gpuWatts", "thermalStates", "throttledSamples"] {
        assert_eq!(d[k], Value::Null, "{k}");
    }
    assert_eq!(d["turns"], 12, "work figures stay");
}

#[test]
fn refusals_name_why() {
    let m = manifest();
    let s = stats();
    assert_eq!(refusal_for(&m, &s), None);
    assert_eq!(end_refusal(&Ending::Finished, &m, &json!({})).as_deref(), Some("it never reached a model"));
    let broke = Ending::of(&EndRecord { result: Some("escalation_empty_tool_calls".into()), ..Default::default() });
    assert_eq!(end_refusal(&broke, &json!({}), &s), None, "a fail needs no verdict");
    assert_eq!(end_refusal(&broke, &m, &json!({})).as_deref(), Some("it never reached a model"));
    let mut no_verdict = m.clone();
    no_verdict["verify"] = json!("pass");
    assert_eq!(refusal_for(&no_verdict, &s), Some("it has no verdict to share"));
    let mut ungated = s.clone();
    ungated["verify_ungated"] = json!(true);
    assert_eq!(refusal_for(&m, &ungated), Some("it passed before the work gate existed"));
    let mut failed = m.clone();
    failed["verify"]["passed"] = json!(false);
    assert_eq!(refusal_for(&failed, &s), None, "a failed run is a result too");
    assert!(!passed_from(&failed));
}

/// Why: #3776.
#[test]
fn a_verdict_of_another_grader_is_refused() {
    let b = bench();
    let graded = |extra: Value| {
        let mut grade = json!({"passed": true, "checks": [], "grader_sha256": "ab"});
        grade.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({"verify": {"passed": true, "details": "d", "grade": grade}})
    };
    let machine = b.machine(Some(b.provenance()));
    let other = b.run("other", "darkmux:m1", graded(json!({"regraded_because": "a better suite"})));
    let e = b.gather(&machine, &[other], &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("other: its verdict is another grader's than the run's own") && e.contains("a better suite"), "{e}");
}

/// Why: #3775.
#[test]
#[serial_test::serial]
fn a_run_the_loop_verb_changed_is_refused_by_what_it_changed() {
    let b = bench();
    let run = b.run("r1", "darkmux:m1", json!({"loop_changes": ["injected context", "context-window"]}));
    let err = format!("{:#}", b.gather(&b.machine(Some(b.provenance())), &[run], &Stated::default()).unwrap_err());
    assert!(err.contains("r1: `darkmux lab loop` changed its injected context, context-window"), "{err}");
    assert!(err.contains("Run it with `darkmux lab run`"), "{err}");
    let m = |v: Value| loop_changed(&json!({"loop_changes": v}));
    assert_eq!((loop_changed(&json!({})), m(Value::Null), m(json!([]))), (None, None, None));
    assert!(m(json!("odd")).is_some(), "a mark it cannot read is still a mark");
}

#[test]
fn the_commit_is_the_one_checked_out_through_the_runs() {
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    // Newest first, as the reflog prints.
    let reflog = format!("{b} HEAD@{{2000}}\n{a} HEAD@{{1000}}\n");
    assert_eq!(commit_at_time(&reflog, 1_500_000, 1_900_000), Ok(a.clone()));
    assert_eq!(commit_at_time(&reflog, 2_100_000, 2_100_000), Ok(b.clone()));
    assert!(commit_at_time(&reflog, 1_500_000, 2_100_000).unwrap_err().contains("moved between"));
    assert!(commit_at_time(&reflog, 500_000, 600_000).unwrap_err().contains("--commit"));
    // The ends agree; the middle run did not run on a. Why: #3356.
    let away_and_back = format!("{a} HEAD@{{3000}}\n{b} HEAD@{{2000}}\n{a} HEAD@{{1000}}\n");
    assert!(commit_at_time(&away_and_back, 1_500_000, 3_500_000).unwrap_err().contains("moved between"));
    let again = format!("{a} HEAD@{{2000}}\n{a} HEAD@{{1000}}\n");
    assert_eq!(commit_at_time(&again, 1_500_000, 2_500_000), Ok(a.clone()));
    // Why: #3356.
    let reflog_a = format!("{a} HEAD@{{1000}}\n");
    assert_eq!(commit_through(&reflog_a, &[Some(1_500_000), Some(1_600_000)]).unwrap(), a);
    let err = commit_through(&reflog_a, &[Some(1_500_000), None]).unwrap_err().to_string();
    assert!(err.contains("--commit"), "{err}");
}

#[test]
fn facts_hold_only_when_they_changed_before_the_run() {
    assert_eq!(as_of_run(Some(1), Some(10), Some(20)), Some(1));
    assert_eq!(as_of_run(Some(1), Some(30), Some(20)), None);
    assert_eq!(as_of_run(Some(1), None, Some(20)), None);
    assert_eq!(as_of_run::<u8>(None, Some(10), Some(20)), None);
}

#[test]
fn small_readings() {
    assert_eq!(model_id_from(Some("darkmux:qwen")).as_deref(), Some("qwen"));
    assert_eq!(model_id_from(Some("darkmux:")), None);
    assert_eq!(repo_from_remote("git@github.com:kstrat2001/pepper-grinder.git").as_deref(), Some("kstrat2001/pepper-grinder"));
    assert_eq!(repo_from_remote("https://github.com/o/r").as_deref(), Some("o/r"));
    assert_eq!(repo_from_remote("https://gitlab.com/o/r"), None);
    assert!(is_model_file("model-00001-of-00004.safetensors") && is_model_file("tokenizer.json"));
    assert!(!is_model_file("verified.json") && !is_model_file("README.md"));
    assert_eq!(iso_utc(1_761_120_000_123), "2025-10-22T08:00:00.123Z");
    assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
}

#[test]
fn a_long_summary_is_cut_to_what_the_site_takes() {
    let long = "x".repeat(600);
    let cut = shareable(Some(&json!(long)), 500, &[]);
    assert_eq!(cut.as_str().unwrap().chars().count(), 500);
    assert!(cut.as_str().unwrap().ends_with('\u{2026}'));
}

#[test]
fn the_fixture_is_read_at_the_commit_not_as_it_is_now() {
    let tmp = tempfile::TempDir::new().unwrap();
    let d = tmp.path();
    let _ = git(d, &["init", "-q"]);
    std::fs::write(d.join(".fixture.json"), r#"{"name":"pepper-grinder","version":"2.0"}"#).unwrap();
    let _ = git(d, &["add", "."]);
    let _ = git(d, &["commit", "-qm", "one"]);
    let first = String::from_utf8(Command::new("git").arg("-C").arg(d).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap();
    std::fs::write(d.join(".fixture.json"), r#"{"name":"pepper-grinder","version":"3.0"}"#).unwrap();
    let _ = git(d, &["commit", "-qam", "two"]);
    let _ = git(d, &["remote", "add", "origin", "git@github.com:kstrat2001/pepper-grinder.git"]);

    let (repo, sha, manifest) = fixture_at(d, &[], Some(&first.trim()[..10])).unwrap();
    assert_eq!(repo, "kstrat2001/pepper-grinder");
    assert_eq!(sha, first.trim(), "a short commit is read as the full one");
    assert_eq!(manifest["version"], "2.0");

    std::fs::write(d.join("stray.txt"), "x").unwrap();
    assert!(fixture_at(d, &[], Some(first.trim())).unwrap_err().to_string().contains("uncommitted"));
    std::fs::remove_file(d.join("stray.txt")).unwrap();
    assert!(fixture_at(d, &[], None).unwrap_err().to_string().contains("no start time"));
    assert!(fixture_at(d, &[], Some("deadbeef")).unwrap_err().to_string().contains("no commit"));
}

#[test]
fn weights_are_the_model_files_under_the_folder() {
    let tmp = tempfile::TempDir::new().unwrap();
    let d = tmp.path();
    std::fs::create_dir(d.join("sub")).unwrap();
    for f in ["config.json", "sub/model.safetensors", ".hidden.safetensors", "verified.json"] {
        std::fs::write(d.join(f), f).unwrap();
    }
    let mut rel: Vec<String> = model_files(d).unwrap().iter().map(|f| rel_path(d, f)).collect();
    rel.sort();
    assert_eq!(rel, vec!["config.json", "sub/model.safetensors"]);
    let one = d.join("config.json");
    assert_eq!(rel_path(&one, &model_files(&one).unwrap()[0]), "config.json", "one file is named by itself");
}

#[test]
fn what_the_site_would_refuse_is_refused_here() {
    let ran_by = RanBy { version: Some("5.4.0".into()), commit: Some("abc1234".into()), build: Some("release".into()) };
    let good = bundle_run("r1", &manifest(), &stats(), &ran_by, &stack(), &[]);
    let fixture = json!({ "name": "pepper-grinder", "version": 2.0 });
    let ok = assemble("kstrat2001/pepper-grinder", &"a".repeat(40), &fixture, vec![good.clone()]).unwrap();
    assert_eq!(site_refusals(&ok), Vec::<String>::new());
    assert_eq!(ok["fixture"]["version"], "2", "a number version reads as the site's JavaScript writes it");

    let mut vm = stack();
    vm.chip = Some("Apple M2 (Virtual)".into());
    vm.quant = Some("q".repeat(41));
    vm.cpu_cores = (0..5).map(|i| (if i == 0 { "super core".to_string() } else { "Performance".to_string() }, 4)).collect();
    vm.gpu_cores = Some(5000);
    vm.model_id = Some("kains-macbook".into());
    let bad_ran = RanBy { version: Some("5.4.0 beta".into()), ..Default::default() };
    let bad = bundle_run("r2", &manifest(), &stats(), &bad_ran, &vm, &[]);
    let both = assemble("kstrat2001/pepper-grinder", &"a".repeat(40), &fixture, vec![bad, good.clone(), good]).unwrap();
    let refused = site_refusals(&both);
    for want in [
        "runs[0].stack.chip",
        "runs[0].stack.quant",
        "runs[0].stack.cpuCores: expected 1 to 4",
        "runs[0].stack.cpuCores[0].cluster",
        "runs[0].stack.gpuCores: outside",
        "runs[0].stack.modelId",
        "runs[0].darkmuxVersion",
        "runs[2]: the same run twice",
    ] {
        assert!(refused.iter().any(|r| r.starts_with(want)), "{want} in {refused:?}");
    }
}

/// Why: #3860.
#[test]
fn an_official_images_library_namespace_is_not_a_path() {
    for image in ["docker.io/library/node:24-bookworm", "registry-1.docker.io/library/python:3.13-slim"] {
        assert!(!looks_like_path(image), "{image}");
    }
    for path in ["/Library/Caches/x", "see /library/x", "file:/Library/x", "\"/Library\"", "/Users/kain/Library"] {
        assert!(looks_like_path(path), "{path}");
    }
}

#[test]
fn a_word_boundary_is_ascii_as_in_javascript() {
    assert!(looks_like_path("see /var\u{e9}"), "the site reads é as a boundary");
}


use darkmux_profiles::engine::ModelProvenance;

pub(super) struct Bench {
    pub(super) root: tempfile::TempDir,
    pub(super) fixture: PathBuf,
    pub(super) flows: PathBuf,
    pub(super) weights: PathBuf,
    /// A minute from now, so the fixture commit and the weights are older.
    pub(super) start: u64,
}

pub(super) fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(super) const WORKLOAD_DOC: &[u8] = br#"{"workload":{"id":"pg"}}"#;

fn profile_model(json: Value) -> darkmux_types::ProfileModel {
    registry_of(json).unwrap().profiles["p"].models[0].clone()
}

/// A profile `p` of one model, with the endpoints these tests name.
pub(super) fn registry_of(model: Value) -> Option<darkmux_types::ProfileRegistry> {
    let mut registry: darkmux_types::ProfileRegistry = serde_json::from_value(json!({
        "profiles": {"p": {"models": [model]}},
        "endpoints": {"claude": {"url": "https://api.anthropic.com/v1"}, "by-url": {"url": "https://tok@api.anthropic.com/v1"},
            "studio": {"url": "http://studio.local:8080/v1", "hardware": "unknown"},
            "tf": {"managed": "tensorfold", "port": 8091}, "fl": {"managed": "flint", "port": 8092},
            "spoof": {"url": "https://api%2eanthropic.com/v1", "hardware": "submitting-machine"}}}))
    .unwrap();
    registry.materialize_endpoints();
    Some(registry)
}

pub(super) fn bench() -> Bench {
    bench_with(&[])
}

pub(super) fn bench_with(docs: &[(&str, &[u8])]) -> Bench {
    let root = tempfile::tempdir().unwrap();
    let fixture = root.path().join("fixture");
    std::fs::create_dir(&fixture).unwrap();
    git(&fixture, &["init", "-q"]);
    std::fs::write(
        fixture.join(".fixture.json"),
        r#"{"name":"pepper-grinder","version":"2.0","satisfies":"pg@2.0","eval_dir":"eval"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(fixture.join("eval/workloads")).unwrap();
    std::fs::write(fixture.join("eval/workloads/pg.json"), WORKLOAD_DOC).unwrap();
    for (path, text) in docs {
        std::fs::create_dir_all(fixture.join(path).parent().unwrap()).unwrap();
        std::fs::write(fixture.join(path), text).unwrap();
    }
    git(&fixture, &["add", "."]);
    git(&fixture, &["commit", "-qm", "fixture"]);
    git(&fixture, &["remote", "add", "origin", "https://github.com/kstrat2001/pepper-grinder.git"]);
    let flows = root.path().join("flows");
    std::fs::create_dir(&flows).unwrap();
    let weights = root.path().join("weights");
    std::fs::create_dir_all(weights.join("sub")).unwrap();
    std::fs::write(weights.join("model.safetensors"), b"tensor bytes").unwrap();
    std::fs::write(weights.join("sub").join("config.json"), b"{}").unwrap();
    std::fs::write(weights.join(".hidden.safetensors"), b"left out").unwrap();
    std::fs::write(weights.join("README.md"), b"not a model file").unwrap();
    let start = mtime_ms(&weights.join("model.safetensors")).unwrap() + 60_000;
    Bench { root, fixture, flows, weights, start }
}

impl Bench {
    /// Of the clone a run would work in, as `lab run` takes it.
    fn cloned_hash(&self) -> String {
        let clone = self.root.path().join("clone");
        let _ = std::fs::remove_dir_all(&clone);
        self.clone_to(&clone);
        crate::lab::sandbox_hash::hash_sandbox_dir(&clone).unwrap()
    }

    pub(super) fn clone_to(&self, at: &Path) {
        let left_out = [crate::lab::artifact_dirs::RUN_ARTIFACT_DIRS, &["eval"]].concat();
        crate::lab::cow_clone::cow_clone_dir_excluding(&self.fixture, at, &left_out).unwrap();
    }

    /// What a run of `doc` at this checkout records.
    pub(super) fn fixture_record(&self, path: &str, doc: &[u8]) -> Value {
        json!({"source_path": self.fixture.display().to_string(),
            "baseline_hash": self.cloned_hash(),
            "eval_dir": "eval", "workload_path": path, "workload_sha256": sha256::hex(doc), "eval_inputs": {}})
    }

    pub(super) fn run(&self, name: &str, model: &str, extra: Value) -> String {
        let dir = self.root.path().join("runs").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let trajectory = [
            json!({"type": "dispatch.start", "ts": self.start, "model": model}),
            json!({"type": "dispatch.complete", "ts": self.start + 10_000, "result": "stop", "wall_ms": 10_000}),
        ];
        std::fs::write(dir.join("trajectory.jsonl"), trajectory.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        std::fs::write(dir.join("lifecycle.json"), json!({"session_id": name}).to_string()).unwrap();
        let mut manifest = json!({
            "ok": true, "session_id": name, "profile": "p",
            "verify": {"passed": true, "details": "ok"},
            "fixture": self.fixture_record("eval/workloads/pg.json", WORKLOAD_DOC),
            "os": "Omarchy (Arch Linux ARM)", "n_ctx": 65_536,
            "darkmux": {"version": "5.4.0", "commit": "c".repeat(40), "build": "dev"},
            "hardware": {"chip": "Apple M2", "ram_gb": 8, "accelerator": "Vulkan",
                "cpu_cores": [{"cluster": "Performance", "cores": 4}, {"cluster": "Efficiency", "cores": 4}]},
        });
        for (k, v) in extra.as_object().unwrap() {
            manifest[k] = v.clone();
        }
        std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
        dir.display().to_string()
    }

    /// Puts an event at the end of what the run recorded.
    pub(super) fn records(&self, run: &str, event: Value) {
        let path = Path::new(run).join("trajectory.jsonl");
        let held = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{held}{event}\n")).unwrap();
    }

    pub(super) fn provenance(&self) -> ModelProvenance {
        ModelProvenance {
            backend: Some("MLX".into()),
            quant: Some("4bit".into()),
            weights_path: Some(self.weights.clone()),
            runtime: Some("mlx-llm 1.13.1".into()),
            runtime_installed_at_ms: Some(0),
        }
    }

    /// Another machine than the one the runs recorded, so a value read here instead of from the run shows.
    pub(super) fn machine(&self, provenance: Option<ModelProvenance>) -> Machine {
        Machine {
            here: RunHardware { chip: Some("Apple M4 Max".into()), ram_gb: Some(64), ..Default::default() },
            provenance: Box::new(move |m| (m == "m1").then(|| provenance.clone()).flatten()),
            folder_of: Box::new(|_, _| None),
            identifying: Vec::new(),
            registry: None,
            ledger: unshared::Ledger { runs_dir: self.root.path().join("runs"), site: DEFAULT_SITE.into() },
        }
    }

    pub(super) fn gather(&self, machine: &Machine, runs: &[String], stated: &Stated) -> Result<(Built, Vec<String>)> {
        let mut said = Vec::new();
        let built = gather_on(machine, runs, stated, &self.flows, &mut |s| said.push(s.to_string()))?;
        Ok((built, said))
    }
}

#[test]
fn gather_reads_the_runs_the_fixture_and_the_machine() {
    let b = bench();
    let runs = vec![
        b.run("r1", "darkmux:m1", json!({})),
        b.run("r2", "darkmux:m1", json!({"verify": {"passed": false, "details": "1 failed"},
            "darkmux": {"version": "5.3.0", "commit": "a".repeat(40), "build": "release"}})),
    ];
    let (built, said) = b.gather(&b.machine(Some(b.provenance())), &runs, &Stated::default()).unwrap();
    let sha = git(&b.fixture, &["rev-parse", "HEAD"]);
    assert_eq!(built.fixture, format!("kstrat2001/pepper-grinder@{} (pepper-grinder 2.0)", &sha[..7]));
    assert_eq!(built.bundle["fixture"]["commitSha"], sha);
    assert_eq!(said.len(), 1, "one model's weights are hashed once: {said:?}");
    let r1 = &built.bundle["runs"][0];
    let stack = &r1["stack"];
    assert_eq!(stack["chip"], "Apple M2");
    assert_eq!(stack["os"], "Omarchy (Arch Linux ARM)");
    assert_eq!(stack["engine"], "LM Studio");
    assert_eq!(stack["engineBackend"], "MLX");
    assert_eq!(stack["engineVersion"], "mlx-llm 1.13.1");
    assert_eq!(stack["quant"], "4bit");
    assert_eq!(stack["model"], "m1");
    assert_eq!(stack["contextLength"], 65_536, "the window the run recorded");
    assert_eq!(stack["cpuCores"], json!([{"cluster": "Performance", "cores": 4}, {"cluster": "Efficiency", "cores": 4}]));
    assert_eq!((&stack["gpuCores"], &stack["modelId"]), (&Value::Null, &Value::Null), "what the machine does not say stays null");
    let files = [
        ("model.safetensors".to_string(), sha256::hex(b"tensor bytes")),
        ("sub/config.json".to_string(), sha256::hex(b"{}")),
    ];
    assert_eq!(stack["weightsHash"].as_str(), weights_hash_of(&files).as_deref(), "hidden and non-model files left out");
    assert_eq!((r1["darkmuxVersion"].as_str(), r1["darkmuxBuild"].as_str()), (Some("5.4.0"), Some("dev")), "as the run recorded");
    let r2 = &built.bundle["runs"][1];
    assert_eq!((r2["darkmuxVersion"].as_str(), r2["darkmuxBuild"].as_str()), (Some("5.3.0"), Some("release")), "the manifest's own record wins");
    assert_eq!(r2["passed"], false);
    assert!(built.notes[0].starts_with("r1: passed, m1; not reported: gpuCores, modelId, kvCacheDtype"), "{}", built.notes[0]);
    assert!(built.notes[1].starts_with("r2: failed, m1"), "{}", built.notes[1]);
}

/// Why: #3372.
#[test]
fn a_recorded_os_the_site_does_not_take_stays_null() {
    let b = bench();
    let runs = vec![b.run("r1", "darkmux:m1", json!({"os": "Arch Linux"}))];
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &runs, &Stated::default()).unwrap();
    assert_eq!(built.bundle["runs"][0]["stack"]["os"], Value::Null);
    assert!(built.notes[0].contains("os is not in the form the site takes (Arch Linux)"), "{}", built.notes[0]);
}

/// Why: #1257, #3320. An old run goes out in a format today's site reads, which must name a machine.
#[test]
fn an_old_run_is_shared_in_an_old_format_and_the_submitter_is_told_what_it_cannot_say() {
    let b = bench();
    let old = json!({"hardware": null, "os": null, "n_ctx": null, "darkmux": null});
    let run = b.run("old", "darkmux:m1", old);
    let machine = b.machine(Some(b.provenance()));
    let (built, _) = b.gather(&machine, std::slice::from_ref(&run), &Stated::default()).unwrap();
    let r = &built.bundle["runs"][0];
    assert_eq!(built.bundle["formatVersion"], 5);
    assert_eq!((r["stack"]["chip"].as_str(), r["stack"]["ramGb"].as_u64()), (Some("Apple M4 Max"), Some(64)));
    for k in ["os", "contextLength"] {
        assert_eq!(r["stack"][k], Value::Null, "{k}");
    }
    assert!(r["darkmuxVersion"].is_null() && r.get(ran::READ_AT_SUBMIT).is_none() && r.get(ran::STATED).is_none(), "{r}");
    for why in ["did not record its OS", "did not record its context window", "did not record which darkmux ran it, and the evals site takes only a run that names its tagged release"] {
        assert!(built.notes[0].contains(why), "{why}: {}", built.notes[0]);
    }
    let unmarked = "old: the run did not record its machine, so this one is named as it is now; the run did not record its engine, so its engine, backend, engine version, quantization and weights are as of now: a format 5 bundle has no mark for that";
    assert!(built.notes.iter().any(|n| n == unmarked), "{:?}", built.notes);

    let typed = Stated { hardware: Some(SubmittingMachine), ..Default::default() };
    let (built, _) = b.gather(&machine, std::slice::from_ref(&run), &typed).unwrap();
    assert_eq!(built.bundle["formatVersion"], 5);
    let unmarked = "old: you stated machine; the run did not record its engine, so its engine, backend, engine version, quantization and weights are as of now: a format 5 bundle has no mark for that";
    assert!(built.notes.iter().any(|n| n == unmarked), "{:?}", built.notes);

    // Why: #1257. No site takes a version with no commit and build, which is all a user can type.
    let typed = Stated { darkmux_version: Some("5.3.0".into()), ..Default::default() };
    for run in [run.clone(), b.run("new", "darkmux:m1", json!({}))] {
        let e = b.gather(&machine, &[run], &typed).unwrap_err().to_string();
        assert!(e.contains("--darkmux-version cannot make a run shareable") && e.contains("darkmux 5.4 or later"), "{e}");
    }

    let mut linux = b.machine(Some(b.provenance()));
    linux.here.chip = Some("AMD Ryzen 9".into());
    assert!(b.gather(&linux, &[run], &Stated::default()).unwrap_err().to_string().contains("Apple Silicon results only"));
}

/// Why: #3999. The released darkmux shares one that only reached its turn limit, so this one does too, with its verdict.
#[test]
fn an_old_run_that_reached_its_turn_limit_keeps_its_format() {
    let b = bench();
    let run = b.run("old", "darkmux:m1", json!({}));
    let path = Path::new(&run).join("trajectory.jsonl");
    std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("\"stop\"", "\"max_turns\"")).unwrap();
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[run], &Stated::default()).unwrap();
    assert_eq!((&built.bundle["formatVersion"], &built.bundle["runs"][0]["passed"]), (&json!(5), &json!(true)));
    assert!(built.notes[0].contains("passed (it used all its turns)"), "{}", built.notes[0]);
}

#[test]
fn what_changed_after_the_run_is_left_out_and_said() {
    let b = bench();
    let runs = vec![b.run("r1", "darkmux:m1", json!({}))];
    let machine = b.machine(Some(ModelProvenance { runtime_installed_at_ms: Some(b.start + 1), ..b.provenance() }));
    let (built, _) = b.gather(&machine, &runs, &Stated::default()).unwrap();
    let r1 = &built.bundle["runs"][0];
    assert_eq!(r1["stack"]["engineVersion"], Value::Null);
    let note = &built.notes[0];
    assert!(note.contains("mlx-llm 1.13.1 may not be the runtime"), "{note}");

    let later = b.root.path().join("later.gguf");
    std::fs::write(&later, b"newer").unwrap();
    let machine = b.machine(Some(ModelProvenance { weights_path: Some(later), ..b.provenance() }));
    let runs = vec![b.run("r9", "darkmux:m1", json!({}))];
    std::fs::write(
        b.root.path().join("runs/r9/trajectory.jsonl"),
        format!("{}\n", json!({"type": "dispatch.start", "ts": 1_000, "model": "darkmux:m1"})),
    )
    .unwrap();
    let (built, _) = b.gather(&machine, &runs, &Stated { commit: Some(git(&b.fixture, &["rev-parse", "HEAD"])), ..Default::default() }).unwrap();
    let stack = &built.bundle["runs"][0]["stack"];
    assert_eq!((stack["weightsHash"].clone(), stack["quant"].clone()), (Value::Null, Value::Null));
    assert!(built.notes[0].contains("the weights changed after the run"), "{}", built.notes[0]);
}

#[test]
fn a_model_lm_studio_does_not_list_says_what_to_pass() {
    let b = bench();
    let runs = vec![b.run("r1", "darkmux:elsewhere", json!({}))];
    let (built, said) = b.gather(&b.machine(None), &runs, &Stated::default()).unwrap();
    assert!(said.is_empty(), "nothing to hash");
    let stack = &built.bundle["runs"][0]["stack"];
    assert_eq!((stack["engine"].clone(), stack["weightsHash"].clone()), (Value::Null, Value::Null));
    for why in ["LM Studio does not list this model (pass --engine)", "weights unknown (pass --weights-dir)"] {
        assert!(built.notes[0].contains(why), "{}", built.notes[0]);
    }
}

#[test]
fn what_the_operator_states_stands_in_for_what_the_machine_cannot_say() {
    let b = bench();
    let runs = vec![b.run("r1", "darkmux:flint", json!({"darkmux": null}))];
    let stated = Stated {
        engine: Some("rec".into()),
        engine_backend: Some("rec-metal".into()),
        engine_version: Some("0.9".into()),
        quant: Some("q8".into()),
        weights_dir: Some(b.weights.clone()),
        darkmux_version: None,
        commit: Some(git(&b.fixture, &["rev-parse", "--short", "HEAD"])),
        hardware: None,
    };
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &runs, &stated).unwrap();
    let r1 = &built.bundle["runs"][0];
    assert_eq!(r1["stack"]["engine"], "rec");
    assert_eq!(r1["stack"]["engineBackend"], "rec-metal");
    assert_eq!(r1["stack"]["engineVersion"], "0.9");
    assert_eq!(r1["stack"]["quant"], "q8");
    assert!(r1["stack"]["weightsHash"].is_string());
    assert_eq!(built.bundle["fixture"]["commitSha"], git(&b.fixture, &["rev-parse", "HEAD"]), "a stated short sha is resolved");
}

#[test]
fn gather_refuses_what_it_cannot_share() {
    let b = bench();
    let machine = b.machine(Some(b.provenance()));
    let err = |runs: &[String], stated: &Stated| b.gather(&machine, runs, stated).unwrap_err().to_string();
    let r1 = b.run("r1", "darkmux:m1", json!({}));
    assert!(err(&[], &Stated::default()).contains("name at least one lab run"));
    assert!(err(&[r1.clone(), r1.clone()], &Stated::default()).contains("named twice"));

    let gone = b.root.path().join("runs/gone").display().to_string();
    std::fs::create_dir_all(&gone).unwrap();
    let harness = b.run("harness", "darkmux:m1", json!({"ok": false}));
    std::fs::write(Path::new(&gone).join("lifecycle.json"), json!({"schema_version": "1.1", "run_id": "gone", "kind": "lab", "workload": "pg",
        "profile": "p", "started_at_ms": 1, "status": "error", "error": "the model server is unreachable"}).to_string()).unwrap();
    let e = err(&[gone, harness], &Stated::default());
    assert!(e.contains("gone: no manifest.json, so it ended before the eval ran: the model server is unreachable") && e.contains("harness: darkmux cannot tell what ended it"), "{e}");

    let empty = b.root.path().join("runs/empty");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(empty.join("manifest.json"), "{}").unwrap();
    assert!(err(&[empty.display().to_string()], &Stated::default()).contains("its numbers cannot be read"));

    let other = b.run("other", "darkmux:m1", json!({"fixture": {"source_path": "/elsewhere", "baseline_hash": "b"}}));
    assert!(err(&[r1.clone(), other], &Stated::default()).contains("one fixture checkout at a time"));
    let m2 = b.run("m2", "darkmux:m2", json!({}));
    let e = err(&[r1.clone(), m2], &Stated { quant: Some("4bit".into()), ..Default::default() });
    assert!(e.contains("describe one model; these runs used m1, m2"), "{e}");

    let bare = b.root.path().join("bare");
    std::fs::create_dir(&bare).unwrap();
    assert!(err(std::slice::from_ref(&r1), &Stated { weights_dir: Some(bare), ..Default::default() }).contains("no weights found for m1"));

    std::fs::write(b.fixture.join("dirty.txt"), "x").unwrap();
    assert!(err(&[r1], &Stated::default()).contains("uncommitted changes"));
}

#[test]
fn only_apple_silicon_results_are_taken() {
    assert!(refuse_other_chip("r", Some("Apple M5 Max")).is_ok());
    assert!(refuse_other_chip("r", None).is_ok(), "not recorded, so there is nothing to refuse it for");
    let b = bench();
    let run = b.run("xeon", "darkmux:m1", json!({"hardware": {"chip": "Intel(R) Xeon(R)"}}));
    let e = b.gather(&b.machine(None), &[run], &Stated::default()).unwrap_err().to_string();
    assert!(e.starts_with("xeon: ") && e.contains("this run ran on Intel(R) Xeon(R)"), "{e}");
}

#[test]
fn small_readers_say_none_rather_than_guess() {
    assert_eq!(build_word(darkmux_types::BuildKind::Release), "release");
    assert_eq!(build_word(darkmux_types::BuildKind::Dev), "dev");
    assert_eq!(fixture_field(&json!({"fixture": {"source_path": "/x"}}), "source_path").as_deref(), Some("/x"));
    assert_eq!(fixture_field(&json!({"fixture": {"source_path": 3}}), "source_path"), None);
    assert_eq!(fixture_field(&json!({}), "source_path"), None);
    assert_eq!(mtime_ms(Path::new("/no/such/file")), None);
    let mut all = stack();
    all.weights_hash = Some("h".into());
    assert_eq!(all.unreported(), vec!["kvCacheDtype"]);
    let none = Stack {
        chip: None,
        ram_gb: None,
        accelerator: None,
        os: None,
        engine: None,
        engine_backend: None,
        engine_version: None,
        model: None,
        weights_hash: None,
        quant: None,
        context_length: None,
        cpu_cores: Vec::new(),
        gpu_cores: None,
        model_id: None,
        hardware: darkmux_types::Hardware::Unknown,
        served_model: None,
        effort: None,
    };
    assert_eq!(none.unreported().len(), 14);
}

#[test]
fn a_fixture_version_reads_as_the_site_writes_it() {
    let version = |v: Value| assemble("o/r", &"a".repeat(40), &json!({"name": "f", "version": v}), vec![]).unwrap()["fixture"]["version"].clone();
    assert_eq!(version(Value::Null), "1.0", "no version reads as 1.0");
    assert_eq!(version(json!("2.1")), "2.1");
    assert_eq!(version(json!(3)), "3");
    assert_eq!(version(json!(2.5)), "2.5");
    assert_eq!(version(json!(true)), "true");
    assert_eq!(assemble("o/r", "a", &json!({"name": "f"}), vec![]).unwrap()["fixture"]["version"], "1.0");
    for nameless in [json!({}), json!({"name": "  "}), json!({"name": 3})] {
        assert!(assemble("o/r", "a", &nameless, vec![]).unwrap_err().to_string().contains("has no name"));
    }
}

#[test]
fn a_fixture_checkout_that_cannot_say_what_ran_is_refused() {
    let b = bench();
    let head = git(&b.fixture, &["rev-parse", "HEAD"]);
    let _ = git(&b.fixture, &["remote", "set-url", "origin", "https://gitlab.com/o/r.git"]);
    assert!(fixture_at(&b.fixture, &[], Some(&head)).unwrap_err().to_string().contains("not a GitHub repo"));
    let _ = git(&b.fixture, &["remote", "set-url", "origin", "https://github.com/o/r.git"]);
    std::fs::write(b.fixture.join(".fixture.json"), "not json").unwrap();
    let _ = git(&b.fixture, &["commit", "-qam", "broken"]);
    let broken = git(&b.fixture, &["rev-parse", "HEAD"]);
    assert!(fixture_at(&b.fixture, &[], Some(&broken)).unwrap_err().to_string().contains("reading the fixture's .fixture.json"));
    let _ = git(&b.fixture, &["rm", "-q", ".fixture.json"]);
    let _ = git(&b.fixture, &["commit", "-qm", "gone"]);
    let gone = git(&b.fixture, &["rev-parse", "HEAD"]);
    assert!(fixture_at(&b.fixture, &[], Some(&gone)).unwrap_err().to_string().contains("has no .fixture.json at"));
    let plain = b.root.path().join("not-a-checkout");
    std::fs::create_dir(&plain).unwrap();
    assert!(fixture_at(&plain, &[], Some(&head)).unwrap_err().to_string().contains("not a git checkout"));
}

#[test]
fn no_weights_where_there_is_no_folder() {
    assert_eq!(model_files(Path::new("/no/such/weights")), None);
}

#[test]
fn gather_here_refuses_before_it_reads_anything() {
    let err = gather(&[], &Stated::default(), DEFAULT_SITE, &mut |_| {}).unwrap_err().to_string();
    assert!(err.contains("name at least one lab run"), "{err}");
}

/// Why: #3346.
#[test]
fn nothing_that_identifies_the_machine_or_its_user_is_shared() {
    let b = bench();
    let serial = "C02XYZ123AB";
    let uuid = "00000000-0000-4000-8000-ABCDEF000009";
    let mut machine = b.machine(Some(b.provenance()));
    machine.identifying = vec![serial.into(), uuid.into(), "Kains-MacBook-Pro".into(), "kstrat2001".into(), "ab".into()];
    let runs = vec![
        b.run("r1", "darkmux:m1", json!({"verify": {"passed": true, "details": "ran on Kains-MacBook-Pro.local"}})),
        b.run("r2", "darkmux:m1", json!({"verify": {"passed": false, "details": "mail kain@example.com for the logs",
            "work_gate": {"forced_failure_reason": format!("board {serial} timed out")}}})),
        b.run("r3", "darkmux:m1", json!({"verify": {"passed": true, "details": "lab ab 3 of 5"}})),
    ];
    let (built, _) = b.gather(&machine, &runs, &Stated::default()).unwrap();
    let text = serde_json::to_string(&built.bundle["runs"]).unwrap();
    for gone in [serial, uuid, "Kains-MacBook-Pro", "kain@example.com"] {
        assert!(!text.contains(gone), "{gone} reached the bundle: {text}");
    }
    let verify = |i: usize| built.bundle["runs"][i]["detail"]["verify"].clone();
    assert_eq!((verify(0)["summary"].clone(), verify(1)["summary"].clone()), (Value::Null, Value::Null));
    assert_eq!(verify(1)["forcedFailureReason"], Value::Null);
    assert_eq!(verify(2)["summary"], "lab ab 3 of 5", "a two-letter name is too common to judge by");
    assert_eq!(built.bundle["fixture"]["repo"], "kstrat2001/pepper-grinder", "the fixture's public repo is shared as it is");

    let named = vec![b.run("r4", "darkmux:Kains-MacBook-Pro-model", json!({}))];
    let err = b.gather(&machine, &named, &Stated { engine: Some("LM Studio".into()), ..Default::default() }).unwrap_err().to_string();
    assert!(err.contains("identifies this machine or you") && err.contains("bundle.runs[0].stack.model"), "{err}");
    assert!(!err.contains("Kains-MacBook-Pro"), "the refusal never repeats the name: {err}");
}

#[test]
fn personal_text_is_an_email_an_address_or_a_uuid() {
    for yes in ["kain@example.com", "from 192.168.1.20", "a4:83:e7:0b:12:9f", "a4-83-e7-0b-12-9f", "fe80:0:0:0:a483:e7ff:fe0b:129f", "id 00000000-0000-4000-8000-ABCDEF000009"] {
        assert!(looks_personal(yes), "{yes}");
    }
    for no in ["mlx-llm 1.13.1", "14 of 14 passed", "qwen/qwen3.8-27b", "@decorator", "v5.4.0", "at 12:30:45", "std::fmt"] {
        assert!(!looks_personal(no), "{no}");
    }
}

#[test]
fn a_name_counts_as_a_whole_word_in_any_case() {
    let names = vec!["kain".to_string(), "macbook-dm-5".to_string(), "ab".to_string()];
    assert!(names_any("built by Kain today", &names));
    assert!(names_any("host MACBOOK-DM-5.local", &names));
    assert!(!names_any("the kainite crystal", &names), "inside a longer word");
    assert!(!names_any("ab ab ab", &names), "too short to judge by");
    assert!(!names_any("macbook-dm-50", &names));
    let mut found = Vec::new();
    names_in(&json!({"a": ["x", "kain"], "kain": 1}), "v", &names, &mut found);
    assert_eq!(found, vec!["v.a[1]".to_string(), "v.kain".to_string()]);
}

#[test]
fn the_user_is_named_by_login_home_folder_and_real_name_and_by_their_words() {
    let got = identifying_here(
        vec!["C02XYZ".into(), "Kain\u{2019}s MacBook Pro".into()],
        Some("kain".into()),
        Some("kain".into()),
        Some(PathBuf::from("/Users/kosterholt")),
        Some("Kain Osterholt".into()),
    );
    assert_eq!(
        got,
        ["C02XYZ", "Kain\u{2019}s MacBook Pro", "Kain", "kain", "kosterholt", "Kain Osterholt", "Osterholt"].map(String::from).to_vec()
    );
    assert!(identifying_here(Vec::new(), Some(" ".into()), None, None, None).is_empty());
    assert_eq!(name_words("lab-server_01.local"), vec!["lab".to_string(), "server".to_string()], "digits-only and product words are not names");
    // Free text has a plain apostrophe, macOS a curly one.
    assert!(names_any("built on Kain's MacBook Pro", &got));
}

/// Why: #3346.
#[test]
fn a_long_text_naming_the_machine_is_left_out_not_cut() {
    let names = vec!["Kains-MacBook-Pro".to_string()];
    let long = format!("{} Kains-MacBook-Pro", "x".repeat(492));
    assert_eq!(shareable(Some(&json!(long)), 500, &names), Value::Null);
    assert!(shareable(Some(&json!(long)), 500, &[]).as_str().is_some_and(|t| t.ends_with('\u{2026}')));
}

#[test]
fn the_git_user_name_is_what_git_printed_trimmed_or_nothing() {
    assert_eq!(user_name_from(true, b"Kain Osterholt\n"), Some("Kain Osterholt".to_string()));
    assert_eq!(user_name_from(true, b"  \n"), None, "only space");
    assert_eq!(user_name_from(true, b""), None, "no user.name set");
    assert_eq!(user_name_from(false, b"Kain\n"), None, "git failed");
}

/// Why: #3361.
#[test]
fn a_bundle_names_the_eval_workload_each_run_used() {
    let b = bench();
    let runs = vec![b.run("r1", "darkmux:m1", json!({}))];
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &runs, &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 5);
    let r1 = &built.bundle["runs"][0];
    assert_eq!(r1["workloadPath"], "eval/workloads/pg.json");
    assert_eq!(r1["workloadSha256"], sha256::hex(WORKLOAD_DOC));
}

/// Why: #3361.
#[test]
fn a_run_not_of_the_eval_own_workload_is_refused() {
    let b = bench();
    let mut wrong = b.run("changed", "darkmux:m1", json!({}));
    let manifest_path = std::path::Path::new(&wrong).join("manifest.json");
    let mut m: Value = serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    m["fixture"]["workload_sha256"] = json!(sha256::hex(b"edited after the commit"));
    std::fs::write(&manifest_path, m.to_string()).unwrap();
    let elsewhere = b.run("elsewhere", "darkmux:m1", json!({}));
    let manifest_path = std::path::Path::new(&elsewhere).join("manifest.json");
    let mut m: Value = serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    m["fixture"].as_object_mut().unwrap().retain(|k, _| k == "source_path" || k == "baseline_hash");
    std::fs::write(&manifest_path, m.to_string()).unwrap();
    let err = b.gather(&b.machine(Some(b.provenance())), &[wrong.clone(), elsewhere], &Stated::default()).unwrap_err().to_string();
    assert!(err.contains("changed: its workload eval/workloads/pg.json is not the one at"), "{err}");
    assert!(err.contains("elsewhere: its workload did not come from the eval's eval/"), "{err}");

    std::fs::write(b.fixture.join(".fixture.json"), r#"{"name":"pepper-grinder","version":2.0}"#).unwrap();
    git(&b.fixture, &["commit", "-qam", "no eval"]);
    wrong = b.run("old-fixture", "darkmux:m1", json!({}));
    let err = b.gather(&b.machine(Some(b.provenance())), &[wrong], &Stated::default()).unwrap_err().to_string();
    assert!(err.contains("defines no eval_dir"), "{err}");
}

/// Why: #3774.
#[test]
fn a_run_of_a_graded_workload_without_a_grade_is_refused() {
    let doc = br#"{"workload":{"id":"pg","verify":{"grade":{"reply":{"asks":["Say what you did."]}}}}}"#;
    let b = bench_with(&[("eval/workloads/graded.json", doc)]);
    let graded_doc = |verify: Value| {
        json!({"verify": verify, "fixture": b.fixture_record("eval/workloads/graded.json", doc)})
    };
    let ungraded = b.run("ungraded", "darkmux:m1", graded_doc(json!({"passed": true, "details": "raw ok"})));
    let err = b.gather(&b.machine(Some(b.provenance())), &[ungraded], &Stated::default()).unwrap_err().to_string();
    assert!(
        err.contains("ungraded: its workload eval/workloads/graded.json declares a grader, but it was not graded"),
        "{err}"
    );
    let graded = b.run(
        "graded",
        "darkmux:m1",
        graded_doc(json!({"passed": false, "details": "graded: fail", "grade": {"passed": false, "checks": [
            {"id": "reply", "passed": false, "evidence": "no reply"}]}})),
    );
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[graded], &Stated::default()).unwrap();
    assert_eq!(built.bundle["runs"][0]["passed"], false, "a graded fail is a result about the model");
}

/// Why: #3999.
#[test]
fn a_run_the_model_broke_is_shared_as_a_fail_with_its_reason() {
    let doc = br#"{"workload":{"id":"pg","verify":{"grade":{"criteria":[{"id":"raw-body"},{"id":"nonce"}]}}}}"#;
    let b = bench_with(&[("eval/workloads/graded.json", doc)]);
    let of = |name: &str, extra: Value| {
        let mut m = json!({"ok": false, "verify": {"passed": true, "details": "raw ok"}, "fixture": b.fixture_record("eval/workloads/graded.json", doc)});
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        b.run(name, "darkmux:m1", m)
    };
    let machine = b.machine(Some(b.provenance()));
    let looped = of("looped", json!({"escalation": "escalation_cycle_unbroken"}));
    let memory = of("memory", json!({"killed_by": "memory_limit"}));
    b.records(&memory, json!({"type": "tool.completed", "seq": 1, "tool_name": "bash", "ok": true}));
    let (built, _) = b.gather(&machine, &[looped, memory], &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 10);
    for (run, reason) in [(0, "cycle_unbroken"), (1, "memory_limit")] {
        let run = &built.bundle["runs"][run];
        assert_eq!(run["passed"], false, "{reason}: whatever the workload's own command said");
        assert_eq!(run["ending"], json!({"reason": reason, "causedBy": "model"}));
        assert_eq!(run["criteria"], json!([{"id": "raw-body", "passed": false, "notGraded": true}, {"id": "nonce", "passed": false, "notGraded": true}]));
    }
    assert!(built.notes.iter().any(|n| n.starts_with("looped: failed (the model repeated the same steps in a loop), m1")), "{:?}", built.notes);

    let server = of("server", json!({}));
    std::fs::write(Path::new(&server).join("qa-reply.err"), "dispatch failed: HTTP 503\n").unwrap();
    std::fs::write(
        Path::new(&server).join("trajectory.jsonl"),
        format!("{}\n{}\n", json!({"type": "dispatch.start", "ts": b.start, "model": "darkmux:m1"}), json!({"type": "dispatch.complete", "ts": b.start + 1, "result": "error", "wall_ms": 1})),
    )
    .unwrap();
    let e = b.gather(&machine, &[server], &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("server: it broke before the model could finish") && e.contains("dispatch failed: HTTP 503"), "{e}");
}

/// Why: #3999. Out of turns or tokens, the work may still be done: the grader says.
#[test]
fn a_run_a_limit_ended_keeps_its_graders_verdict() {
    let doc = br#"{"workload":{"id":"pg","verify":{"grade":{"criteria":[{"id":"raw-body"}]}}}}"#;
    let b = bench_with(&[("eval/workloads/graded.json", doc)]);
    let machine = b.machine(Some(b.provenance()));
    let of = |name: &str, end: &str, verify: Value| {
        b.run(name, "darkmux:m1", json!({"ok": false, "escalation": end, "verify": verify, "fixture": b.fixture_record("eval/workloads/graded.json", doc)}))
    };
    let graded = |passed: bool| json!({"passed": passed, "details": "d", "grade": {"passed": passed, "checks": [], "criteria": [{"id": "raw-body", "passed": passed}]}});
    let tokens = "escalation_cumulative_tokens_exceeded";
    let runs = [of("out", tokens, graded(true)), of("missed", tokens, graded(false)), of("looped", "escalation_cycle_unbroken", graded(true))];
    let (built, _) = b.gather(&machine, &runs, &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 10);
    let shared = |n: usize| (&built.bundle["runs"][n]["passed"], &built.bundle["runs"][n]["ending"]["causedBy"]);
    assert_eq!((shared(0), shared(1)), ((&json!(true), &json!("limit")), (&json!(false), &json!("limit"))));
    assert_eq!(shared(2), (&json!(false), &json!("model")), "it broke its own run");
    assert!(built.notes.iter().any(|n| n.starts_with("out: passed (it used all its tokens), ")), "{:?}", built.notes);

    let ungraded = of("ungraded", tokens, json!({"passed": true, "details": "raw ok"}));
    let e = b.gather(&machine, &[ungraded], &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("declares a grader, but it was not graded"), "{e}");
    let limit = Ending::of(&EndRecord { result: Some(tokens.into()), ..Default::default() });
    assert_eq!(end_refusal(&limit, &json!({}), &stats()).as_deref(), Some("it has no verdict to share"));
}

/// Why: #3774.
#[test]
fn a_graded_workloads_run_needs_its_grade() {
    let graded_doc = br#"{"workload":{"id":"pg","verify":{"command":"true","grade":{"reply":{}}}}}"#;
    let ungraded = json!({"verify": {"passed": true, "details": "raw ok"}});
    let graded = json!({"verify": {"passed": false, "grade": {"passed": false, "checks": []}}});
    assert_eq!(ungraded_refusal(graded_doc, &ungraded, &Ending::Finished), Some("declares a grader, but it was not graded"));
    assert_eq!(ungraded_refusal(graded_doc, &graded, &Ending::Finished), None);
    let criteria = |ids: &[&str]| json!({"verify": {"passed": true, "grade": {"passed": true, "checks": [],
        "criteria": ids.iter().map(|id| json!({"id": id, "passed": true})).collect::<Vec<_>>()}}});
    let declares = br#"{"workload":{"id":"pg","verify":{"grade":{"criteria":[{"id":"a"},{"id":"b"}]}}}}"#;
    let other = Some("was graded by another version of its grader: the grade's criteria are not the ones it declares. \
        Run it again from a clean clone of the eval and share that run");
    assert_eq!(ungraded_refusal(graded_doc, &criteria(&["a"]), &Ending::Finished), other, "a grader that declares none");
    assert_eq!(ungraded_refusal(declares, &criteria(&["a"]), &Ending::Finished), other);
    assert_eq!(ungraded_refusal(declares, &criteria(&["a", "b"]), &Ending::Finished), None);
    assert_eq!(ungraded_refusal(declares, &graded, &Ending::Finished), None, "a result that broke the suite has no criteria");
    for doc in [&br#"{"workload":{"id":"pg"}}"#[..], br#"{"workload":{"id":"pg","verify":{"grade":null}}}"#] {
        assert_eq!(ungraded_refusal(doc, &ungraded, &Ending::Finished), None, "{}", String::from_utf8_lossy(doc));
    }
    let null_grade = json!({"verify": {"passed": true, "grade": null}});
    assert!(ungraded_refusal(graded_doc, &null_grade, &Ending::Finished).is_some(), "a null grade is no grade");
}

/// Why: #3774.
#[test]
fn a_run_its_grader_did_not_finish_is_refused() {
    let s = stats();
    for evidence in ["not graded: interrupted while running the suite", "could not grade: no suite"] {
        let mut m = manifest();
        m["verify"]["passed"] = json!(false);
        m["verify"]["grade"] = json!({"passed": false, "checks": [{"id": "grader", "passed": false, "evidence": evidence}]});
        assert_eq!(refusal_for(&m, &s), Some("it was not graded: its grader did not finish"), "{evidence}");
    }
    let mut m = manifest();
    m["verify"]["grade"] = json!({"passed": true, "checks": [{"id": "suite", "passed": true, "evidence": "green"}]});
    assert_eq!(refusal_for(&m, &s), None, "a graded run is a result");
}

#[test]
fn an_eval_document_path_is_plain_names_inside_the_eval_dir() {
    assert!(super::is_eval_document("eval/workloads/pg.json", "eval"));
    for bad in ["eval/../secret.json", "eval/workloads/pg.txt", "other/pg.json", "eval/my doc.json", "/eval/pg.json", "eval/./pg.json", "pg.json"] {
        assert!(!super::is_eval_document(bad, "eval"), "{bad}");
    }
}

fn submitting_machine_bundles() -> [(String, &'static str); 2] {
    let ran_by = RanBy { version: Some("5.8.0".into()), commit: Some("abc1234".into()), build: Some("release".into()) };
    let with_workload = |mut run: Value| {
        run["workloadPath"] = json!("eval/workloads/w.json");
        run["workloadSha256"] = json!("b".repeat(64));
        run
    };
    let fixture = json!({ "name": "webhook-forgery", "version": "1.2", "eval_dir": "eval" });
    let plain = with_workload(bundle_run("plain-p-1761120000-1", &manifest(), &stats(), &ran_by, &stack(), &[]));
    let mut m = manifest();
    m["verify"]["grade"] = json!({"passed": true, "checks": [], "criteria": [{"id": "raw-body", "passed": true}]});
    let graded = with_workload(bundle_run("graded-p-1761120000-2", &m, &stats(), &ran_by, &stack(), &[]));
    let text = |runs: Vec<Value>| {
        serde_json::to_string_pretty(&assemble("kstrat2001/webhook-forgery-eval", &"a".repeat(40), &fixture, runs).unwrap()).unwrap() + "\n"
    };
    [
        (text(vec![plain.clone()]), include_str!("golden/submitting_machine_v5.json")),
        (text(vec![graded, plain]), include_str!("golden/submitting_machine_v6.json")),
    ]
}

/// The goldens were written by 666395b39, before `hardware` existed. Why: #3397.
#[test]
fn a_submitting_machine_bundle_is_byte_for_byte_what_main_wrote() {
    for (i, (now, then)) in submitting_machine_bundles().iter().enumerate() {
        assert_eq!(now, then, "bundle {i}");
    }
}


use crate::lab::manifest::{HardwareFrom, ModelHardware};
use darkmux_types::Hardware::{SubmittingMachine, Unknown};

fn snap(model: &str, from: HardwareFrom, hardware: Option<darkmux_types::Hardware>) -> ModelHardware {
    ModelHardware {
        model: model.into(),
        identifier: None,
        from,
        hardware,
        provider: (from == HardwareFrom::Provider).then(|| "Anthropic API".to_string()),
        endpoint: (from != HardwareFrom::Managed).then(|| "studio".to_string()),
    }
}

/// Why: #3397.
#[test]
fn hardware_precedence_is_the_snapshots_facts_then_flag_then_its_declaration() {
    let flint = [snap("flint", HardwareFrom::Endpoint, Some(SubmittingMachine))];
    let at = |s: Option<&[ModelHardware]>, flag| served_by("r1", "flint", s, &[], flag);
    assert_eq!(at(Some(&flint), None).unwrap().hardware, SubmittingMachine, "the snapshot with no flag");
    let corrected = at(Some(&flint), Some(Unknown)).unwrap();
    assert_eq!((corrected.hardware, corrected.corrected), (Unknown, Some(SubmittingMachine)), "the flag corrects the snapshot");
    let undeclared = [snap("flint", HardwareFrom::Endpoint, None)];
    assert_eq!(at(Some(&undeclared), Some(SubmittingMachine)).unwrap().hardware, SubmittingMachine, "the flag supplies it");
    let refused = at(Some(&undeclared), None).unwrap_err();
    assert!(refused.starts_with("r1: "), "{refused}");
    for says in ["--hardware submitting-machine", "--hardware unknown", r#""hardware""#, "endpoints.studio"] {
        assert!(refused.contains(says), "names what to set ({says}): {refused}");
    }
    // Why: #3399.
    let recorded_elsewhere = [snap("flint", HardwareFrom::Endpoint, Some(Unknown))];
    let down = at(Some(&recorded_elsewhere), Some(SubmittingMachine)).unwrap_err();
    assert!(down.starts_with("r1: ") && down.contains("never the reverse"), "{down}");
    assert!(down.contains("`studio`"), "names the endpoint: {down}");
    assert_eq!(at(Some(&recorded_elsewhere), Some(Unknown)).unwrap().hardware, Unknown);

    let claude = [snap("flint", HardwareFrom::Provider, Some(Unknown))];
    let by = at(Some(&claude), None).unwrap();
    assert_eq!((by.hardware, by.provider.as_deref()), (Unknown, Some("Anthropic API")));
    assert_eq!(at(Some(&claude), Some(Unknown)).unwrap().hardware, Unknown, "a flag that agrees is fine");
    let e = at(Some(&claude), Some(SubmittingMachine)).unwrap_err();
    assert!(e.contains("Anthropic API") && e.contains("--hardware submitting-machine"), "{e}");
    assert!(e.contains("in another without it"), "names the two-submit way through: {e}");
    let managed = [snap("flint", HardwareFrom::Managed, Some(SubmittingMachine))];
    assert!(at(Some(&managed), None).unwrap().lmstudio);
    assert!(at(Some(&managed), Some(Unknown)).unwrap_err().contains("LM Studio"));

    // A run from before the snapshot says it only by the name it dispatched; today's profile answers for the rest.
    let named = served_by("r1", "darkmux:flint", None, &[], None).unwrap();
    assert_eq!((named.lmstudio, named.as_of_now), (true, true));
    let elsewhere = served_by("r1", "darkmux:flint", None, &[profile_model(json!({"id": "flint", "n_ctx": 1}))], Some(Unknown)).unwrap();
    assert_eq!((elsewhere.hardware, elsewhere.lmstudio), (Unknown, false), "another Mac's darkmux names its models the same way");
    let now = |ep: Value, flag| served_by("r1", "flint", None, &[profile_model(ep)], flag);
    let claude = now(json!({"id": "flint", "endpoint": "claude"}), None).unwrap();
    assert_eq!((claude.hardware, claude.provider.as_deref(), claude.as_of_now), (Unknown, Some("Anthropic API"), true));
    assert!(now(json!({"id": "flint", "endpoint": "claude"}), Some(SubmittingMachine)).unwrap_err().contains("Anthropic API"));
    for (elsewhere, id) in [("studio", "studio"), ("spoof", "spoof")] {
        let e = now(json!({"id": "flint", "endpoint": elsewhere}), None).unwrap_err();
        assert!(e.contains(&format!("endpoint `{id}`")) && e.contains("--hardware unknown"), "{e}");
    }
    let listed = now(json!({"id": "flint", "n_ctx": 1}), None).unwrap();
    assert_eq!((listed.hardware, listed.lmstudio, listed.as_of_now), (SubmittingMachine, true, true));
    let told = |flag| now(json!({"id": "flint", "n_ctx": 1}), Some(flag)).map(|by| (by.hardware, by.lmstudio, by.as_of_now)).unwrap();
    assert_eq!((told(Unknown), told(SubmittingMachine)), ((Unknown, false, false), (SubmittingMachine, true, false)), "the user says it instead");
    let unlisted = at(None, None).unwrap_err();
    for says in ["r1: nothing says which machine served flint", "--hardware submitting-machine", "--hardware unknown"] {
        assert!(unlisted.contains(says), "({says}): {unlisted}");
    }
    let told = |flag| at(None, Some(flag)).map(|by| (by.hardware, by.lmstudio, by.as_of_now)).unwrap();
    assert_eq!((told(Unknown), told(SubmittingMachine)), ((Unknown, false, false), (SubmittingMachine, false, false)), "only the user says it");
    let mut by_identifier = snap("flint-id", HardwareFrom::Endpoint, Some(Unknown));
    by_identifier.identifier = Some("flint".into());
    assert_eq!(at(Some(&[by_identifier]), None).unwrap().hardware, Unknown);
}

/// Why: #3397.
#[test]
fn the_gpu_cross_check_flags_a_disagreeing_claim_and_is_silent_without_a_reading() {
    let busy = json!({"samples_busy": 40, "gpu_duty_pct": 87.5, "gpu_w_busy": 24.95, "gpu_w_max": 41.0});
    let idle = json!({"samples_busy": 0, "samples_idle": 12, "gpu_duty_pct": 0.0, "gpu_w_max": 0.04});
    let no_gpu = json!({"samples_busy": 3});
    let e = hardware_check(Unknown, &busy).expect("busy while stated elsewhere");
    assert!(e.contains("unknown") && e.contains("87.5%"), "{e}");
    let e = hardware_check(SubmittingMachine, &idle).expect("idle while stated here");
    assert!(e.contains("submitting-machine") && e.contains("idle"), "{e}");
    assert_eq!(hardware_check(SubmittingMachine, &busy), None);
    assert_eq!(hardware_check(Unknown, &idle), None);
    assert_eq!(hardware_check(Unknown, &no_gpu), None, "no GPU reading (Omarchy), no note");
    assert_eq!(hardware_check(SubmittingMachine, &json!({})), None, "no telemetry, no note");
}

/// 60.5% GPU duty at 0.6 W is background use, not a model. Why: #3402.
#[test]
fn the_gpu_cross_check_needs_the_gpu_power_to_agree() {
    let background = json!({"samples_busy": 30, "gpu_duty_pct": 60.5, "gpu_w_busy": 0.6, "gpu_w_max": 1.4});
    assert_eq!(hardware_check(Unknown, &background), None, "background GPU use under the idle line");
    let working = json!({"samples_busy": 30, "gpu_duty_pct": 60.5, "gpu_w_busy": 31.2, "gpu_w_max": 44.0});
    let e = hardware_check(Unknown, &working).expect("a model's draw while stated elsewhere");
    assert!(e.contains("60.5%") && e.contains("31.2 W"), "{e}");
    let drew = json!({"samples_busy": 0, "gpu_duty_pct": 0.0, "gpu_w_max": 6.0});
    assert_eq!(hardware_check(SubmittingMachine, &drew), None, "it drew power, so it was not idle");
    let low_but_busy = json!({"samples_busy": 3, "gpu_duty_pct": 9.0, "gpu_w_busy": 1.8, "gpu_w_max": 2.1});
    assert_eq!(hardware_check(SubmittingMachine, &low_but_busy), None, "a busy sample: not idle, whatever it drew");
    let e = hardware_check(SubmittingMachine, &json!({"samples_busy": 0, "gpu_duty_pct": 0.0, "gpu_w_max": 0.4})).expect("idle");
    assert!(e.contains("idle") && e.contains("W"), "{e}");
    assert_eq!(hardware_check(Unknown, &json!({"samples_busy": 30, "gpu_duty_pct": 60.5})), None, "no power reading, no claim");
    assert_eq!(hardware_check(SubmittingMachine, &json!({"samples_busy": 0, "gpu_duty_pct": 0.0})), None, "no power reading, no claim");
}

/// Why: #3402.
#[test]
fn stated_model_flags_describe_the_one_model_beside_a_provider_run() {
    let b = bench();
    let haiku = b.run("haiku", "claude-haiku-4-5", json!({"model_hardware": [
        {"model": "claude-haiku-4-5", "from": "provider", "hardware": "unknown", "provider": "Anthropic API"}]}));
    let local = b.run("local", "darkmux:m1", json!({}));
    let stated = Stated { engine: Some("rec".into()), quant: Some("q8".into()), weights_dir: Some(b.weights.clone()), ..Default::default() };
    let machine = b.machine(None);
    let (built, _) = b.gather(&machine, &[haiku.clone(), local.clone()], &stated).unwrap();
    let (far, here) = (&built.bundle["runs"][0]["stack"], &built.bundle["runs"][1]["stack"]);
    assert!(here["weightsHash"].is_string() && here["engine"] == "rec" && here["quant"] == "q8", "{here}");
    assert!(far["weightsHash"].is_null() && far["quant"].is_null(), "{far}");
    assert_eq!(far["engine"], "Anthropic API");
    let m2 = b.run("m2", "darkmux:m2", json!({}));
    let e = b.gather(&machine, &[haiku, local, m2], &stated).unwrap_err().to_string();
    assert!(e.contains("describe one model; these runs used m1, m2") && !e.contains("claude-haiku"), "{e}");
}

/// Why: #3397.
#[test]
fn format_7_only_when_a_runs_hardware_is_unknown() {
    let mut elsewhere = stack();
    elsewhere.hardware = Unknown;
    elsewhere.engine = Some("Anthropic API".into());
    let with_workload = |mut run: Value| {
        run["workloadPath"] = json!("eval/workloads/w.json");
        run["workloadSha256"] = json!("b".repeat(64));
        run
    };
    let far = with_workload(bundle_run("far", &manifest(), &stats(), &RanBy::default(), &elsewhere, &[]));
    let here = with_workload(bundle_run("here", &manifest(), &stats(), &RanBy::default(), &stack(), &[]));
    let fixture = json!({ "name": "webhook-forgery", "version": "1.2" });
    let seven = assemble("kstrat2001/webhook-forgery-eval", &"a".repeat(40), &fixture, vec![far, here.clone()]).unwrap();
    assert_eq!(seven["formatVersion"], 7);
    assert_eq!((&seven["runs"][0]["stack"]["hardware"], &seven["runs"][1]["stack"]["hardware"]), (&json!("unknown"), &json!("submitting-machine")));
    assert!(seven["runs"][1].get("criteria").is_some_and(Value::is_null), "7 carries what 6 does");
    assert_eq!(site_refusals(&seven), Vec::<String>::new());
    let five = assemble("kstrat2001/webhook-forgery-eval", &"a".repeat(40), &fixture, vec![here]).unwrap();
    assert_eq!(five["formatVersion"], 5);
    assert!(five["runs"][0]["stack"].get("hardware").is_none());
}

/// Why: #3397.
#[test]
fn the_site_takes_hardware_only_in_format_7_and_only_its_two_values() {
    let mut elsewhere = stack();
    elsewhere.hardware = Unknown;
    let run = bundle_run("far", &manifest(), &stats(), &RanBy::default(), &elsewhere, &[]);
    let fixture = json!({ "name": "pepper-grinder", "version": "2" });
    let mut seven = assemble("kstrat2001/pepper-grinder", &"a".repeat(40), &fixture, vec![run]).unwrap();
    seven["runs"][0]["stack"]["hardware"] = json!("another-machine");
    assert!(site_refusals(&seven).iter().any(|r| r.starts_with("runs[0].stack.hardware")), "{:?}", site_refusals(&seven));
    seven["runs"][0]["stack"].as_object_mut().unwrap().remove("hardware");
    assert!(site_refusals(&seven).iter().any(|r| r.starts_with("runs[0].stack.hardware")), "required in 7");
    seven["formatVersion"] = json!(6);
    seven["runs"][0]["stack"]["hardware"] = json!("unknown");
    assert!(site_refusals(&seven).iter().any(|r| r.starts_with("runs[0].stack.hardware")), "unknown below 7");
    seven["formatVersion"] = json!(BUNDLE_FORMAT_VERSION + 1);
    seven["runs"][0]["stack"].as_object_mut().unwrap().remove("hardware");
    assert!(site_refusals(&seven).iter().any(|r| r.starts_with("formatVersion")), "{:?}", site_refusals(&seven));
}

/// Why: #3397.
#[test]
fn a_run_on_an_endpoint_submits_where_it_was_served_and_never_its_host() {
    let b = bench();
    let haiku = b.run("haiku", "claude-haiku-4-5", json!({"model_hardware": [
        {"model": "claude-haiku-4-5", "from": "provider", "hardware": "unknown", "provider": "Anthropic API", "endpoint": "claude"}]}));
    let (built, said) = b.gather(&b.machine(None), std::slice::from_ref(&haiku), &Stated::default()).unwrap();
    assert!(said.is_empty(), "nothing hashed for a provider's model: {said:?}");
    assert_eq!(built.bundle["formatVersion"], 7);
    let stack = &built.bundle["runs"][0]["stack"];
    assert_eq!((stack["hardware"].as_str(), stack["engine"].as_str()), (Some("unknown"), Some("Anthropic API")));
    for k in ["engineBackend", "engineVersion", "quant", "weightsHash"] {
        assert!(stack[k].is_null(), "{k}: {stack}");
    }
    assert_eq!(stack["chip"], "Apple M2", "the machine the run ran on is still sent");
    assert!(!built.notes[0].contains("pass --engine") && !built.notes[0].contains("--weights-dir"), "{}", built.notes[0]);
    assert!(built.notes.iter().any(|n| n.contains("format 7")), "{:?}", built.notes);
    let text = serde_json::to_string_pretty(&built.bundle).unwrap();
    assert!(!text.contains("anthropic.com") && !text.contains("\"claude\""), "no host and no endpoint id: {text}");

    let mut registry = b.machine(None);
    registry.registry = registry_of(json!({"id": "flint", "endpoint": "studio"}));
    let declared = b.run("flint-declared", "flint", json!({"model_hardware": [
        {"model": "flint", "from": "endpoint", "hardware": "unknown", "endpoint": "studio"}]}));
    let (built, _) = b.gather(&registry, std::slice::from_ref(&declared), &Stated::default()).unwrap();
    assert_eq!(built.bundle["runs"][0]["stack"]["hardware"], "unknown", "as the run recorded");
    assert!(!serde_json::to_string(&built.bundle).unwrap().contains("studio"), "no host or endpoint id");

    let old = b.run("flint-old", "flint", json!({}));
    let e = b.gather(&registry, std::slice::from_ref(&old), &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("flint-old: ") && e.contains("--hardware"), "{e}");
    let (built, _) = b.gather(&registry, &[old], &Stated { hardware: Some(SubmittingMachine), ..Default::default() }).unwrap();
    assert_eq!(built.bundle["formatVersion"], 5, "all on the submitting machine: no hardware key, the old format");
    assert!(built.bundle["runs"][0]["stack"].get("hardware").is_none());

    // Why: #3399. The profile's URL holds the provider's host and a credential.
    registry.registry = registry_of(json!({"id": "claude-haiku-4-5", "endpoint": "by-url"}));
    let (built, _) = b.gather(&registry, &[b.run("old-haiku", "claude-haiku-4-5", json!({}))], &Stated::default()).unwrap();
    assert_eq!((&built.bundle["formatVersion"], &built.bundle["runs"][0]["stack"]["engine"]), (&json!(7), &json!("Anthropic API")));
    assert!(built.notes[0].contains("which machine served it is as of today's profile"), "{}", built.notes[0]);
    let text = serde_json::to_string_pretty(&built.bundle).unwrap();
    assert!(!text.contains("anthropic.com") && !text.contains("tok@"), "{text}");
    let unlisted = b.run("unlisted", "m1", json!({}));
    let mut today = b.machine(Some(b.provenance()));
    let e = b.gather(&today, std::slice::from_ref(&unlisted), &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("nothing says which machine served m1") && e.contains("--hardware unknown"), "{e}");
    today.registry = registry_of(json!({"id": "m1", "n_ctx": 1}));
    let (built, _) = b.gather(&today, &[unlisted], &Stated::default()).unwrap();
    assert_eq!((&built.bundle["formatVersion"], &built.bundle["runs"][0]["stack"]["engine"]), (&json!(5), &json!("LM Studio")));
    assert!(built.notes[0].contains("which machine served it is as of today's profile"), "{}", built.notes[0]);

    let e = b.gather(&b.machine(None), std::slice::from_ref(&haiku), &Stated { engine: Some("rec".into()), ..Default::default() }).unwrap_err().to_string();
    assert!(e.contains("Anthropic API") && e.contains("--engine"), "{e}");
    // Why: #3399.
    let backend = Stated { engine_backend: Some("metal".into()), ..Default::default() };
    let e = b.gather(&b.machine(None), &[haiku], &backend).unwrap_err().to_string();
    assert!(e.contains("Anthropic API") && e.contains("--engine-backend"), "{e}");
}

/// Why: #3397.
#[test]
fn every_run_of_a_format_7_carries_all_three_keys_and_the_site_holds_them() {
    let mut elsewhere = stack();
    elsewhere.hardware = Unknown;
    elsewhere.served_model = Some("claude-haiku-4-5-20251001".into());
    elsewhere.effort = Some("high".into());
    let far = bundle_run("far", &manifest(), &stats(), &RanBy::default(), &elsewhere, &[]);
    let here = bundle_run("here", &manifest(), &stats(), &RanBy::default(), &stack(), &[]);
    let fixture = json!({ "name": "pepper-grinder", "version": "2" });
    let seven = assemble("kstrat2001/pepper-grinder", &"a".repeat(40), &fixture, vec![far, here]).unwrap();
    assert_eq!(seven["formatVersion"], 7);
    let (a, b) = (&seven["runs"][0]["stack"], &seven["runs"][1]["stack"]);
    assert_eq!((&a["servedModel"], &a["effort"]), (&json!("claude-haiku-4-5-20251001"), &json!("high")));
    for k in ["hardware", "servedModel", "effort"] {
        assert!(b.get(k).is_some(), "the submitting machine's run carries {k} too: {b}");
    }
    assert_eq!(site_refusals(&seven), Vec::<String>::new());
    let refused = |mutate: &dyn Fn(&mut Value)| {
        let mut v = seven.clone();
        mutate(&mut v);
        site_refusals(&v)
    };
    let r = refused(&|v| {
        v["runs"][1]["stack"].as_object_mut().unwrap().remove("servedModel");
    });
    assert!(r.iter().any(|e| e.starts_with("runs[1].stack.servedModel: missing")), "{r:?}");
    let r = refused(&|v| v["runs"][0]["stack"]["effort"] = json!("x".repeat(21)));
    assert!(r.iter().any(|e| e.starts_with("runs[0].stack.effort: longer than 20")), "{r:?}");
    let r = refused(&|v| v["runs"][0]["stack"]["servedModel"] = json!("two  spaces"));
    assert!(r.iter().any(|e| e.starts_with("runs[0].stack.servedModel")), "{r:?}");
    // The site's `noLinks`. Why: #3399.
    for (k, v) in [("servedModel", "qwen3-30b@q4_k_m.gguf"), ("model", "www.example-model"), ("engine", "org@model.ai")] {
        let r = refused(&|b| b["runs"][0]["stack"][k] = json!(v));
        assert!(r.iter().any(|e| e.starts_with(&format!("runs[0].stack.{k}: looks like a link"))), "{k}: {r:?}");
    }
    let r = refused(&|v| {
        v["formatVersion"] = json!(6);
        for run in v["runs"].as_array_mut().unwrap() {
            run["stack"].as_object_mut().unwrap().remove("hardware");
        }
    });
    assert!(r.iter().any(|e| e.starts_with("runs[0].stack.servedModel: unknown key")), "{r:?}");
}

/// Why: #3397.
#[test]
fn a_served_model_or_effort_the_site_refuses_is_null_with_the_reason() {
    let mut why = Vec::new();
    assert_eq!(stack_string("effort", Some("high".into()), MAX_EFFORT, &mut why).as_deref(), Some("high"));
    assert_eq!(stack_string("effort", Some("x".repeat(21)), MAX_EFFORT, &mut why), None);
    assert_eq!(stack_string("effort", Some("x".repeat(20)), MAX_EFFORT, &mut why).as_deref(), Some("x".repeat(20).as_str()));
    assert_eq!(stack_string("servedModel", Some("see https://x.example".into()), 200, &mut why), None);
    assert_eq!(stack_string("servedModel", Some("/Users/kain/model".into()), 200, &mut why), None);
    assert_eq!(stack_string("servedModel", None, 200, &mut why), None);
    assert_eq!(why.len(), 3, "{why:?}");
    // The site's `noLinks`. Why: #3399.
    for link in ["qwen3-30b@q4_k_m.gguf", "org@model.ai", "www.example-model", "WWW.example"] {
        assert_eq!(stack_string("servedModel", Some(link.into()), 200, &mut why), None, "{link}");
    }
    assert_eq!(stack_string("servedModel", Some("qwen3@4bit".into()), 200, &mut why).as_deref(), Some("qwen3@4bit"), "no domain after the @");
    assert!(why[0].starts_with("effort is not in the form the site takes"), "{why:?}");
}

/// Why: #3397.
#[test]
fn a_provider_run_sends_its_served_model_and_effort_beside_a_local_run() {
    let b = bench();
    let haiku = b.run("haiku", "claude-haiku-4-5", json!({"served_model": "claude-haiku-4-5-20251001", "effort": "high", "model_hardware": [
        {"model": "claude-haiku-4-5", "from": "provider", "hardware": "unknown", "provider": "Anthropic API"}]}));
    let local = b.run("local", "darkmux:m1", json!({"served_model": "darkmux:m1"}));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[haiku, local], &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 7);
    let (far, here) = (&built.bundle["runs"][0]["stack"], &built.bundle["runs"][1]["stack"]);
    assert_eq!((far["servedModel"].as_str(), far["effort"].as_str()), (Some("claude-haiku-4-5-20251001"), Some("high")));
    assert_eq!((here["hardware"].as_str(), here["servedModel"].as_str()), (Some("submitting-machine"), Some("m1")), "the namespace is darkmux's");
    assert!(here.get("effort").is_some_and(Value::is_null), "{here}");
}

#[test]
fn the_git_user_name_is_the_one_git_reads_there() {
    let dir = tempfile::tempdir().unwrap();
    darkmux_types::host_git::fixture::git(dir.path(), &["init", "-q"]);
    darkmux_types::host_git::fixture::git(dir.path(), &["config", "user.name", "Repo Owner"]);
    assert_eq!(git_user_name_in(dir.path()), Some("Repo Owner".to_string()));
    assert_eq!(git_user_name_in(&dir.path().join("missing")), None, "git cannot run there");
}

const HOST_DETAIL: [&str; 9] = [
    "packageWatts",
    "cpuWatts",
    "gpuWatts",
    "gpuBusyPct",
    "joulesPer1kTokens",
    "memoryPressureMaxPct",
    "thermalStates",
    "cpuSpeedLimitMinPct",
    "throttledSamples",
];

/// Why: #3644.
#[test]
fn a_run_served_elsewhere_publishes_no_host_figures() {
    let mut elsewhere = stack();
    elsewhere.hardware = Unknown;
    let far = bundle_run("far", &manifest(), &stats(), &RanBy::default(), &elsewhere, &[]);
    for k in HOST_DETAIL {
        assert_eq!(far["detail"][k], Value::Null, "{k}");
    }
    assert_eq!((&far["detail"]["turns"], &far["detail"]["completionTokens"]), (&json!(12), &json!(9000)));
    let here = bundle_run("here", &manifest(), &stats(), &RanBy::default(), &stack(), &[]);
    assert_eq!(here["detail"]["joulesPer1kTokens"], json!(410.3), "this machine's run keeps its figures");
    let fixture = json!({ "name": "pepper-grinder", "version": "2" });
    let bundle = assemble("kstrat2001/pepper-grinder", &"a".repeat(40), &fixture, vec![far, here]).unwrap();
    assert_eq!(site_refusals(&bundle), Vec::<String>::new());
}

/// Why: #3644.
#[test]
fn the_gpu_cross_check_reads_this_machines_readings_when_the_run_withheld_them() {
    let withheld = json!({
        "samples_busy": 30, "gpu_duty_pct": null, "gpu_w_busy": null, "gpu_w_max": null,
        "this_machine": { "gpu_duty_pct": 60.5, "gpu_w_busy": 31.2, "gpu_w_max": 44.0 },
    });
    let e = hardware_check(Unknown, &withheld).expect("this machine's GPU was busy while stated elsewhere");
    assert!(e.contains("60.5%") && e.contains("31.2 W"), "{e}");
}

/// Why: #3644.
#[test]
fn the_wire_name_picks_the_snapshot_entry_and_an_ambiguous_one_needs_a_flag() {
    let both = [snap("qwen3", HardwareFrom::Managed, Some(SubmittingMachine)), snap("qwen3", HardwareFrom::Endpoint, Some(Unknown))];
    let at = |name: &str, s: &[ModelHardware], flag| served_by("r1", name, Some(s), &[], flag);
    assert_eq!(at("qwen3", &both, None).unwrap().hardware, Unknown, "a bare name is the endpoint's");
    let here = at("darkmux:qwen3", &both, None).unwrap();
    assert_eq!((here.hardware, here.lmstudio), (SubmittingMachine, true), "the namespaced name is the managed one");
    let two = [snap("qwen3", HardwareFrom::Endpoint, Some(Unknown)), snap("qwen3", HardwareFrom::Endpoint, Some(SubmittingMachine))];
    let e = at("qwen3", &two, None).unwrap_err();
    assert!(e.contains("more than one model") && e.contains("--hardware"), "{e}");
    assert_eq!(at("qwen3", &two, Some(Unknown)).unwrap().hardware, Unknown, "the flag decides what the record cannot");
}

/// Another Mac's darkmux lists its loaded models as `darkmux:<id>`. Why: #3397.
#[test]
fn another_machines_model_named_as_darkmux_names_its_own_is_not_this_machines() {
    let wire = "darkmux:Acme/brain-4bit";
    let peer = [snap(wire, HardwareFrom::Endpoint, Some(Unknown))];
    let by = served_by("r1", wire, Some(&peer), &[], None).unwrap();
    assert_eq!((by.hardware, by.lmstudio), (Unknown, false));
    let both = [snap("Acme/brain-4bit", HardwareFrom::Managed, Some(SubmittingMachine)), snap(wire, HardwareFrom::Endpoint, Some(Unknown))];
    assert!(served_by("r1", wire, Some(&both), &[], None).unwrap_err().contains("more than one model"), "either could have answered to it");
    let renamed = [snap("Acme/brain-4bit", HardwareFrom::Endpoint, Some(Unknown))];
    assert_eq!(served_by("r1", wire, Some(&renamed), &[], None).unwrap().hardware, Unknown, "the one entry of that model");

    // A run from before the snapshot, by today's profile.
    let today = |model: Value| profile_models_named(&[profile_model(model)], wire);
    let listed = today(json!({"id": wire, "endpoint": "studio"}));
    assert_eq!(listed.len(), 1);
    assert!(served_by("r1", wire, None, &listed, None).unwrap_err().contains("--hardware"), "only the operator can say");
    assert_eq!(served_by("r1", wire, None, &listed, Some(Unknown)).unwrap().hardware, Unknown);
    let own = json!({"id": "Acme/brain-4bit", "n_ctx": 1});
    let loaded_as = json!({"id": "brain", "identifier": wire, "n_ctx": 1});
    let other = json!({"id": "Acme/brain-4bit", "endpoint": "studio"});
    for (model, why) in [(own, "its own"), (loaded_as, "its own, by the name it loads under"), (other, "another name")] {
        let by = served_by("r1", wire, None, &today(model), None).unwrap();
        assert_eq!((by.hardware, by.lmstudio, by.as_of_now), (SubmittingMachine, true, true), "{why}");
    }

    let b = bench();
    let old = b.run("old", "darkmux:m1", json!({}));
    let on = |run: &str, machine: &Machine, flag| {
        let (built, _) = b.gather(machine, &[run.to_string()], &Stated { hardware: flag, ..Default::default() }).map_err(|e| e.to_string())?;
        Ok::<_, String>((built.bundle["runs"][0]["stack"].clone(), built.notes.join("\n")))
    };
    let (stack, notes) = on(&old, &b.machine(Some(b.provenance())), None).unwrap();
    assert_eq!(stack["engine"], "LM Studio");
    assert!(notes.contains("which machine served it is as of today's profile"), "{notes}");
    let (stack, _) = on(&old, &b.machine(Some(b.provenance())), Some(Unknown)).unwrap();
    assert_eq!((&stack["hardware"], &stack["engine"]), (&json!("unknown"), &Value::Null));

    let recorded = b.run("peer", "darkmux:m1", json!({"model_hardware": [
        {"model": "darkmux:m1", "from": "endpoint", "hardware": "unknown", "endpoint": "studio"}]}));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[recorded], &Stated::default()).unwrap();
    let stack = &built.bundle["runs"][0]["stack"];
    assert_eq!(stack["hardware"], "unknown");
    for fact in ["engine", "engineBackend", "engineVersion", "quant", "weightsHash"] {
        assert_eq!(stack[fact], Value::Null, "{fact} is LM Studio's on this machine");
    }
}

/// Why: #3644.
#[test]
fn several_entries_agree_or_take_a_flag_under_the_same_guards() {
    let prov = |m: &str| snap(m, HardwareFrom::Provider, Some(Unknown));
    let at = |name: &str, s: &[ModelHardware], flag| served_by("r1", name, Some(s), &[], flag);
    let providers = [snap("qwen3", HardwareFrom::Managed, Some(SubmittingMachine)), prov("claude-opus-4"), prov("claude-opus-4")];
    let by = at("claude-opus-4", &providers, None).unwrap();
    assert_eq!((by.hardware, by.provider.as_deref()), (Unknown, Some("Anthropic API")));
    assert!(at("claude-opus-4", &providers, Some(SubmittingMachine)).unwrap_err().contains("contradicts"));
    let peers = [snap("q", HardwareFrom::Endpoint, Some(Unknown)), snap("q", HardwareFrom::Endpoint, Some(Unknown))];
    assert_eq!(at("q", &peers, None).unwrap().hardware, Unknown);
    assert!(at("q", &peers, Some(SubmittingMachine)).unwrap_err().contains("contradicts"));
    let managed = [snap("qwen3", HardwareFrom::Managed, Some(SubmittingMachine)), snap("qwen3", HardwareFrom::Managed, Some(SubmittingMachine))];
    let here = at("darkmux:qwen3", &managed, None).unwrap();
    assert_eq!((here.hardware, here.lmstudio), (SubmittingMachine, true));
    assert!(at("darkmux:qwen3", &managed, Some(Unknown)).unwrap_err().contains("contradicts"));
    let split = [snap("q", HardwareFrom::Endpoint, Some(Unknown)), snap("q", HardwareFrom::Endpoint, Some(SubmittingMachine))];
    let e = at("q", &split, None).unwrap_err();
    assert!(e.contains("more than one model") && e.contains("every run of a submit"), "{e}");
    assert_eq!(at("q", &split, Some(Unknown)).unwrap().hardware, Unknown);
    assert_eq!(at("q", &split, Some(SubmittingMachine)).unwrap().hardware, SubmittingMachine);
    let hosted_or_peer = [prov("q"), snap("q", HardwareFrom::Endpoint, None)];
    assert_eq!(at("q", &hosted_or_peer, Some(Unknown)).unwrap().hardware, Unknown);
    let e = at("q", &hosted_or_peer, None).unwrap_err();
    assert!(e.contains("more than one model"), "one model answered and one could not: undecided, {e}");
    let both_refuse = [prov("q"), prov("q")];
    assert!(at("q", &both_refuse, Some(SubmittingMachine)).is_err());
}

/// Why: #3644.
#[test]
fn a_run_before_the_snapshot_reads_the_registry_by_the_wire_name() {
    let reg: darkmux_types::ProfileRegistry = {
        let mut r: darkmux_types::ProfileRegistry = serde_json::from_value(json!({
            "profiles": {"p": {"models": [{"id": "qwen3", "n_ctx": 32768}, {"id": "qwen3", "endpoint": "studio"}]}},
            "endpoints": {"studio": {"url": "http://studio.local:1234/v1", "hardware": "unknown"}}}))
        .unwrap();
        r.materialize_endpoints();
        r
    };
    let models = &reg.profiles["p"].models;
    let peer = profile_models_named(models, "qwen3");
    assert_eq!(peer.len(), 1);
    assert!(!peer[0].is_managed(), "the bare name is the endpoint's");
    let managed = profile_models_named(models, "darkmux:qwen3");
    assert!(managed.len() == 1 && managed[0].is_managed(), "the namespaced name is the managed one");
    assert!(served_by("r1", "qwen3", None, &peer, None).unwrap_err().contains("--hardware"), "the record cannot say; the flag can");
    assert_eq!(served_by("r1", "qwen3", None, &peer, Some(Unknown)).unwrap().hardware, Unknown);
    assert_eq!(served_by("r1", "darkmux:qwen3", None, &managed, None).unwrap().hardware, SubmittingMachine);
    let hosted_then_peer = [profile_model(json!({"id": "q", "endpoint": "claude"})), profile_model(json!({"id": "q", "endpoint": "studio"}))];
    let r = served_by("r1", "q", None, &hosted_then_peer, None);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(served_by("r1", "q", None, &hosted_then_peer, Some(SubmittingMachine)).unwrap().hardware, SubmittingMachine);
}

/// Why: #3644.
#[test]
fn a_flint_run_before_the_snapshot_names_its_managed_flint_model() {
    let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(json!({
        "profiles": {"p": {"models": [{"id": "claude-opus-4", "endpoint": "anthropic"}, {"id": "flint-int4", "endpoint": "fl"}]}},
        "endpoints": {"fl": {"managed": "flint", "port": 8092}, "anthropic": {"url": "https://api.anthropic.com/v1"}}}))
    .unwrap();
    reg.materialize_endpoints();
    let named = profile_models_named(&reg.profiles["p"].models, "flint");
    assert_eq!(named.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["flint-int4"]);
    assert_eq!(served_by("r1", "flint", None, &named, None).unwrap().hardware, SubmittingMachine);
}

/// Why: #3644.
#[test]
fn a_run_stats_withheld_publishes_null_even_as_this_machines() {
    let mut s = stats();
    for k in ["pkg_w_busy", "cpu_w_busy", "gpu_w_busy", "gpu_duty_pct", "pkg_j_per_1k_tokens", "mem_pct_busy_max", "cpu_speed_limit_min"] {
        s[k] = Value::Null;
    }
    s["thermal_states_busy"] = json!({});
    s["throttled_samples"] = json!(0);
    s["this_machine"] = json!({"pkg_w_busy": 31.26, "gpu_w_busy": 24.95});
    let run = bundle_run("r", &manifest(), &s, &RanBy::default(), &stack(), &[]);
    for k in HOST_DETAIL.into_iter().filter(|k| *k != "throttledSamples") {
        assert_eq!(run["detail"][k], Value::Null, "{k}");
    }
}


fn with_workload(mut run: Value) -> Value {
    run["workloadPath"] = json!("eval/workloads/w.json");
    run["workloadSha256"] = json!("b".repeat(64));
    run
}

fn node(version: &str, series: &str, from: &str, used_by: &[&str]) -> Value {
    json!({"name": "node", "version": version, "series": series, "from": from, "used_by": used_by})
}

fn seatbelt_isolation() -> Value {
    json!({"sandbox": "seatbelt", "tests": "seatbelt", "image": null,
        "runtimes": [node("24.22.3", "24", "darkmux", &["model", "tests"])]})
}

/// Why: #3832.
#[test]
fn format_8_only_when_a_run_recorded_its_isolation() {
    let mut placed = with_workload(bundle_run("placed", &manifest(), &stats(), &RanBy::default(), &stack(), &[]));
    placed["isolation"] = seatbelt_isolation();
    let mut old = with_workload(bundle_run("old", &manifest(), &stats(), &RanBy::default(), &stack(), &[]));
    old["isolation"] = Value::Null;
    let fixture = json!({ "name": "webhook-forgery", "version": "1.2" });
    let eight = assemble("kstrat2001/webhook-forgery-eval", &"a".repeat(40), &fixture, vec![placed, old.clone()]).unwrap();
    assert_eq!(eight["formatVersion"], 8);
    assert_eq!(eight["runs"][0]["isolation"], seatbelt_isolation());
    assert!(eight["runs"][1].get("isolation").is_some_and(Value::is_null), "the other run says null");
    for run in eight["runs"].as_array().unwrap() {
        assert!(run.get("criteria").is_some(), "8 carries what 6 does");
        for k in HARDWARE_KEYS {
            assert!(run["stack"].get(k).is_some(), "8 carries what 7 does: {k}");
        }
    }
    assert_eq!(site_refusals(&eight), Vec::<String>::new());
    let five = assemble("kstrat2001/webhook-forgery-eval", &"a".repeat(40), &fixture, vec![old]).unwrap();
    assert_eq!(five["formatVersion"], 5, "no run recorded its isolation: the format it was");
    assert!(five["runs"][0].get("isolation").is_none());
    let note = format_note(&eight).expect("format 8 is said");
    assert!(note.contains("format 8") && note.contains("up to 7"), "{note}");
}

/// Why: #3860.
#[test]
fn the_site_takes_isolation_only_in_format_8_and_only_its_values() {
    let mut run = with_workload(bundle_run("placed", &manifest(), &stats(), &RanBy::default(), &stack(), &[]));
    run["isolation"] = seatbelt_isolation();
    let fixture = json!({ "name": "pepper-grinder", "version": "2" });
    let eight = assemble("kstrat2001/pepper-grinder", &"a".repeat(40), &fixture, vec![run]).unwrap();
    assert_eq!(site_refusals(&eight), Vec::<String>::new());
    let refused = |mutate: &dyn Fn(&mut Value)| {
        let mut v = eight.clone();
        mutate(&mut v);
        site_refusals(&v)
    };
    type Mutation = Box<dyn Fn(&mut Value)>;
    let rt = "runs[0].isolation.runtimes[0]";
    let cases: Vec<(String, Mutation)> = vec![
        ("runs[0].isolation: missing".into(), Box::new(|v| {
            v["runs"][0].as_object_mut().unwrap().remove("isolation");
        })),
        ("runs[0].isolation: expected an object or null".into(), Box::new(|v| v["runs"][0]["isolation"] = json!("seatbelt"))),
        ("runs[0].isolation.sandbox".into(), Box::new(|v| v["runs"][0]["isolation"]["sandbox"] = json!("firecracker"))),
        ("runs[0].isolation.tests".into(), Box::new(|v| v["runs"][0]["isolation"]["tests"] = json!("docker:node:22"))),
        ("runs[0].isolation.image: missing".into(), Box::new(|v| {
            v["runs"][0]["isolation"].as_object_mut().unwrap().remove("image");
        })),
        ("runs[0].isolation.image".into(), Box::new(|v| v["runs"][0]["isolation"]["image"] = json!("https://example.com/i"))),
        ("runs[0].isolation.later: unknown key".into(), Box::new(|v| v["runs"][0]["isolation"]["later"] = json!(1))),
        ("runs[0].isolation.runtimes: expected a list".into(), Box::new(|v| v["runs"][0]["isolation"]["runtimes"] = json!({}))),
        (format!("{rt}.name"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["name"] = json!("Node"))),
        (format!("{rt}.from"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["from"] = json!("host"))),
        (format!("{rt}.series"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["series"] = json!("v24"))),
        (format!("{rt}.version"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["version"] = json!("24 22"))),
        (format!("{rt}.version"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["version"] = Value::Null)),
        (format!("{rt}.used_by"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["used_by"] = json!([]))),
        (format!("{rt}.used_by"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["used_by"] = json!(["tests", "model"]))),
        (format!("{rt}.extra: unknown key"), Box::new(|v| v["runs"][0]["isolation"]["runtimes"][0]["extra"] = json!(1))),
        ("runs[0].isolation.runtimes[1]: the same runtime".into(), Box::new(|v| {
            let first = v["runs"][0]["isolation"]["runtimes"][0].clone();
            v["runs"][0]["isolation"]["runtimes"].as_array_mut().unwrap().push(first);
        })),
        ("runs[0].isolation: unknown key below format 8".into(), Box::new(|v| v["formatVersion"] = json!(7))),
    ];
    for (want, mutate) in cases {
        let r = refused(&*mutate);
        assert!(r.iter().any(|e| e.starts_with(&want)), "{want}: {r:?}");
    }
    let both = refused(&|v| {
        v["runs"][0]["isolation"] = json!({"sandbox": "docker", "tests": "host", "image": "docker.io/library/node:24-bookworm",
            "runtimes": [node("24.22.3", "24", "darkmux", &["tests"]), node("24.11.0", "24", "image", &["model"])]});
    });
    assert_eq!(both, Vec::<String>::new(), "a Docker run with tests on the host names both builds");
    let null = refused(&|v| v["runs"][0]["isolation"] = Value::Null);
    assert_eq!(null, Vec::<String>::new(), "a run that recorded none");
}

const DOCKER_DOC: &[u8] = br#"{"workload":{"id":"pg-docker","image":"node:24@sha256:aa","runtimes":{"node":"24"}}}"#;

impl Bench {
    fn docker_run(&self, name: &str, extra: Value) -> String {
        let mut extra = extra;
        extra["fixture"] = self.fixture_record("eval/workloads/pg-docker.json", DOCKER_DOC);
        self.run(name, "darkmux:m1", extra)
    }
}

/// Why: #3832.
#[test]
fn runs_differing_only_in_sandbox_or_runtime_submit_apart() {
    let b = bench_with(&[("eval/workloads/pg-docker.json", DOCKER_DOC)]);
    let runs = vec![
        b.run("seatbelt", "darkmux:m1", json!({"isolation": {"sandbox": "seatbelt", "tests": "seatbelt", "runtimes": {"node": "24.22.3"}}})),
        b.docker_run("docker", json!({"isolation": {"sandbox": "docker", "tests": "docker:node:24@sha256:aa", "image_runtimes": {"node": "24.11.0"}}})),
        b.run("node22", "darkmux:m1", json!({"isolation": {"sandbox": "seatbelt", "tests": "host", "runtimes": {"node": "22.21.1"}}})),
        b.docker_run("unmeasured", json!({"isolation": {"sandbox": "docker", "tests": "docker:node:24@sha256:aa"}})),
        b.run("old", "darkmux:m1", json!({})),
    ];
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &runs, &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 8);
    let iso = |i: usize| built.bundle["runs"][i]["isolation"].clone();
    assert_eq!(iso(0), seatbelt_isolation());
    assert_eq!(iso(1), json!({"sandbox": "docker", "tests": "docker", "image": "node:24@sha256:aa",
        "runtimes": [node("24.11.0", "24", "image", &["model", "tests"])]}));
    assert_eq!(iso(2), json!({"sandbox": "seatbelt", "tests": "host", "image": null,
        "runtimes": [node("22.21.1", "22", "darkmux", &["model", "tests"])]}));
    assert_eq!(iso(3)["runtimes"], json!([]), "a declaration is never shared as a version");
    assert!(iso(4).is_null(), "a run before 1.4 says null, never a placement");
    assert!(built.notes.iter().any(|n| n.contains("format 8")), "{:?}", built.notes);

    let only_old = vec![b.run("old-alone", "darkmux:m1", json!({}))];
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &only_old, &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 5, "old runs alone: the format today's site takes");
    assert!(built.bundle["runs"][0].get("isolation").is_none());
}

/// Why: #3832.
#[test]
fn a_run_regraded_in_another_placement_is_refused() {
    let b = bench();
    let graded = |ran_in: &str, isolation: Value| json!({"isolation": isolation, "schema_version": 11,
        "verify": {"passed": true, "details": "graded: pass (1 checks)",
            "grade": {"passed": true, "checks": [{"id": "behaviors", "passed": true, "evidence": "ok"}], "ran_in": ran_in}}});
    let placed = json!({"sandbox": "seatbelt", "tests": "seatbelt"});
    let moved = b.run("moved", "darkmux:m1", graded("docker:node:22", placed.clone()));
    let e = b.gather(&b.machine(Some(b.provenance())), &[moved], &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("moved: ") && e.contains("docker:node:22") && e.contains("`seatbelt`"), "{e}");
    let unplaced = b.run("unplaced", "darkmux:m1", graded("host", Value::Null));
    let e = b.gather(&b.machine(Some(b.provenance())), &[unplaced], &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("unplaced: ") && e.contains("recorded no placement"), "{e}");
    let stayed = b.run("stayed", "darkmux:m1", graded("seatbelt", placed));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[stayed], &Stated::default()).unwrap();
    assert_eq!(built.bundle["runs"][0]["isolation"]["tests"], "seatbelt");
}

/// The site takes every declared criterion as passed or not, and nothing else. Why: #3994.
#[test]
fn a_criterion_not_graded_is_shared_as_not_passed_and_said() {
    let mut m = manifest();
    m["verify"] = json!({"passed": false, "details": "d", "grade": {"passed": false, "checks": [],
        "criteria": [{"id": "raw-body", "passed": false, "not_graded": true}, {"id": "nonce", "passed": false}]}});
    let sent = criteria_from(&m);
    assert_eq!(sent, json!([{"id": "raw-body", "passed": false, "notGraded": true}, {"id": "nonce", "passed": false}]));
    assert_eq!(ungraded_criteria_note("r-1", &sent).unwrap(), "r-1: 1 criterion was not graded (raw-body)");
    m["verify"]["grade"]["criteria"][1]["not_graded"] = json!(true);
    assert!(ungraded_criteria_note("r-1", &criteria_from(&m)).unwrap().contains("2 criteria were not graded (raw-body, nonce)"));
    m["verify"]["grade"]["criteria"] = json!([{"id": "raw-body", "passed": true}]);
    assert_eq!(ungraded_criteria_note("r-1", &criteria_from(&m)), None);
}

/// Why: #3994.
#[test]
fn sharing_a_run_with_ungraded_criteria_says_so() {
    let doc = br#"{"workload":{"id":"pg","verify":{"grade":{"criteria":[{"id":"raw-body"}]}}}}"#;
    let b = bench_with(&[("eval/workloads/graded.json", doc)]);
    let run = b.run("r1", "darkmux:m1", json!({"fixture": b.fixture_record("eval/workloads/graded.json", doc), "isolation": {"sandbox": "seatbelt", "tests": "seatbelt"},
        "verify": {"passed": false, "details": "d", "grade": {"passed": false, "checks": [], "ran_in": "seatbelt",
            "criteria": [{"id": "raw-body", "passed": false, "not_graded": true}]}}}));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[run], &Stated::default()).unwrap();
    assert_eq!(built.bundle["runs"][0]["criteria"], json!([{"id": "raw-body", "passed": false, "notGraded": true}]));
    assert_eq!(built.bundle["formatVersion"], 9);
    assert_eq!(built.notes.iter().filter(|n| n.contains("not graded (raw-body)")).count(), 1, "{:?}", built.notes);
}
