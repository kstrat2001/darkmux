use super::*;
use crate::lab::submit::tests::bench;
use crate::lab::submit::{site_refusals, Stated};

fn knob(value: Value, source: &str) -> Value {
    json!({ "value": value, "source": source })
}

/// As a run with tools writes it.
fn with_tools() -> Value {
    json!({
        "models": [
            { "seat": "primary", "model": "darkmux:m1", "n_ctx": 131072, "n_ctx_from": "engine" },
            { "seat": "compactor", "model": "darkmux:small", "n_ctx": 32000, "n_ctx_from": "profile" },
        ],
        "limits": {
            "max_tokens_per_call": knob(Value::Null, "built-in"),
            "reasoning_checkpoint_interval_tokens": knob(json!(1000), "config"),
            "inactivity_timeout_seconds": knob(json!(1800), "config"),
            "max_turns": knob(json!(80), "env"),
            "max_tokens": knob(Value::Null, "built-in"),
            "turn_delay_ms": knob(json!(0), "config"),
            "feedback_injection": knob(json!(true), "built-in"),
        },
        "request": { "max_tokens": 32000, "temperature": 0.2, "reasoning_checkpoint_interval": 500 },
        "compaction": { "trigger_tokens": 45875, "threshold_ratio": 0.35, "strategy": "narrative", "bail_after": 5 },
        "engine_args": ["--flash-attn", "--draft-model", "/Users/someone/draft", "--api-key", "sk-x", "--max-tokens", "9", "--token=abc", "Kains-Mac"],
        "system_sha256": "d".repeat(64),
        "role": { "id": "coder", "source": "eval", "json_sha256": "1".repeat(64), "md_sha256": "2".repeat(64), "preamble_sha256": null },
    })
}

fn limit_of(run: &Value, key: &str) -> (Value, Value) {
    let l = &run["limits"][key];
    (l["value"].clone(), l["from"].clone())
}

/// Why: #3395, #1257.
#[test]
fn a_bundle_says_what_the_run_ran_with() {
    let mut why = Vec::new();
    let got = ran_with_from(&json!({ "ran_with": with_tools() }), &["Kains-Mac".into()], &mut why);
    assert_eq!(
        got["models"],
        json!([
            { "seat": "primary", "model": "m1", "contextLength": 131072, "contextLengthFrom": "engine" },
            { "seat": "compactor", "model": "small", "contextLength": 32000, "contextLengthFrom": "profile" },
        ])
    );
    assert_eq!(limit_of(&got, "replyTokens"), (json!(32000), json!("built-in")), "no setting is not no limit: the request carried one");
    assert_eq!(limit_of(&got, "reasoningCheckpointTokens"), (json!(500), json!("config")), "the value sent, the tier that set it");
    assert_eq!(limit_of(&got, "turns"), (json!(80), json!("env")));
    assert_eq!(limit_of(&got, "totalTokens"), (Value::Null, json!("built-in")), "no limit, and who decided that");
    assert_eq!(limit_of(&got, "inactivitySeconds"), (json!(1800), json!("config")));
    assert_eq!((&got["limits"]["callSeconds"], &got["limits"]["degeneracyPolicy"]), (&Value::Null, &Value::Null), "not recorded");
    assert_eq!(got["compaction"]["triggerTokens"], 45875);
    assert_eq!(got["sampling"], json!({ "temperature": 0.2, "reasoningEffort": null }));
    assert_eq!(
        got["engineArgs"],
        json!(["--flash-attn", "--draft-model", WITHHELD, "--api-key", WITHHELD, "--max-tokens", "9", WITHHELD, WITHHELD])
    );
    assert_eq!(why, vec!["4 of the model server's arguments withheld (a path, a name or a credential)"]);
    assert_eq!(got["role"]["mdSha256"], "2".repeat(64));
    assert_eq!(got["systemSha256"], "d".repeat(64));
}

/// The workload's own `replyRoom` chose the cap, not a setting. Why: #3350.
#[test]
fn a_single_calls_limits_are_the_ones_it_sent() {
    let manifest = |extra: Value| {
        let mut m = json!({ "ran_with": { "request": { "max_tokens": 4096, "timeout_seconds": 600, "reasoning_effort": "high" } } });
        m["max_completion_tokens"] = extra;
        m
    };
    let got = ran_with_from(&manifest(Value::Null), &[], &mut Vec::new());
    assert_eq!(limit_of(&got, "replyTokens"), (json!(4096), json!("built-in")));
    assert_eq!(limit_of(&got, "callSeconds"), (json!(600), json!("built-in")));
    assert_eq!(got["limits"]["turns"], Value::Null, "a single call has no turn limit to report");
    assert_eq!(got["sampling"], json!({ "temperature": null, "reasoningEffort": "high" }));
    assert_eq!((&got["compaction"], &got["engineArgs"]), (&Value::Null, &Value::Null));
    let asked = ran_with_from(&manifest(json!(4096)), &[], &mut Vec::new());
    assert_eq!(limit_of(&asked, "replyTokens"), (json!(4096), json!("workload")));
}

#[test]
fn a_limit_sent_as_zero_is_no_limit() {
    let mut ran = with_tools();
    ran["limits"]["max_tokens_per_call"] = knob(json!(0), "config");
    ran["request"]["max_tokens"] = json!(0);
    let got = ran_with_from(&json!({ "ran_with": ran }), &[], &mut Vec::new());
    assert_eq!(limit_of(&got, "replyTokens"), (Value::Null, json!("config")));
}

#[test]
fn a_reply_cap_nobody_recorded_is_null_never_no_limit() {
    let mut ran = with_tools();
    ran.as_object_mut().unwrap().remove("request");
    let got = ran_with_from(&json!({ "ran_with": ran }), &[], &mut Vec::new());
    assert_eq!((&got["limits"]["replyTokens"], &got["sampling"]), (&Value::Null, &Value::Null));
    assert_eq!(limit_of(&got, "turns"), (json!(80), json!("env")));
    assert_eq!(ran_with_from(&json!({}), &[], &mut Vec::new()), Value::Null);
}

/// Why: #1257: the site compares runs by the window they had, so it is the one the engine served.
#[test]
fn a_new_run_is_shared_as_it_recorded_itself() {
    let b = bench();
    let id = "a".repeat(64);
    let hardware = json!({ "chip": "Apple M2", "ram_gb": 8, "accelerator": "Vulkan" });
    let new = b.run("new", "darkmux:m1", json!({ "ran_with": with_tools(), "hardware": hardware,
        "verify": { "passed": true, "details": "d", "grade": { "passed": true, "checks": [], "grader_sha256": id } } }));
    let old = b.run("old", "darkmux:m1", json!({ "hardware": null }));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[new, old], &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 10);
    let (a, o) = (&built.bundle["runs"][0], &built.bundle["runs"][1]);
    assert_eq!(a["stack"]["contextLength"], 131072, "not the 65536 the profile asked for");
    assert_eq!(a["stack"]["chip"], "Apple M2");
    assert_eq!((o.get(RAN_WITH), o.get(BROKEN_REPLIES)), (Some(&Value::Null), Some(&Value::Null)), "an old run beside it says so");
    assert_eq!((&o["stack"]["chip"], &o[READ_AT_SUBMIT]), (&json!("Apple M4 Max"), &json!(["machine"])), "and whose machine that is");
    assert_eq!((&a[READ_AT_SUBMIT], &a[BROKEN_REPLIES]), (&json!([]), &json!(0)));
    assert_eq!((&a["graderSha256"], &o["graderSha256"]), (&json!(id), &Value::Null));
    assert!(built.notes.iter().any(|n| n.contains("format 10, since it says what each run ran with")), "{:?}", built.notes);
    assert_eq!(site_refusals(&built.bundle), Vec::<String>::new());
}

#[test]
fn the_site_takes_the_new_keys_only_in_format_10_and_then_every_run_has_them() {
    let b = bench();
    let run = b.run("new", "darkmux:m1", json!({ "ran_with": with_tools() }));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[run], &Stated::default()).unwrap();
    let refused = |change: &dyn Fn(&mut Value)| {
        let mut v = built.bundle.clone();
        change(&mut v);
        site_refusals(&v)
    };
    let below = refused(&|v| v["formatVersion"] = json!(8));
    for key in ["runs[0].ranWith: unknown key below format 10", "runs[0].brokenReplies: unknown key below format 10"] {
        assert!(below.iter().any(|e| e == key), "{below:?}");
    }
    let gone = refused(&|v| {
        v["runs"][0].as_object_mut().unwrap().remove(RAN_WITH);
    });
    assert_eq!(gone, vec!["runs[0].ranWith: missing (use null when not recorded)"]);
    assert_eq!(built.bundle["runs"][0]["ending"], json!({ "reason": "stop", "causedBy": null }));
    assert!(below.iter().any(|e| e == "runs[0].ending: unknown key below format 10"), "{below:?}");
    assert!(below.iter().any(|e| e == "runs[0].graderSha256: unknown key below format 10"), "{below:?}");
    assert!(refused(&|v| v["runs"][0]["stack"]["chip"] = Value::Null).is_empty(), "format 10 may say the machine is not known");
    assert!(refused(&|v| v["formatVersion"] = json!(11)).iter().any(|e| e.contains("reads versions 1 to 10")));
}

/// Why: #1257.
#[test]
fn what_the_user_typed_is_marked_and_what_the_run_recorded_cannot_be_typed() {
    let b = bench();
    let machine = b.machine(Some(b.provenance()));
    let flint = |extra: Value| {
        let mut m = json!({ "ran_with": with_tools() });
        m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        m
    };
    let old = b.run("old", "darkmux:flint", flint(json!({ "darkmux": null, "hardware": null })));
    let typed = Stated {
        engine: Some("rec".into()),
        engine_version: Some("0.9".into()),
        quant: Some("q8".into()),
        darkmux_version: Some("5.3.0".into()),
        hardware: Some(darkmux_types::Hardware::SubmittingMachine),
        ..Default::default()
    };
    let (built, _) = b.gather(&machine, &[old], &typed).unwrap();
    assert_eq!(built.bundle["runs"][0]["stated"], json!(["darkmuxVersion", "machine", "engine", "engineVersion", "quant"]));
    let marked = "old: you stated darkmuxVersion, machine, engine, engineVersion, quant: the bundle marks that";
    assert!(built.notes.iter().any(|n| n == marked), "{:?}", built.notes);

    let new = b.run("new", "darkmux:flint", flint(json!({})));
    let e = b.gather(&machine, std::slice::from_ref(&new), &typed).unwrap_err().to_string();
    assert!(e.contains("these did: new (darkmux 5.4.0)"), "{e}");
    let (built, _) = b.gather(&machine, &[new], &Stated::default()).unwrap();
    assert_eq!(built.bundle["runs"][0]["stated"], json!([]));
}

/// Why: #3397.
#[test]
fn a_hardware_flag_that_decides_is_marked() {
    let b = bench();
    let run = b.run("r", "local-model", json!({ "ran_with": with_tools() }));
    let typed = Stated { hardware: Some(darkmux_types::Hardware::Unknown), ..Default::default() };
    let (built, _) = b.gather(&b.machine(None), &[run], &typed).unwrap();
    assert_eq!(built.bundle["runs"][0]["stated"], json!(["hardware"]));
}

/// Why: #3397. A local run named it in its replies too, and no format below 7 could say so.
#[test]
fn the_model_that_answered_is_always_sent_and_two_are_flagged() {
    let b = bench();
    let machine = b.machine(Some(b.provenance()));
    let answered_by = |name: &str, models: &[&str]| {
        let run = b.run(name, "darkmux:m1", json!({}));
        for m in models {
            b.records(&run, json!({"type": "model.completed", "seq": 1, "ts": b.start + 1, "finish_reason": "stop", "reported_model": m}));
        }
        run
    };
    let one = answered_by("one", &["darkmux:m1", "darkmux:m1"]);
    let (built, _) = b.gather(&machine, &[one], &Stated::default()).unwrap();
    assert_eq!((&built.bundle["formatVersion"], &built.bundle["runs"][0]["stack"]["servedModel"]), (&json!(7), &json!("m1")));

    let two = answered_by("two", &["darkmux:m1", "other"]);
    let (built, _) = b.gather(&machine, std::slice::from_ref(&two), &Stated::default()).unwrap();
    assert_eq!((&built.bundle["formatVersion"], &built.bundle["runs"][0]["stack"]["servedModel"]), (&json!(5), &Value::Null));
    assert!(built.notes.iter().any(|n| n == "two: more than one model answered it, so none is named: a format 5 bundle has no mark for that"), "{:?}", built.notes);

    let new = b.run("new", "darkmux:m1", json!({ "ran_with": with_tools() }));
    let (built, _) = b.gather(&machine, &[two, new], &Stated::default()).unwrap();
    let run = &built.bundle["runs"][0];
    assert_eq!((&built.bundle["formatVersion"], &run["servedModels"]), (&json!(10), &json!(["m1", "other"])));
    assert_eq!(run["stack"]["servedModel"], Value::Null, "one name for it would be a guess");
    assert!(built.notes[0].contains("MORE THAN ONE MODEL answered this run: m1, other"), "{}", built.notes[0]);
}

/// Why: #3312.
#[test]
fn what_the_sandbox_could_reach_is_the_runs_own_record() {
    for (recorded, sent) in [(json!("open"), json!("open")), (json!("model-endpoint"), json!("model-endpoint")), (json!("lan"), Value::Null), (Value::Null, Value::Null)] {
        assert_eq!(network_from(&json!({ "isolation": { "network": recorded } })), sent);
    }
    let b = bench();
    let run = b.run("r", "darkmux:m1", json!({ "ran_with": with_tools() }));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[run], &Stated::default()).unwrap();
    assert!(built.bundle["runs"][0].get("network").is_some_and(Value::is_null), "said to be not recorded, never left out");
}

/// Why: #3999, #3746.
#[test]
fn a_reply_the_server_broke_off_is_counted_when_the_run_went_on_and_refused_when_it_was_the_last() {
    let b = bench();
    let machine = b.machine(Some(b.provenance()));
    let with_replies = |name: &str, faults: &[Value]| {
        let run = b.run(name, "darkmux:m1", json!({ "ran_with": with_tools() }));
        for f in faults {
            b.records(&run, json!({"type": "model.completed", "seq": 1, "ts": b.start + 1, "finish_reason": "stop", "stream_fault": f}));
        }
        run
    };
    let went_on = with_replies("went-on", &[json!("closed_early"), Value::Null]);
    let (built, _) = b.gather(&machine, &[went_on], &Stated::default()).unwrap();
    assert_eq!((&built.bundle["runs"][0][BROKEN_REPLIES], &built.bundle["runs"][0]["passed"]), (&json!(1), &json!(true)));
    assert!(built.notes[0].contains("the model server broke off 1 of its replies, and the run went on"), "{}", built.notes[0]);

    let last = with_replies("last", &[Value::Null, json!("closed_early")]);
    let e = b.gather(&machine, &[last], &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("last: it broke before the model could finish") && e.contains("broke off the last reply"), "{e}");
}
