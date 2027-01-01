use super::*;
use crate::lab::submit::tests::{bench, registry_of, WORKLOAD_DOC};
use crate::lab::submit::{site_refusals, Stated};

fn knob(value: Value, source: &str) -> Value {
    json!({ "value": value, "source": source })
}

/// As a run with tools writes it.
pub(super) fn with_tools() -> Value {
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
            "generation_checkpoint_interval_tokens": knob(Value::Null, "built-in"),
            "max_stall_recoveries": knob(Value::Null, "built-in"),
            "sandbox_memory": knob(json!("4g"), "config"),
        },
        "request": { "max_tokens": 32000, "temperature": 0.2, "reasoning_checkpoint_interval": 500,
            "generation_checkpoint_interval": 4000, "max_stall_recoveries": 3, "assistant_prefill": "restarts" },
        "compaction": { "trigger_tokens": 45875, "threshold_ratio": 0.35, "strategy": "narrative", "bail_after": 5 },
        "engine": "tensorfold",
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
    assert_eq!(limit_of(&got, "generationCheckpointTokens"), (json!(4000), json!("built-in")));
    assert_eq!(limit_of(&got, "stallRecoveries"), (json!(3), json!("built-in")));
    assert_eq!(limit_of(&got, "sandboxMemoryBytes"), (json!(4_294_967_296_u64), json!("config")));
    assert_eq!(got["sampling"], json!({ "temperature": 0.2, "reasoningEffort": null, "assistantPrefill": "restarts" }));
    assert_eq!(got["engine"], "tensorfold");
    assert_eq!(
        got["engineArgs"],
        json!(["--flash-attn", "--draft-model", WITHHELD, "--api-key", WITHHELD, "--max-tokens", "9", "--token=(withheld)", WITHHELD])
    );
    assert_eq!(why, vec!["4 of the model server's arguments withheld (only flags, numbers and a few known words are sent)"]);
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
    assert_eq!(got["sampling"], json!({ "temperature": null, "reasoningEffort": "high", "assistantPrefill": null }));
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

/// Why: #3074 (an inactivity budget of 0 never runs out), #3866 (nor does a reply cap of 0), #1257.
#[test]
fn zero_is_no_limit_only_where_the_run_reads_it_so() {
    let mut ran = with_tools();
    for key in ["max_tokens_per_call", "inactivity_timeout_seconds", "max_turns", "max_tokens", "turn_delay_ms",
        "reasoning_checkpoint_interval_tokens", "generation_checkpoint_interval_tokens", "max_stall_recoveries"] {
        ran["limits"][key] = knob(json!(0), "env");
    }
    let sent = json!({ "max_tokens": 0, "reasoning_checkpoint_interval": 0, "generation_checkpoint_interval": 0,
        "max_stall_recoveries": 0, "timeout_seconds": 0 });
    for request in [sent, Value::Null] {
        let was_sent = request.is_object();
        ran["request"] = request;
        let got = ran_with_from(&json!({ "ran_with": ran }), &[], &mut Vec::new());
        assert_eq!(limit_of(&got, "inactivitySeconds"), (Value::Null, json!("env")));
        if was_sent {
            assert_eq!(limit_of(&got, "replyTokens"), (Value::Null, json!("env")));
            assert_eq!(limit_of(&got, "callSeconds"), (Value::Null, json!("built-in")), "curl reads 0 as no limit");
        }
        // A turn or token budget of 0 stops before the first call, and a check-in every 0 tokens reads every piece.
        for key in ["turns", "totalTokens", "turnDelayMs", "reasoningCheckpointTokens", "generationCheckpointTokens", "stallRecoveries"] {
            assert_eq!(limit_of(&got, key), (json!(0), json!("env")), "{key}");
        }
    }
}

#[test]
fn a_reply_cap_nobody_recorded_is_null_never_no_limit() {
    let mut ran = with_tools();
    ran.as_object_mut().unwrap().remove("request");
    let got = ran_with_from(&json!({ "ran_with": ran }), &[], &mut Vec::new());
    assert_eq!((&got["limits"]["replyTokens"], &got["sampling"]), (&Value::Null, &Value::Null));
    for key in ["generationCheckpointTokens", "stallRecoveries"] {
        assert_eq!(got["limits"][key], Value::Null, "{key}: the runtime's own default, which nothing said");
    }
    assert_eq!(limit_of(&got, "turns"), (json!(80), json!("env")));
    assert_eq!(ran_with_from(&json!({}), &[], &mut Vec::new()), Value::Null);
}

/// Why: #1257: the site compares runs by the window they had, so it is the one the engine served.
#[test]
fn a_new_run_is_shared_as_it_recorded_itself() {
    let b = bench();
    let id = crate::lab::submit::sha256::hex(WORKLOAD_DOC);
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
    assert_eq!((&o["stack"]["chip"], &o[READ_AT_SUBMIT]), (
        &json!("Apple M4 Max"), &json!(["machine", "engine", "engineBackend", "engineVersion", "quant", "weightsHash"])), "and whose machine that is");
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

/// Why: #3776. The site takes no verdict of another document than the run's own.
#[test]
fn a_verdict_of_another_document_is_refused() {
    let b = bench();
    let run = b.run("other", "darkmux:m1", json!({ "ran_with": with_tools(),
        "verify": { "passed": true, "details": "d", "grade": { "passed": true, "checks": [], "grader_sha256": "a".repeat(64) } } }));
    let e = b.gather(&b.machine(None), &[run], &Stated::default()).unwrap_err().to_string();
    assert!(e.contains("other: its workload eval/workloads/pg.json was graded by another document than the one it ran") && e.contains("lab grade <run> --record"), "{e}");
}

fn served_on(engine: Value) -> Value {
    let mut ran = with_tools();
    ran["engine"] = engine;
    json!({ "ran_with": ran })
}

/// Why: #1257.
#[test]
fn every_fact_of_the_engine_read_at_the_submit_says_so() {
    let b = bench();
    let machine = b.machine(Some(b.provenance()));
    let facts = |run: &Value| {
        let s = &run["stack"];
        json!([s["engine"], s["engineBackend"], s["engineVersion"], s["quant"], s["weightsHash"].is_string()])
    };
    let of = |name: &str, engine: Value, stated: &Stated| {
        let (built, _) = b.gather(&machine, &[b.run(name, "darkmux:m1", served_on(engine))], stated).unwrap();
        (built.bundle["runs"][0].clone(), built.notes)
    };
    let all = json!(["LM Studio", "MLX", "mlx-llm 1.13.1", "4bit", true]);
    let (unsaid, _) = of("unsaid", Value::Null, &Stated::default());
    assert_eq!((facts(&unsaid), &unsaid[READ_AT_SUBMIT]), (all.clone(), &json!(["engine", "engineBackend", "engineVersion", "quant", "weightsHash"])));
    let (said, notes) = of("said", json!("lmstudio"), &Stated::default());
    assert_eq!((facts(&said), &said[READ_AT_SUBMIT]), (all, &json!(["engineBackend", "engineVersion", "quant", "weightsHash"])), "it recorded its engine");
    assert!(!notes.iter().any(|n| n.contains("did not record its machine")), "{notes:?}");

    for (engine, shown) in [("tensorfold", "Tensorfold"), ("flint", "Flint")] {
        let (run, notes) = of(engine, json!(engine), &Stated::default());
        assert_eq!(facts(&run), json!([shown, null, null, null, false]), "LM Studio did not serve it, though it lists the model");
        assert_eq!(run[READ_AT_SUBMIT], json!([]));
        assert!(!notes.iter().any(|n| n.contains("LM Studio")), "{notes:?}");
    }

    let weights = Stated { weights_dir: Some(b.weights.clone()), ..Default::default() };
    let (typed, _) = of("typed", json!("lmstudio"), &weights);
    assert_eq!((&typed[READ_AT_SUBMIT], &typed[STATED]), (&json!(["engineBackend", "engineVersion", "quant"]), &json!(["weightsHash"])));

    let engine = Stated { engine: Some("LM Studio".into()), engine_backend: Some("MLX".into()), ..Default::default() };
    let (typed, _) = of("typed-engine", Value::Null, &engine);
    assert_eq!((&typed[READ_AT_SUBMIT], &typed[STATED]), (&json!([]), &json!(["engine", "engineBackend"])));

    // A provider the run named, and one only today's profile names.
    let mut hosted = served_on(Value::Null);
    hosted["model_hardware"] = json!([{ "model": "claude", "from": "provider", "hardware": "unknown", "provider": "Anthropic API" }]);
    let named = b.run("named", "claude", hosted);
    let unnamed = b.run("unnamed", "claude", served_on(Value::Null));
    let mut today = b.machine(None);
    today.registry = registry_of(json!({ "id": "claude", "endpoint": "by-url" }));
    let (built, _) = b.gather(&today, &[named, unnamed], &Stated::default()).unwrap();
    let read: Vec<_> = (0..2).map(|i| (&built.bundle["runs"][i]["stack"]["engine"], &built.bundle["runs"][i][READ_AT_SUBMIT])).collect();
    assert_eq!(read, [(&json!("Anthropic API"), &json!([])), (&json!("Anthropic API"), &json!(["engine"]))]);

    let run = b.run("unlisted", "darkmux:m2", served_on(json!("lmstudio")));
    let (built, _) = b.gather(&machine, &[run], &Stated::default()).unwrap();
    assert_eq!(facts(&built.bundle["runs"][0]), json!(["LM Studio", null, null, null, false]), "the run recorded the engine itself");
    assert!(built.notes.iter().any(|n| n.contains("LM Studio does not list this model")), "{:?}", built.notes);
}

/// Why: #3395. As many as the site takes.
#[test]
fn a_run_that_names_more_models_than_the_site_takes_is_refused() {
    let b = bench();
    let run_of = |name: &str, seats: usize, answered: usize| {
        let mut ran = with_tools();
        ran["models"] = (0..seats).map(|i| json!({ "seat": "compactor", "model": format!("darkmux:c{i}"), "n_ctx": 1, "n_ctx_from": "profile" })).collect();
        let run = b.run(name, "darkmux:m1", json!({ "ran_with": ran }));
        for i in 0..answered {
            // Every other one is a name that is withheld, which counts too.
            let model = if i % 2 == 0 { format!("m{i}") } else { format!("studio:{}", 8000 + i) };
            b.records(&run, json!({"type": "model.completed", "seq": i, "ts": b.start + 1, "finish_reason": "stop", "reported_model": model}));
        }
        b.gather(&b.machine(None), &[run], &Stated::default())
    };
    let (built, _) = run_of("most", 16, 20).unwrap();
    assert_eq!(built.bundle["runs"][0][SERVED_MODELS].as_array().unwrap().len(), 20);
    let e = run_of("seats", 17, 1).unwrap_err().to_string();
    assert!(e.contains("runs[0].ranWith.models: 17 models, and the site takes at most 16"), "{e}");
    let e = run_of("answers", 1, 21).unwrap_err().to_string();
    assert!(e.contains("runs[0].servedModels: 21 models, and the site takes at most 20"), "{e}");
}

/// Why: #1257.
#[test]
fn a_typed_engine_that_is_not_the_one_the_run_recorded_is_refused() {
    let b = bench();
    let machine = b.machine(Some(b.provenance()));
    let typed = |engine: &str, recorded: Value| {
        let run = b.run("r", "darkmux:m1", served_on(recorded));
        b.gather(&machine, &[run], &Stated { engine: Some(engine.into()), ..Default::default() })
    };
    for (engine, recorded, shown) in [("LM Studio", "tensorfold", "Tensorfold"), ("rec", "lmstudio", "LM Studio"), ("Tensorfold", "flint", "Flint"), ("--", "flint", "Flint")] {
        let e = typed(engine, json!(recorded)).unwrap_err().to_string();
        assert!(e.contains(&format!("r: --engine {engine} contradicts what the run recorded: {shown} served it")), "{e}");
    }
    for (engine, recorded) in [("lm-studio", "lmstudio"), ("Tensorfold", "tensorfold"), ("rec", "flint"), ("rec-mlx", "flint"), ("Flint", "flint")] {
        let (built, _) = typed(engine, json!(recorded)).unwrap();
        let run = &built.bundle["runs"][0];
        assert_eq!((&run["stack"]["engine"], &run["stated"]), (&json!(engine), &json!(["engine"])), "the same engine, in the user's words");
    }
    assert!(typed("vLLM", Value::Null).is_ok(), "the run recorded none");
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
    let on_flint = served_on(json!("flint"))["ran_with"].clone();
    let old = b.run("old", "darkmux:flint", flint(json!({ "darkmux": null, "hardware": null, "ran_with": on_flint })));
    let typed = Stated {
        engine: Some("rec".into()),
        engine_version: Some("0.9".into()),
        quant: Some("q8".into()),
        hardware: Some(darkmux_types::Hardware::SubmittingMachine),
        ..Default::default()
    };
    let (built, _) = b.gather(&machine, &[old], &typed).unwrap();
    assert_eq!(built.bundle["runs"][0]["stated"], json!(["machine", "engine", "engineVersion", "quant"]));
    let marked = "old: you stated machine, engine, engineVersion, quant: the bundle marks that";
    assert!(built.notes.iter().any(|n| n == marked), "{:?}", built.notes);

    let new = b.run("new", "darkmux:flint", flint(json!({})));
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
    assert!(built.notes.iter().any(|n| n == "two: the run did not record its engine, so its engine, backend, engine version, quantization and weights are as of now; more than one model answered it, so none is named: a format 5 bundle has no mark for that"), "{:?}", built.notes);

    let new = b.run("new", "darkmux:m1", json!({ "ran_with": with_tools() }));
    let (built, _) = b.gather(&machine, &[two, new], &Stated::default()).unwrap();
    let run = &built.bundle["runs"][0];
    assert_eq!((&built.bundle["formatVersion"], &run["servedModels"]), (&json!(10), &json!(["m1", "other"])));
    assert_eq!(run["stack"]["servedModel"], Value::Null, "one name for it would be a guess");
    assert!(built.notes[0].contains("MORE THAN ONE MODEL answered this run: m1, other"), "{}", built.notes[0]);

    let hidden = b.run("hidden", "darkmux:m1", json!({ "ran_with": with_tools() }));
    for m in ["darkmux:m1", "studio.local:8080", "10.0.0.2"] {
        b.records(&hidden, json!({"type": "model.completed", "seq": 1, "ts": b.start + 1, "finish_reason": "stop", "reported_model": m}));
    }
    let (built, _) = b.gather(&machine, &[hidden], &Stated::default()).unwrap();
    let run = &built.bundle["runs"][0];
    assert_eq!((&run["servedModels"], &run["stack"]["servedModel"]), (&json!([null, null, "m1"]), &Value::Null), "a withheld name is still a model that answered");
    assert!(built.notes[0].contains("MORE THAN ONE MODEL answered this run: (withheld), (withheld), m1"), "{}", built.notes[0]);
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

/// Why: #3395. What nobody thought of is withheld.
#[test]
fn only_flags_numbers_and_known_words_of_the_servers_arguments_leave() {
    for kept in ["--flash-attn", "-c", "--max_tokens", "8192", "0.9", "-1", "true", "OFF", "q8_0", "--kv-bits=4", "--cache-type-k=q8_0"] {
        assert_eq!(shareable_arg(kept, &[]), kept);
    }
    for (given, sent) in [
        ("--draft=/Users/someone/m", "--draft=(withheld)"),
        ("--model=$HOME/m", "--model=(withheld)"),
        ("--env=HF_TOKEN=abc", "--env=(withheld)"),
        ("--header=Authorization: Bearer x", "--header=(withheld)"),
    ] {
        assert_eq!(shareable_arg(given, &[]), sent);
    }
    for withheld in [
        "/opt/models/m", "~/m", "$HOME/m", "models/m", "HF_TOKEN=abc", "hf_abcdef", "sk-ant-1", "Authorization: Bearer x", "X-Key:1",
        "http://10.0.0.2:8080", "someone@example.com", "0.0.0.0", "12345678901234567890", "my-draft", "--a b", "-", "--", "", "-/Users/x", "-psecret",
    ] {
        assert_eq!(shareable_arg(withheld, &[]), WITHHELD, "{withheld}");
    }
    let args = |list: &[&str]| engine_args_json(&list.iter().map(|a| a.to_string()).collect::<Vec<_>>(), &[], &mut Vec::new());
    assert_eq!(args(&["--api-key", "123456", "--pin=4711", "-c", "4096"]), ["--api-key", WITHHELD, "--pin=(withheld)", "-c", "4096"]);
    assert_eq!(args(&["--no-auth", "--max-tokens", "9"]), ["--no-auth", "--max-tokens", "9"]);
    assert_eq!(shareable_arg("--kains-build", &["kains".into()]), WITHHELD);
    assert_eq!(shareable_arg("--kains-build=4", &["kains".into()]), WITHHELD);
}

/// Why: #3395. A password, an account or an address can be a number.
#[test]
fn a_number_that_names_a_person_or_a_machine_is_withheld() {
    let args = |list: &[&str]| engine_args_json(&list.iter().map(|a| a.to_string()).collect::<Vec<_>>(), &[], &mut Vec::new());
    for flag in [
        "--pass", "--db-pwd", "--pw", "--passcode", "--passphrase", "--credential", "--credentials", "--user", "--login", "--account",
        "--phone", "--client-id", "--client_id", "--clientid", "--access", "--ACCESS_ID",
    ] {
        assert_eq!(args(&[flag, "1234"]), [flag, WITHHELD], "{flag}");
        assert_eq!(args(&[&format!("{flag}=1234")]), [format!("{flag}={WITHHELD}")], "{flag}");
    }
    for flag in ["--host", "--bind-address", "--listen", "--server", "--rpc", "--draft-url", "--peer", "--proxy", "--ip"] {
        assert_eq!(args(&[flag, "192.168"]), [flag, WITHHELD], "{flag}");
        assert_eq!(args(&[&format!("{flag}=10.0")]), [format!("{flag}={WITHHELD}")], "{flag}");
    }
    assert_eq!(args(&["--port", "8080", "--top-p", "0.95", "--passes", "3", "--host", "1"]), ["--port", "8080", "--top-p", "0.95", "--passes", "3", "--host", "1"]);
}

/// Why: #3395. An endpoint can name its model by where it is, or by the key it was asked with.
#[test]
fn a_model_name_that_is_an_address_or_a_key_is_withheld() {
    let key = "0123456789abcdef";
    for name in [
        "localhost:8080", "api.acme.com:8080", "studio.local:8080", "m@studio.lan:65535/v1", "http://studio/m", "10.0.0.2", "m@10.0.0.2", "10.0.0.2/m", "10.0.0.2:80",
        "studio.local/model", "Studio.Local", "host-0a1b2c3d.tailnet-0123456789.ts.net/m", "localhost/m", &format!("sk-{key}"), &format!("org/SK-proj_{key}"), "sk-ant-api03-abcd_efgh",
    ] {
        let mut ran = with_tools();
        ran["models"][0]["model"] = json!(name);
        let mut why = Vec::new();
        assert_eq!(ran_with_from(&json!({ "ran_with": ran }), &[], &mut why)["models"][0]["model"], Value::Null, "{name}");
        assert!(why.iter().any(|w| w.contains("ranWith.models.model withheld")) && !why.iter().any(|w| w.contains(name)), "{why:?}");
    }
    for name in ["qwen3:14", "foo:1234-q4", "acme/sk-7b", "qwen2.5:14", "llama3.2:1234/q4", "m.localized/x", "task-0123456789abcdef", "qwen3:4b", "qwen3.6-35b-a3b", "claude-3-5-sonnet-20241022-v2:0", "task-1", "gemma-3.1.0", "org/model@4bit"] {
        let mut ran = with_tools();
        ran["models"][0]["model"] = json!(name);
        assert_eq!(ran_with_from(&json!({ "ran_with": ran }), &[], &mut Vec::new())["models"][0]["model"], name);
    }

    let b = bench();
    let on_flint = served_on(json!("flint"))["ran_with"].clone();
    let run = b.run("r", "studio.local:8080", json!({ "served_model": "sk-ant-api03-abcd_efgh", "ran_with": on_flint }));
    let (built, _) = b.gather(&b.machine(None), &[run], &Stated { engine: Some("rec".into()), hardware: Some(darkmux_types::Hardware::SubmittingMachine), ..Default::default() }).unwrap();
    let run = &built.bundle["runs"][0];
    assert_eq!((&run["stack"]["model"], &run["stack"]["servedModel"], &run["servedModels"]), (&Value::Null, &Value::Null, &json!([null])));
    assert!(!built.bundle.to_string().contains("studio.local") && !built.bundle.to_string().contains("sk-ant"), "{}", built.bundle);
    assert!(built.notes[0].contains("model withheld") && built.notes[0].contains("servedModel withheld"), "{}", built.notes[0]);
}

/// Why: #3395. A manifest is a file anybody can edit, and the site shows these as they are.
#[test]
fn a_recorded_value_darkmux_never_writes_is_withheld() {
    let sent = |at: &str, value: Value| {
        let mut ran = with_tools();
        ran["limits"]["detection_degeneracy_policy"] = knob(json!("conclude"), "config");
        ran["compaction"]["custom_instructions_sha256"] = json!("3".repeat(64));
        ran["request"]["reasoning_effort"] = json!("high");
        *ran.pointer_mut(at).unwrap() = value;
        let mut why = Vec::new();
        let got = ran_with_from(&json!({ "ran_with": ran }), &[], &mut why);
        (got, why.iter().any(|w| w.contains("is not one darkmux writes")))
    };
    for (at, key) in [
        ("/system_sha256", "/systemSha256"),
        ("/role/json_sha256", "/role/jsonSha256"),
        ("/role/md_sha256", "/role/mdSha256"),
        ("/role/preamble_sha256", "/role/preambleSha256"),
        ("/compaction/custom_instructions_sha256", "/compaction/customInstructionsSha256"),
    ] {
        for bad in ["Kain".to_string(), "G".repeat(64), "A".repeat(64), "a".repeat(63)] {
            let (got, said) = sent(at, json!(bad));
            assert_eq!((got.pointer(key), said), (Some(&Value::Null), true), "{at} {bad}");
        }
        let (got, said) = sent(at, json!("a".repeat(64)));
        assert_eq!((got.pointer(key), said), (Some(&json!("a".repeat(64))), false), "{at}");
    }
    for (at, key, good, withheld) in [
        ("/compaction/strategy", "/compaction/strategy", "structured-slot", Value::Null),
        ("/limits/detection_degeneracy_policy/value", "/limits/degeneracyPolicy", "warn", Value::Null),
        ("/request/reasoning_effort", "/sampling/reasoningEffort", "xhigh", json!(WITHHELD)),
        ("/request/assistant_prefill", "/sampling/assistantPrefill", "continues", Value::Null),
    ] {
        let (got, said) = sent(at, json!("kain's own"));
        assert_eq!((got.pointer(key), said), (Some(&withheld), true), "{at}: a null effort would say none was sent");
        let (got, said) = sent(at, json!(good));
        let got = got.pointer(key).unwrap();
        assert_eq!((got.get("value").unwrap_or(got), said), (&json!(good), false), "{at}");
    }
    assert_eq!(sent("/request/reasoning_effort", json!("sk-abc")).0["sampling"]["reasoningEffort"], WITHHELD);

    let graded = |sha: &str| json!({ "verify": { "passed": true, "grade": { "grader_sha256": sha } } });
    let of = |sha: &str| super::super::bundle_run("r", &graded(sha), &json!({}), &Default::default(), &crate::lab::submit::tests::stack(), &[])[GRADER].clone();
    assert_eq!((of("Kain"), of(&"b".repeat(64))), (Value::Null, json!("b".repeat(64))));
}

/// Why: #3999. Landlock holds none, which is not the same as not recorded.
#[test]
fn a_sandbox_that_holds_no_memory_limit_says_so() {
    let bounds = |memory: Value| {
        let mut ran = with_tools();
        ran["limits"]["sandbox_memory"] = memory;
        ran_with_from(&json!({ "ran_with": ran }), &[], &mut Vec::new())
    };
    assert_eq!(limit_of(&bounds(knob(Value::Null, "config")), "sandboxMemoryBytes"), (Value::Null, json!("config")));
    assert!(bounds(knob(Value::Null, "config"))["limits"]["sandboxMemoryBytes"].is_object());
    for unread in [Value::Null, knob(json!("lots"), "config")] {
        assert_eq!(bounds(unread)["limits"]["sandboxMemoryBytes"], Value::Null);
    }
}

#[test]
fn a_budget_of_no_recoveries_is_zero_and_not_no_limit() {
    let mut ran = with_tools();
    ran["request"]["max_stall_recoveries"] = json!(0);
    ran["limits"]["max_stall_recoveries"] = knob(json!(0), "env");
    let got = ran_with_from(&json!({ "ran_with": ran }), &[], &mut Vec::new());
    assert_eq!(limit_of(&got, "stallRecoveries"), (json!(0), json!("env")));
}
