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
    let hardware = json!({ "chip": "Apple M2", "ram_gb": 8, "accelerator": "Vulkan", "machine_id": id });
    let new = b.run("new", "darkmux:m1", json!({ "ran_with": with_tools(), "hardware": hardware,
        "verify": { "passed": true, "details": "d", "grade": { "passed": true, "checks": [], "grader_sha256": id } } }));
    let old = b.run("old", "darkmux:m1", json!({}));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[new, old], &Stated::default()).unwrap();
    assert_eq!(built.bundle["formatVersion"], 10);
    let (a, o) = (&built.bundle["runs"][0], &built.bundle["runs"][1]);
    assert_eq!(a["stack"]["contextLength"], 131072, "not the 65536 the profile asked for");
    assert_eq!((a["stack"]["chip"].as_str(), a["stack"]["machineId"].as_str()), (Some("Apple M2"), Some(id.as_str())));
    assert!(o.get(RAN_WITH).is_some_and(Value::is_null) && o["stack"][MACHINE_ID].is_null(), "an old run beside it says so: {o}");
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
    for key in ["runs[0].ranWith: unknown key below format 10", "runs[0].stack.machineId: unknown key below format 10"] {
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
