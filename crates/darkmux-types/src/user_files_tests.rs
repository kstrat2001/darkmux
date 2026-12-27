use super::*;
use serde::Deserialize;
use serde_json::json;

#[allow(dead_code)] // kept: serde-read-only probe type; its fields exist only to shape the generated JSON schema
#[derive(Deserialize, JsonSchema)]
struct Inner {
    port: Option<u16>,
    host: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    extras: serde_json::Map<String, Value>,
}

#[allow(dead_code)] // kept: serde-read-only probe type; its fields exist only to shape the generated JSON schema
#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Shape {
    Circle { radius: f64 },
    Square { side: f64 },
}

#[allow(dead_code)] // kept: serde-read-only probe type; its fields exist only to shape the generated JSON schema
#[derive(Deserialize, JsonSchema)]
struct Probe {
    #[serde(default)]
    schema_version: Option<String>,
    #[serde(default)]
    redis: Option<Inner>,
    #[serde(default)]
    list: Vec<Inner>,
    #[serde(default)]
    by_name: BTreeMap<String, Inner>,
    #[serde(default)]
    free: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    anything: Option<Value>,
    #[serde(default)]
    shape: Option<Shape>,
    #[serde(rename = "type", default)]
    ty: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    extras: serde_json::Map<String, Value>,
}

fn paths(keys: &[KeyIssue]) -> Vec<&str> {
    keys.iter().map(|k| k.path.as_str()).collect()
}

fn closest_of(k: &KeyIssue) -> Option<&str> {
    match &k.issue {
        Issue::Unknown { closest, .. } => closest.as_deref(),
        Issue::Retired(_) | Issue::Removed(_) | Issue::WrongType { .. } | Issue::Missing { .. } | Issue::Rule(_) | Issue::Duplicate(_) => None,
    }
}

#[test]
fn closest_names_the_nearest_candidate_and_the_first_of_a_tie() {
    assert_eq!(closest("hsot", ["host", "port"]), Some("host"));
    assert_eq!(closest("xy", ["ab", "cd"]), Some("ab"), "a tie keeps the first");
    assert_eq!(closest("anything", std::iter::empty()), None);
    assert_eq!(edit_distance("kitten", "sitting"), 3);
}

#[test]
fn known_keys_at_every_level_pass() {
    let doc = json!({
        "redis": {"port": 1, "host": "h"},
        "list": [{"port": 2}],
        "by_name": {"any-name": {"host": "x"}},
        "free": {"whatever": 1, "nested": {"also": true}},
        "anything": {"x": {"y": 1}},
        "shape": {"kind": "circle", "radius": 1.0},
        "type": "t",
    });
    assert_eq!(key_issues::<Probe>(&doc, &no_retired), vec![]);
}

#[test]
fn an_unknown_top_level_key_names_the_closest_valid_key() {
    let keys = key_issues::<Probe>(&json!({"rediss": {}}), &no_retired);
    assert_eq!(paths(&keys), ["rediss"]);
    assert_eq!(closest_of(&keys[0]), Some("redis"));
    let msg = keys[0].to_string();
    assert!(msg.contains("unknown key `rediss`") && msg.contains("did you mean `redis`?"), "{msg}");
    assert!(msg.contains("valid keys here: anything, by_name, free, list, redis, schema_version, shape, type"), "{msg}");
}

#[test]
fn an_unknown_nested_key_names_its_full_path_and_the_closest_sibling() {
    let keys = key_issues::<Probe>(&json!({"redis": {"hots": "h"}}), &no_retired);
    assert_eq!(paths(&keys), ["redis.hots"]);
    assert_eq!(closest_of(&keys[0]), Some("redis.host"));
}

#[test]
fn keys_inside_arrays_maps_and_enum_variants_are_checked() {
    let doc = json!({
        "list": [{"port": 1}, {"prot": 2}],
        "by_name": {"a": {"hst": "x"}},
        "shape": {"kind": "square", "sid": 2.0},
    });
    let keys = key_issues::<Probe>(&doc, &no_retired);
    // The `kind` tag picks `square`, so its missing `side` is named before the typo meant for it.
    assert_eq!(paths(&keys), ["list[1].prot", "by_name.a.hst", "shape.side", "shape.sid"]);
    assert_eq!(closest_of(&keys[0]), Some("list[1].port"));
    assert!(matches!(keys[2].issue, Issue::Missing { .. }), "{keys:?}");
    assert_eq!(closest_of(&keys[3]), Some("shape.side"));
}

#[test]
fn a_comment_key_is_valid_at_every_level() {
    let doc = json!({"_comment": "why", "redis": {"_comment": "and here"}, "list": [{"_comment": 1}]});
    assert_eq!(key_issues::<Probe>(&doc, &no_retired), vec![]);
}

#[test]
fn free_maps_and_untyped_values_take_any_key() {
    let doc = json!({"free": {"a": 1}, "anything": {"deep": {"er": 1}}});
    assert_eq!(key_issues::<Probe>(&doc, &no_retired), vec![]);
}

#[test]
fn a_retired_key_names_its_replacement_instead_of_a_guess() {
    let retired = |p: &str| (p == "list.old").then(|| "renamed to `list.port`".to_string());
    let keys = key_issues::<Probe>(&json!({"list": [{"old": 1}]}), &retired);
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].issue, Issue::Retired("renamed to `list.port`".into()));
    assert_eq!(keys[0].to_string(), "unknown key `list[0].old`: renamed to `list.port`");
}

#[test]
fn a_retired_key_under_a_map_is_looked_up_with_the_map_key_as_a_wildcard() {
    let retired = |p: &str| (p == "by_name.*.old").then(|| "removed".to_string());
    let keys = key_issues::<Probe>(&json!({"by_name": {"any": {"old": 1}}}), &retired);
    assert_eq!(keys[0].to_string(), "unknown key `by_name.any.old`: removed");
}

/// A field named nowhere else in darkmux: only a schema derived from the type can know it.
#[test]
fn a_new_field_is_valid_without_being_listed_anywhere() {
    #[allow(dead_code)] // kept: serde-read-only probe type; its fields exist only to shape the generated JSON schema
    #[derive(Deserialize, JsonSchema)]
    struct Fresh {
        zanzibar_quokka_ratio: Option<u8>,
        #[serde(default)]
        nested_quokka: Option<Inner>,
    }
    let doc = json!({"zanzibar_quokka_ratio": 3, "nested_quokka": {"port": 1}});
    assert_eq!(key_issues::<Fresh>(&doc, &no_retired), vec![]);
    let keys = key_issues::<Fresh>(&json!({"zanzibar_quokka_rati": 3}), &no_retired);
    assert_eq!(closest_of(&keys[0]), Some("zanzibar_quokka_ratio"));
}

#[test]
fn not_json_is_a_problem_and_a_clean_file_is_none() {
    let p = Path::new("x.json");
    let bad = check_text::<Probe>(UserFileKind::Role, p, "{\"redis\": ", &no_retired).unwrap();
    assert!(matches!(bad.problem, Problem::NotJson(_)), "{bad:?}");
    assert!(bad.to_string().starts_with("role manifest x.json: not valid JSON"), "{bad}");
    assert_eq!(check_text::<Probe>(UserFileKind::Role, p, "{\"redis\": {}}", &no_retired), None);
}

#[test]
fn a_file_problem_names_the_kind_the_file_and_every_key() {
    let p = Path::new("/tmp/r.json");
    let fp = check_text::<Probe>(UserFileKind::Role, p, r#"{"rediss": 1, "redis": {"hots": 1}}"#, &no_retired).unwrap();
    let msg = fp.to_string();
    assert!(msg.starts_with("role manifest /tmp/r.json: "), "{msg}");
    assert!(msg.contains("`rediss`: did you mean `redis`?") && msg.contains("`redis.hots`: did you mean `redis.host`?"), "{msg}");
}

#[test]
fn check_dir_reads_every_json_file_and_skips_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.json"), r#"{"redis": {}}"#).unwrap();
    std::fs::write(dir.path().join("b.json"), r#"{"lst": []}"#).unwrap();
    std::fs::write(dir.path().join("c.md"), r#"{"lst": []}"#).unwrap();
    let problems = check_dir::<Probe>(UserFileKind::Workload, dir.path(), &no_retired);
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].path, dir.path().join("b.json"));
    assert_eq!(check_dir::<Probe>(UserFileKind::Workload, &dir.path().join("absent"), &no_retired), vec![]);
}


/// Why: #3057.
fn config_keys(doc: Value) -> Vec<KeyIssue> {
    let keys = key_issues::<crate::config::DarkmuxConfig>(&doc, &config_retired);
    assert!(!keys.is_empty(), "expected unknown keys in {doc}");
    keys
}

fn config_problem(text: &str) -> Option<FileProblem> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, text).unwrap();
    config_json_problem_at(&path)
}

#[test]
fn config_unknown_top_level_key_names_the_closest() {
    let keys = config_keys(json!({"machine_idd": "m"}));
    assert_eq!(paths(&keys), ["machine_idd"]);
    assert_eq!(closest_of(&keys[0]), Some("machine_id"));
}

#[test]
fn config_unknown_nested_key_names_the_closest() {
    let keys = config_keys(json!({"runtime": {"thermal": {"pase_at": "serious"}}}));
    assert_eq!(paths(&keys), ["runtime.thermal.pase_at"]);
    assert_eq!(closest_of(&keys[0]), Some("runtime.thermal.pause_at"));
    let keys = config_keys(json!({"redis": {"hots": "127.0.0.1"}}));
    assert_eq!(closest_of(&keys[0]), Some("redis.host"));
}

#[test]
fn config_near_miss_in_a_list_item_names_the_closest() {
    let keys = config_keys(json!({"hooks": {"rules": [{"file": "/tmp/x", "matc": {}}]}}));
    assert_eq!(paths(&keys), ["hooks.rules[0].matc"]);
    assert_eq!(closest_of(&keys[0]), Some("hooks.rules[0].match"));
}

#[test]
fn config_retired_keys_name_their_replacement() {
    let keys = config_keys(json!({"remote": {"max_tokens_per_execution": 5}, "dirs": {"notebook": "/x"}}));
    let msgs: Vec<String> = keys.iter().map(ToString::to_string).collect();
    assert!(msgs.iter().any(|m| m.contains("`remote`: removed in 5.0") && m.contains("endpoints.<id>.limits")), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("`dirs.notebook`: removed in 5.0")), "{msgs:?}");
}

/// Why: #3036.
#[test]
fn config_dirs_ack_is_named_as_retired() {
    let keys = config_keys(json!({"dirs": {"ack": "/x"}}));
    assert_eq!(keys.len(), 1, "{keys:#?}");
    assert!(matches!(keys[0].issue, Issue::Retired(_)), "{keys:#?}");
    let msg = keys[0].to_string();
    assert!(msg.contains("`dirs.ack`: removed in 5.0"), "{msg}");
}

/// A hook rule's `match` takes any `payload.<path>` predicate (and a
/// `_comment` note); `role_profiles` takes any role id.
#[test]
fn config_hook_match_payload_keys_and_role_profiles_are_free() {
    let doc = json!({
        "hooks": {"rules": [{"file": "/tmp/x", "match": {
            "action": "a", "payload.tool_name": "create_finding", "payload.ok": true,
            "payload.detections.count": 2, "_comment": "findings only",
        }}]},
        "role_profiles": {"any-role": "p"},
    });
    assert_eq!(config_problem(&doc.to_string()), None);
}

/// A misspelled `level` once sent every `dispatch.*` record to a webhook meant for errors.
#[test]
#[serial_test::serial]
fn a_hook_match_key_that_is_no_field_and_no_payload_predicate_is_refused() {
    let text = r#"{"hooks":{"rules":[{"match":{"action":"dispatch.*","levle":"error","paylod.ok":true,"tool":"x","payload.":1},"http":"http://127.0.0.1:9/x"}]}}"#;
    let found = config_check_text(Path::new("config.json"), text).refusal.expect("refused");
    let Problem::Keys(keys) = &found.problem else { panic!("expected key issues, got {found}") };
    let refused = ["hooks.rules[0].match.levle", "hooks.rules[0].match.\"paylod.ok\"", "hooks.rules[0].match.\"payload.\"", "hooks.rules[0].match.tool"];
    let mut found_paths = paths(keys);
    found_paths.sort();
    let mut want = refused.to_vec();
    want.sort();
    assert_eq!(found_paths, want, "a payload predicate names a path");
    let issue = |p: &str| keys.iter().find(|k| k.path == p).unwrap();
    assert_eq!(closest_of(issue("hooks.rules[0].match.levle")), Some("hooks.rules[0].match.level"));
    assert_eq!(closest_of(issue("hooks.rules[0].match.\"paylod.ok\"")), Some("hooks.rules[0].match.\"payload.ok\""));
    let msg = issue("hooks.rules[0].match.levle").to_string();
    assert!(msg.contains("payload.<field>"), "names the predicate form among the valid keys: {msg}");

    let cfg: crate::config::DarkmuxConfig = serde_json::from_str(text).unwrap();
    let _guard = crate::config_access::set_config_for_test(cfg);
    for scope in Scope::ALL {
        let refusal = crate::config_enum::preflight(scope).expect_err("refused").to_string();
        assert!(refusal.contains("unknown key `hooks.rules[0].match.levle`: did you mean `hooks.rules[0].match.level`?"), "{scope:?}: {refusal}");
    }
}

/// What `darkmux init` writes must never be refused.
#[test]
fn the_init_written_config_has_no_unknown_keys() {
    let init = serde_json::to_string(&crate::config::DarkmuxConfig::with_defaults()).unwrap();
    assert_eq!(config_problem(&init), None);
}

#[test]
fn config_syntax_error_is_reported_not_json() {
    let p = config_problem("{\"redis\": ").unwrap();
    assert!(matches!(p.problem, Problem::NotJson(_)), "{p:?}");
    assert_eq!(config_json_problem_at(Path::new("/nonexistent/darkmux/config.json")), None);
}

/// A struct whose `extras` forgets `#[schemars(skip)]` shows up here and fails this test.
#[test]
fn open_objects_are_declared() {
    // Open in the schema only: the config gate refuses an extra key that is not `payload.<path>`.
    assert_eq!(open_objects::<crate::config::DarkmuxConfig>(), ["HookMatch"]);
    assert_eq!(open_objects::<crate::ProfileRegistry>(), Vec::<String>::new());
}

#[test]
fn every_kind_has_a_label_and_the_scope_table_is_what_the_docs_say() {
    for k in UserFileKind::ALL {
        assert!(!k.label().is_empty());
    }
    assert_eq!(UserFileKind::Config.scopes(), &Scope::ALL);
    assert!(UserFileKind::Role.scopes().contains(&Scope::Dispatch));
    assert!(!UserFileKind::Workload.scopes().contains(&Scope::MissionLaunch));
}

/// Every entry point's preflight refuses a `config.json` with an unknown
/// key (every scope consumes `config.json`), naming the key and the closest.
#[test]
#[serial_test::serial]
fn every_preflight_refuses_an_unknown_config_key() {
    let cfg: crate::config::DarkmuxConfig = serde_json::from_str(r#"{"redis": {"hots": "h"}}"#).unwrap();
    let _guard = crate::config_access::set_config_for_test(cfg);
    for scope in Scope::ALL {
        let refusal = crate::config_enum::preflight(scope).expect_err("refused").to_string();
        assert!(refusal.contains("unknown key `redis.hots`: did you mean `redis.host`?"), "{scope:?}: {refusal}");
    }
    drop(_guard);
    for scope in Scope::ALL {
        assert_eq!(crate::config_enum::preflight(scope), Ok(()), "a clean config passes ({scope:?})");
    }
}

/// A test build never reads the developer's own darkmux state, so no test
/// here passes or fails on what `~/.darkmux` holds.
#[test]
fn a_test_build_skips_the_operators_own_state() {
    let home = dirs::home_dir().unwrap();
    assert!(is_operator_state(&home.join(".darkmux/config.json")));
    assert!(is_operator_state(&home.join(".config/darkmux/profiles.json")));
    assert!(!is_operator_state(&home.join("elsewhere/config.json")));
    assert_eq!(check_path::<Probe>(UserFileKind::Config, &home.join(".darkmux/config.json"), &no_retired), None);
}


fn wrong_type(k: &KeyIssue) -> Option<(&str, &str)> {
    match &k.issue {
        Issue::WrongType { expected, got } => Some((expected.as_str(), got.as_str())),
        _ => None,
    }
}

/// One mistyped value would drop every setting to its default (Redis and audit off).
#[test]
fn a_mistyped_config_value_is_named_with_its_expected_type() {
    let text = r#"{"redis": {"enabled": true, "port": "x"}, "audit": {"enabled": true}}"#;
    assert!(serde_json::from_str::<crate::config::DarkmuxConfig>(text).is_err(), "precondition: the typed load fails");
    let keys = config_keys(serde_json::from_str(text).unwrap());
    assert_eq!(paths(&keys), ["redis.port"]);
    assert_eq!(wrong_type(&keys[0]), Some(("an integer from 0 to 65535", "a string")));
    assert_eq!(keys[0].to_string(), "`redis.port` must be an integer from 0 to 65535, got a string");
}

#[test]
fn wrong_types_are_found_at_every_level_and_in_every_json_type() {
    let doc = json!({
        "redis": {"port": 70000, "enabled": "yes"},
        "hooks": {"rules": [{"file": 5}]},
        "role_profiles": {"coder": ["not", "a", "string"]},
        "machine_id": null,
    });
    let keys = config_keys(doc);
    let found: Vec<(&str, Option<(&str, &str)>)> = keys.iter().map(|k| (k.path.as_str(), wrong_type(k))).collect();
    assert_eq!(
        found,
        [
            ("redis.port", Some(("an integer from 0 to 65535", "an integer that does not fit"))),
            ("redis.enabled", Some(("true or false", "a string"))),
            ("hooks.rules[0].file", Some(("a string", "an integer"))),
            ("role_profiles.coder", Some(("a string", "a list"))),
        ]
    );
}

#[test]
fn enum_variants_free_values_and_null_options_are_accepted_or_named() {
    let ok = json!({"shape": {"kind": "square", "side": 2}, "anything": [1, {"x": null}], "redis": null, "type": null});
    assert_eq!(key_issues::<Probe>(&ok, &no_retired), vec![]);
    let bad = key_issues::<Probe>(&json!({"shape": {"kind": "hexagon"}, "list": {"port": 1}}), &no_retired);
    let found: Vec<(&str, Option<(&str, &str)>)> = bad.iter().map(|k| (k.path.as_str(), wrong_type(k))).collect();
    assert_eq!(found, [("shape.kind", Some(("`circle` or `square`", "a string that does not fit"))), ("list", Some(("a list", "an object")))]);
}

/// Each JSON-schema type name holds exactly its JSON values; an unknown
/// name holds nothing.
#[test]
fn type_holds_matches_each_schema_type_name() {
    let values = [json!(null), json!(true), json!(3), json!(1.5), json!("s"), json!([1]), json!({"k": 1})];
    let holds = |t: &str| values.iter().filter(|v| type_holds(t, v)).cloned().collect::<Vec<Value>>();
    assert_eq!(holds("null"), [json!(null)]);
    assert_eq!(holds("boolean"), [json!(true)]);
    assert_eq!(holds("integer"), [json!(3)]);
    assert_eq!(holds("number"), [json!(3), json!(1.5)]);
    assert_eq!(holds("string"), [json!("s")]);
    assert_eq!(holds("array"), [json!([1])]);
    assert_eq!(holds("object"), [json!({"k": 1})]);
    assert_eq!(holds("tuple"), Vec::<Value>::new());
}

/// Each JSON type has its operator words.
#[test]
fn json_type_names_each_json_type() {
    let named: Vec<&str> = [json!(null), json!(false), json!(-3), json!(u64::MAX), json!(1.5), json!("s"), json!([]), json!({})].iter().map(json_type).collect();
    assert_eq!(named, ["null", "a boolean", "an integer", "an integer", "a number", "a string", "a list", "an object"]);
}

/// Every JSON type is named, never shown: no part of any wrong value
/// reaches the message, whatever its type or length.
#[test]
fn every_wrong_value_is_named_by_its_json_type_alone() {
    let secret = "s3cret-".repeat(30);
    let cases = [
        (json!({"type": [secret.clone()]}), "a list"),
        (json!({"type": {"k": secret.clone()}}), "an object"),
        (json!({"type": 4.5}), "a number"),
        (json!({"type": 12345}), "an integer"),
        (json!({"type": true}), "a boolean"),
        (json!({"redis": {"port": secret.clone()}}), "a string"),
        (json!({"redis": {"port": -1}}), "an integer that does not fit"),
        (json!({"redis": {"port": 1.5}}), "a number"),
        (json!({"shape": {"kind": secret.clone()}}), "a string that does not fit"),
    ];
    for (doc, want) in cases {
        let keys = key_issues::<Probe>(&doc, &no_retired);
        assert_eq!(keys.len(), 1, "{doc}: {keys:?}");
        assert_eq!(wrong_type(&keys[0]).map(|(_, got)| got), Some(want), "{doc}");
        let shown = keys[0].to_string();
        assert!(!shown.contains("s3cret") && !shown.contains("12345") && !shown.contains("4.5"), "{shown}");
    }
}

/// What `darkmux init` writes and a clean config have no wrong types either.
#[test]
fn the_init_written_config_has_no_wrong_types() {
    let init = serde_json::to_value(crate::config::DarkmuxConfig::with_defaults()).unwrap();
    assert_eq!(key_issues::<crate::config::DarkmuxConfig>(&init, &no_retired), vec![]);
}

/// `accept_work` would read `_comment` as a peer and serde fails the whole load.
#[test]
fn a_comment_key_inside_a_map_is_an_entry_not_a_note() {
    let text = r#"{"fleet": {"accept_work": {"_comment": "why", "peer": {}}}, "redis": {"enabled": true}}"#;
    assert!(serde_json::from_str::<crate::config::DarkmuxConfig>(text).is_err(), "precondition: serde refuses it");
    let keys = config_keys(serde_json::from_str(text).unwrap());
    assert_eq!(paths(&keys), ["fleet.accept_work._comment"]);
    assert!(matches!(keys[0].issue, Issue::WrongType { .. }), "{keys:?}");
    // In a free map (`role_profiles` is string -> string) it is a checked entry too.
    let keys = config_keys(json!({"role_profiles": {"_comment": 5}}));
    assert_eq!(paths(&keys), ["role_profiles._comment"]);
}


fn refused_paths(fp: &FileProblem) -> Vec<String> {
    match &fp.problem {
        Problem::Keys(keys) => keys.iter().filter(|k| matches!(k.issue, Issue::Duplicate(_))).map(|k| k.path.clone()).collect(),
        other => panic!("expected key issues, got {other:?}"),
    }
}

/// A `Value` keeps only the last copy, so the gate once passed a file whose typed load dropped every
/// setting to default. Why: #3642.
#[test]
fn a_duplicate_config_key_is_refused_naming_its_path() {
    let text = r#"{"machine_id":"a","redis":{"enabled":true},"machine_id":"b"}"#;
    let err = serde_json::from_str::<crate::config::DarkmuxConfig>(text).unwrap_err();
    assert!(err.to_string().contains("duplicate field `machine_id`"), "precondition: the typed load fails: {err}");
    let found = config_check_text(Path::new("config.json"), text).refusal.expect("a duplicate key is refused");
    assert_eq!(refused_paths(&found), ["machine_id"]);
    let msg = found.to_string();
    assert!(msg.starts_with("config config.json: "), "names the file: {msg}");
    assert!(msg.contains("duplicate key `machine_id`"), "{msg}");
    assert!(config_problem(text).is_some(), "the file on disk is refused too (doctor's path)");
}

/// At any depth: a nested block, a list item, a map entry, and the same key
/// three times is one finding.
#[test]
fn a_duplicate_key_is_refused_at_every_depth() {
    let text = r#"{"redis":{"port":1,"enabled":true,"port":2},
        "hooks":{"rules":[{"file":"a","file":"b"}]},
        "role_profiles":{"coder":"x","coder":"y","coder":"z"}}"#;
    let found = config_check_text(Path::new("config.json"), text).refusal.expect("refused");
    assert_eq!(refused_paths(&found), ["redis.port", "hooks.rules[0].file", "role_profiles.coder"]);
}

fn repeats(fp: &FileProblem) -> Vec<(&str, Repeat)> {
    match &fp.problem {
        Problem::Keys(keys) => keys
            .iter()
            .filter_map(|k| match k.issue {
                Issue::Duplicate(r) => Some((k.path.as_str(), r)),
                _ => None,
            })
            .collect(),
        other => panic!("expected key issues, got {other:?}"),
    }
}

/// A repeated `_comment` is a common idiom the typed load accepts.
#[test]
fn a_repeated_comment_note_is_not_refused() {
    for text in [r#"{"_comment":"a","machine_id":"x","_comment":"b"}"#, r#"{"redis":{"_comment":"a","enabled":true,"_comment":"b"}}"#] {
        assert!(serde_json::from_str::<crate::config::DarkmuxConfig>(text).is_ok(), "precondition: it loads: {text}");
        assert_eq!(config_check_text(Path::new("config.json"), text).refusal, None, "{text}");
    }
}

/// A repeated map entry or unknown key loads with only the last copy used: still refused, said truthfully.
#[test]
fn each_repeat_is_named_for_what_it_costs() {
    let entry = r#"{"role_profiles":{"coder":"p","coder":"q"}}"#;
    let loaded: crate::config::DarkmuxConfig = serde_json::from_str(entry).expect("precondition: a repeated map entry loads");
    assert_eq!(loaded.role_profiles.as_ref().and_then(|m| m.get("coder")).map(String::as_str), Some("q"), "the last copy is used");
    let text = r#"{"machine_id":"a","role_profiles":{"coder":"p","coder":"q"},"zz":1,"zz":2,"machine_id":"b"}"#;
    let found = config_check_text(Path::new("config.json"), text).refusal.expect("refused");
    assert_eq!(repeats(&found), [("machine_id", Repeat::Field), ("role_profiles.coder", Repeat::Entry), ("zz", Repeat::Entry)]);
    let msg = found.to_string();
    assert!(msg.contains("duplicate key `machine_id`: it is written more than once in the same object, so the file fails to load"), "{msg}");
    assert!(msg.contains("duplicate key `role_profiles.coder`: it is written more than once in the same object, and only the last copy is used"), "{msg}");
}

/// A kind whose loader reads a `serde_json::Value` first (the registry, a
/// rule) keeps the last copy of every key, a named field included.
#[test]
fn a_kind_read_through_a_value_names_every_repeat_as_last_copy() {
    let text = r#"{"redis": {"host": "a", "host": "b"}}"#;
    for (kind, want) in [(UserFileKind::Profiles, Repeat::Entry), (UserFileKind::Rule, Repeat::Entry), (UserFileKind::Role, Repeat::Field)] {
        let fp = check_text::<Probe>(kind, Path::new("/x/f.json"), text, &no_retired).expect("refused");
        assert_eq!(repeats(&fp), [("redis.host", want)], "{kind:?}");
    }
}

/// A repeat inside a free-form value (no schema below it) keeps its last
/// copy, and so does one beside a refused unknown key.
#[test]
fn a_repeat_inside_a_free_value_is_a_last_copy_entry() {
    let fp = check_text::<Probe>(UserFileKind::Role, Path::new("/x/f.json"), r#"{"anything": {"k": 1, "k": 2}}"#, &no_retired).expect("refused");
    assert_eq!(repeats(&fp), [("anything.k", Repeat::Entry)]);
}

/// A type that counts how often it is deserialized: the trial loads that
/// classify repeats are the gate's only typed loads.
struct Counted;

static LOADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl<'de> Deserialize<'de> for Counted {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        LOADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Value::deserialize(d).map(|_| Counted)
    }
}

impl JsonSchema for Counted {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Counted".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "object"})
    }
}

/// Past the cap a repeat is refused unjudged, so a hostile file cannot stall a preflight.
#[test]
fn classifying_repeats_costs_a_bounded_number_of_loads() {
    let loads = || LOADS.load(std::sync::atomic::Ordering::SeqCst);
    let before = loads();
    assert_eq!(check_text::<Counted>(UserFileKind::Role, Path::new("f"), r#"{"a": 1, "b": {"c": 2}}"#, &no_retired), None);
    assert_eq!(loads(), before, "no repeat, no typed load");
    let keys: Vec<String> = (0..50).map(|i| format!("\"k{i}\": 1, \"k{i}\": 2")).collect();
    let text = format!("{{{}}}", keys.join(", "));
    let fp = check_text::<Counted>(UserFileKind::Role, Path::new("f"), &text, &no_retired).expect("refused");
    let found = repeats(&fp);
    assert_eq!(found.len(), 50, "every repeat is still refused");
    let judged = found.iter().filter(|(_, r)| *r != Repeat::Unjudged).count();
    assert_eq!(judged, MAX_REPEAT_TRIALS, "{found:?}");
    assert!(loads() - before <= MAX_REPEAT_TRIALS + 1, "{} loads", loads() - before);
    let msg = fp.to_string();
    assert!(msg.contains("duplicate key `k49`: it is written more than once in the same object; keep one"), "{msg}");
}

/// Every user file kind goes through the one check, so every kind refuses it.
#[test]
fn every_user_file_kind_refuses_a_duplicate_key() {
    for kind in UserFileKind::ALL {
        let text = r#"{"redis": {"host": "a", "host": "a"}}"#;
        let fp = check_text::<Probe>(kind, Path::new("/x/f.json"), text, &no_retired)
            .unwrap_or_else(|| panic!("{kind:?} accepted a duplicate key"));
        assert_eq!(refused_paths(&fp), ["redis.host"], "{kind:?}");
    }
}

/// The duplicate-key fixture writes the key it names twice.
#[test]
fn with_duplicate_key_repeats_the_first_key_of_the_object_it_names() {
    let doc = json!({"list": [{"port": 1, "host": "h"}], "type": "t"});
    let (text, path) = with_duplicate_key(&doc, "/list/0");
    assert_eq!(path, "list[0].port");
    assert_eq!(text.matches("\"port\"").count(), 2, "{text}");
    let (text, path) = with_duplicate_key(&doc, "");
    assert_eq!(path, "list");
    assert_eq!(text.matches("\"list\"").count(), 2, "{text}");
}


/// Why: #3642.
#[test]
fn a_wrong_typed_value_is_named_by_its_type_never_quoted() {
    let text = r#"{"redis": "redis://:hunter2@10.0.0.5:6379/0"}"#;
    let found = config_check_text(Path::new("config.json"), text).refusal.expect("refused");
    let msg = found.to_string();
    assert!(msg.contains("`redis` must be an object or null, got a string"), "{msg}");
    assert!(!msg.contains("hunter2") && !msg.contains("10.0.0.5"), "the value leaked: {msg}");
}

/// A serde error keeps its keys, types and position, and loses every value
/// it quotes, whatever the value holds.
#[test]
fn a_load_error_keeps_its_shape_and_loses_every_quoted_value() {
    let wrong = serde_json::from_str::<crate::config::DarkmuxConfig>(r#"{"redis": "redis://:hunter2@h:1/0"}"#).unwrap_err();
    assert_eq!(load_error(&wrong), "invalid type: a string, expected struct RedisConfig at line 1 column 34");
    let tricky = r#"invalid value: string "a\"b, expected x", expected y; unknown variant `p@ss`, expected `a` or `b`; tail"#;
    assert_eq!(without_values(tricky), "invalid value: a string, expected y; an unknown variant, expected `a` or `b`; tail");
    assert_eq!(without_values("unknown variant `x`, there are no variants"), "an unknown variant, there are no variants");
    assert_eq!(without_values("missing field `id` and string \"unterminated"), "missing field `id` and a string");
    assert_eq!(without_values("unknown field `zz`, expected `a`"), "unknown field `zz`, expected `a`");
    // A value holding the delimiter itself: the closing one is the last.
    let inside = "unknown variant `a`, expected b hunter2`, expected `x` or `y` at line 1 column 9";
    assert_eq!(without_values(inside), "an unknown variant, expected `x` or `y` at line 1 column 9");
}

#[test]
fn a_misspelled_capability_is_an_unknown_key() {
    let keys = key_issues::<crate::ProfileModel>(&json!({"id": "m", "capabilities": {"code": 1, "reasonin": 1}}), &no_retired);
    assert_eq!(paths(&keys), ["capabilities.reasonin"]);
    assert_eq!(closest_of(&keys[0]), Some("capabilities.reasoning"));
}


/// A key is printed through JSON escaping and a length cap: a newline and
/// indentation inside it can never draw a fake line in preflight or doctor.
#[test]
fn a_key_cannot_forge_an_output_line() {
    let forged = format!("\n  config ok{}", "x".repeat(300));
    let keys = key_issues::<Probe>(&json!({ forged.clone(): 1, "redis": { forged: 1 } }), &no_retired);
    assert_eq!(keys.len(), 2);
    for k in &keys {
        let msg = k.to_string();
        assert!(!msg.contains('\n'), "a raw newline reached the message: {msg:?}");
        assert!(msg.contains("\"\\n  config ok"), "the key is shown escaped and quoted: {msg}");
        assert!(k.path.chars().count() < 100, "the key is capped: {}", k.path);
    }
    assert!(keys.iter().any(|k| k.path.starts_with("redis.\"")), "{keys:?}");
}

#[test]
fn bidi_and_format_characters_are_escaped() {
    let keys = key_issues::<Probe>(&json!({"type": ["a\u{202e}b\u{200b}"], "ab\u{2066}c": 1}), &no_retired);
    let text: String = keys.iter().map(ToString::to_string).collect();
    for c in ['\u{202e}', '\u{200b}', '\u{2066}'] {
        assert!(!text.contains(c), "{c:?} reached the message: {text:?}");
    }
    assert!(text.contains("\\u{2066}"), "{text}");
}

/// A file path is escaped the same way before it is printed.
#[test]
fn a_file_path_cannot_forge_an_output_line() {
    let p = Path::new("/tmp/a\n  config ok.json");
    let fp = check_text::<Probe>(UserFileKind::Role, p, "{\"rediss\": 1}", &no_retired).unwrap();
    assert!(!fp.to_string().contains('\n'), "{:?}", fp.to_string());
}


/// Every key a released darkmux had and this one does not (from `git log` of `config.rs`), named as retired.
#[test]
fn every_historical_config_key_is_named_as_retired() {
    let doc = json!({
        "orchestrator": "claude",
        "gh": {"enabled": true, "allowed": []},
        "review": {"judge_concurrency": 2, "judge_fail_on_any_skip": true},
        "dirs": {"notebook": "/n", "openclaw_config": "/o", "runtime_agents": "/r", "crew": "/c", "audit": "/a"},
        "radio": {"router_profile": "p"},
        "remote": {"max_tokens_per_execution": 1, "stage_budget_policy": "warn", "concurrent_cap": 2},
        "runtime": {"telemetry_record_every_samples": 5, "daemon_auth_enabled": true, "log_level": "debug"},
        "machine_rollup": {"enabled": true, "period_seconds": 60},
    });
    let keys = config_keys(doc);
    let not_retired: Vec<String> =
        keys.iter().filter(|k| !matches!(k.issue, Issue::Retired(_))).map(ToString::to_string).collect();
    assert!(not_retired.is_empty(), "{not_retired:#?}");
    assert_eq!(keys.len(), 14, "the retired `remote` block is one key: {keys:#?}");
    let msg: String = keys.iter().map(|k| format!("{k}\n")).collect();
    for says in ["`gh`: renamed to `cmd`", "`orchestrator`: removed", "`remote`: removed in 5.0 (#3035)", "host_sampler_interval_ms", "`runtime.daemon_auth_enabled`: replaced in 5.0 (#2988) by `serve.token_keychain`", "`dirs.crew`: removed in 5.0", "DARKMUX_HOME", "`runtime.log_level`: removed in 5.0", "`machine_rollup`: removed in 5.0"] {
        assert!(msg.contains(says), "{says}: {msg}");
    }
}

/// Why: #755.
#[test]
fn the_reserved_repos_grant_passes_the_user_file_gate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, r#"{"fleet":{"accept_work":{"m":{"node_id":"n1","repos":["darkmux"]}}}}"#).unwrap();
    assert!(config_json_problem_at(&path).is_none(), "{:?}", config_json_problem_at(&path));
    std::fs::write(&path, r#"{"fleet":{"accept_work":{"m":{"node_id":"n1","repos":"darkmux"}}}}"#).unwrap();
    let shown = format!("{:?}", config_json_problem_at(&path).expect("a string is not a list of repos"));
    assert!(shown.contains("repos"), "{shown}");
}

/// Why: #2988.
#[test]
fn a_wrong_typed_config_value_is_a_reported_problem() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, r#"{"serve":{"read_auth":"true"}}"#).unwrap();
    let found = config_json_problem_at(&path).expect("a string read_auth is a problem");
    let shown = format!("{found:?}");
    assert!(shown.contains("read_auth"), "{shown}");
    std::fs::write(&path, r#"{"serve":{"read_auth":true}}"#).unwrap();
    assert!(config_json_problem_at(&path).is_none(), "the same key with the right type is clean");
}

/// `darkmux serve` is an entry point of its own: its preflight refuses the
/// retired auth switch by name, and points at both replacements.
#[test]
#[serial_test::serial]
fn the_serve_preflight_refuses_the_retired_auth_switch_naming_both_replacements() {
    let cfg: crate::config::DarkmuxConfig =
        serde_json::from_str(r#"{"runtime": {"daemon_auth_enabled": true}}"#).unwrap();
    let _guard = crate::config_access::set_config_for_test(cfg);
    let refusal = crate::config_enum::preflight(Scope::Serve).expect_err("refused").to_string();
    for says in ["runtime.daemon_auth_enabled", "serve.token_keychain", "serve.read_auth"] {
        assert!(refusal.contains(says), "{says}: {refusal}");
    }
}

/// The daemon's fleet listener reads these, so a bad value must refuse `serve` at start.
#[test]
#[serial_test::serial]
fn the_serve_preflight_refuses_a_bad_fleet_listener_enum() {
    for (json, key) in [
        (r#"{"fleet": {"busy_policy": "zz-bad"}}"#, "fleet.busy_policy"),
        (r#"{"fleet": {"identity": {"provider": "zz-bad"}}}"#, "fleet.identity.provider"),
    ] {
        let cfg: crate::config::DarkmuxConfig = serde_json::from_str(json).unwrap();
        let _guard = crate::config_access::set_config_for_test(cfg);
        let refusal = crate::config_enum::preflight(Scope::Serve)
            .expect_err(&format!("{key}: serve must refuse a bad value"))
            .to_string();
        assert!(refusal.contains(key) && refusal.contains("zz-bad"), "{key}: {refusal}");
    }
}

#[test]
fn an_oversized_file_is_reported_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.json");
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(MAX_USER_FILE_BYTES + 1).unwrap();
    let found = check_path::<Probe>(UserFileKind::Role, &path, &no_retired).unwrap();
    assert!(matches!(&found.problem, Problem::Unreadable(e) if e.contains("cap")), "{found:?}");
}


#[test]
fn a_newer_file_gets_the_upgrade_message_and_no_key_errors() {
    let p = Path::new("/x/coder.json");
    let text = r#"{"schema_version": "99.0", "future_key": 1}"#;
    let fp = check_text::<Probe>(UserFileKind::Role, p, text, &no_retired).unwrap();
    let known = UserFileKind::Role.schema_version();
    assert_eq!(fp.problem, Problem::Newer { file_version: "99.0".into(), known: known.into() });
    let msg = fp.to_string();
    assert!(msg.contains("written by a newer darkmux (role manifest `99.0`"), "{msg}");
    assert!(msg.contains(&format!("this binary reads `{known}`")), "{msg}");
    assert!(msg.contains("Upgrade darkmux."), "{msg}");
    assert!(!msg.contains("future_key") && !msg.contains("unknown key"), "{msg}");
}

#[test]
fn a_same_version_file_with_an_unknown_key_is_still_a_typo() {
    let p = Path::new("/x/coder.json");
    let known = UserFileKind::Role.schema_version();
    let text = format!(r#"{{"schema_version": "{known}", "rediss": 1}}"#);
    let fp = check_text::<Probe>(UserFileKind::Role, p, &text, &no_retired).unwrap();
    let Problem::Keys(keys) = &fp.problem else { panic!("{fp:?}") };
    assert_eq!(paths(keys), vec!["rediss"]);
    // An older marker is no different.
    let fp = check_text::<Probe>(UserFileKind::Role, p, r#"{"schema_version": "0.1", "rediss": 1}"#, &no_retired).unwrap();
    assert!(matches!(fp.problem, Problem::Keys(_)));
}

#[test]
fn every_user_file_kind_refuses_a_newer_marker() {
    for kind in UserFileKind::ALL {
        let fp = check_text::<Probe>(kind, Path::new("/x/f.json"), r#"{"schema_version": "999.0"}"#, &no_retired)
            .unwrap_or_else(|| panic!("{kind:?} accepted a newer file"));
        assert!(matches!(fp.problem, Problem::Newer { .. }), "{kind:?}");
    }
}

#[test]
fn config_json_with_a_newer_marker_is_refused_for_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, r#"{"schema_version": "99.0", "from_the_future": true}"#).unwrap();
    let fp = config_json_problem_at(&path).expect("refused");
    assert!(matches!(fp.problem, Problem::Newer { .. }), "{fp}");
}


fn config_check(doc: Value) -> ConfigCheck {
    config_check_text(Path::new("config.json"), &doc.to_string())
}

fn warned(check: &ConfigCheck) -> Vec<&str> {
    check.warnings.iter().map(|w| w.key.as_str()).collect()
}

/// A command that does not preflight still hears about a `config.json` it would be refused over,
/// and a clean or only-warned file says nothing extra.
#[test]
fn an_unscoped_command_is_told_about_a_config_that_would_be_refused() {
    let notice = |doc: Value| config_notice_text(Path::new("config.json"), &doc.to_string());
    let msg = notice(json!({"remote": {"max_tokens_per_step": 50000}})).expect("a spend cap leftover is noticed");
    assert!(msg.contains("`remote`") && msg.contains("refuse"), "{msg}");
    assert!(notice(json!({"redis": {"hots": "h"}})).is_some(), "an unknown key is noticed");
    assert_eq!(notice(json!({"remote": {"concurrent_cap": 1}})), None, "a harmless leftover only warns");
    assert_eq!(notice(json!({})), None);
}

/// A real 4.x `init` output, verbatim: 5.0 retired every key, none at a value that matters.
#[test]
fn the_retired_keys_init_wrote_at_their_defaults_warn_and_refuse_nothing() {
    let check = config_check(json!({
        "runtime": {"log_level": "info", "daemon_auth_enabled": false, "telemetry_record_every_samples": 5},
        "remote": {"max_tokens_per_step": null, "step_budget_policy": "warn", "concurrent_cap": 1},
        "machine_rollup": {"enabled": false, "period_seconds": 60}
    }));
    assert_eq!(check.refusal, None);
    let mut keys = warned(&check);
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["machine_rollup", "remote", "runtime.daemon_auth_enabled", "runtime.log_level", "runtime.telemetry_record_every_samples"]
    );
    let line = check.warnings.iter().find(|w| w.key == "machine_rollup").unwrap().to_string();
    assert!(line.starts_with("machine_rollup in config.json is ignored: removed in 5.0"), "{line}");
}

/// Every older `init` default (3.x wrote `remote.max_tokens_per_execution:
/// 500000`, `orchestrator: ""`, a `review` block and a `gh` block).
#[test]
fn every_older_init_default_warns() {
    let check = config_check(json!({
        "orchestrator": "",
        "review": {"judge_concurrency": 1, "judge_fail_on_any_skip": false},
        "gh": {"enabled": false, "allowed": []},
        "remote": {"max_tokens_per_execution": 500000, "concurrent_cap": 4}
    }));
    assert_eq!(check.refusal, None);
    assert_eq!(check.warnings.len(), 4, "{:?}", check.warnings);
}

/// A spend cap that was actually set: ignoring it removes the cap.
#[test]
fn a_set_spend_cap_is_still_refused() {
    for block in [json!({"max_tokens_per_step": 50000}), json!({"max_tokens_per_execution": 250000})] {
        let check = config_check(json!({"remote": block}));
        let refusal = check.refusal.unwrap_or_else(|| panic!("{block} must be refused"));
        assert!(refusal.to_string().contains("`remote`: removed in 5.0"), "{refusal}");
        assert!(check.warnings.is_empty(), "{:?}", check.warnings);
    }
}

/// Ignoring the rollup loses a diagnostic record only, so config warns like its env var.
#[test]
fn machine_rollup_turned_on_only_warns_like_its_env_var() {
    let check = config_check(json!({"machine_rollup": {"enabled": true, "period_seconds": 60}}));
    assert!(check.refusal.is_none());
    assert_eq!(warned(&check), ["machine_rollup"]);
}

#[test]
fn the_other_retired_gates_that_were_turned_on_are_still_refused() {
    for doc in [
        json!({"runtime": {"daemon_auth_enabled": true}}),
        json!({"gh": {"enabled": true, "allowed": []}}),
        json!({"gh": {"enabled": false, "allowed": ["x"]}}),
        json!({"remote": {"unknown_child": 1}}),
        json!({"remote": 5}),
        json!({"dirs": {"crew": "/x"}}),
    ] {
        assert!(config_check(doc.clone()).refusal.is_some(), "{doc} must be refused");
    }
}

#[test]
fn a_harmless_leftover_beside_an_unsafe_one_still_warns() {
    let check = config_check(json!({
        "runtime": {"log_level": "info"},
        "remote": {"max_tokens_per_step": 50000},
    }));
    assert_eq!(warned(&check), ["runtime.log_level"]);
    let refusal = check.refusal.expect("the cap is refused").to_string();
    assert!(refusal.contains("`remote`") && !refusal.contains("log_level"), "{refusal}");
}

/// Why: #3724.
#[test]
fn a_leftover_dirs_audit_warns_with_the_command_that_sets_audit_dir() {
    for (written, command) in [
        ("/vol/audit", "`darkmux config set audit.dir '/vol/audit'`"),
        ("~/it's here", r"`darkmux config set audit.dir '~/it'\''s here'`"),
        (" ", "`darkmux config set audit.dir <value>`"),
    ] {
        let check = config_check(json!({"dirs": {"audit": written}}));
        assert_eq!(check.refusal, None, "{written}: the file still starts work");
        assert_eq!(warned(&check), ["dirs.audit"]);
        let line = check.warnings[0].to_string();
        assert!(line.contains(command), "{written}: {line}");
        assert!(line.contains("stay where they are"), "{line}");
        assert!(line.contains("delete `audit` from its `dirs` block by hand"), "the warning says how to end it: {line}");
    }
}

/// A genuinely unknown key is not a leftover: it refuses as before.
#[test]
fn an_unknown_key_beside_a_harmless_leftover_still_refuses() {
    let check = config_check(json!({"runtime": {"log_level": "info"}, "redis": {"hots": "h"}}));
    assert_eq!(warned(&check), ["runtime.log_level"]);
    assert!(check.refusal.unwrap().to_string().contains("redis.hots"));
}

#[test]
fn each_retired_key_is_judged_by_its_value() {
    let harmless = [
        ("runtime.log_level", json!("info")),
        ("remote.max_tokens_per_step", json!(null)),
        ("remote.step_budget_policy", json!("warn")),
        ("remote.step_budget_policy", json!(null)),
        ("remote.concurrent_cap", json!(1)),
        ("remote.concurrent_cap", json!(64)),
        ("machine_rollup.enabled", json!(false)),
        ("machine_rollup.period_seconds", json!(60)),
        ("dirs.ack", json!("/any/where")),
        ("dirs.audit", json!("/any/where")),
        ("dirs.notebook", json!("/any/where")),
        ("radio.router_profile", json!("p")), // flow-action-guard:allow a retired config key, asserted by name
        ("remote.step_budget_policy", json!("wait")),
        ("machine_rollup.enabled", json!(true)),
        ("runtime.log_level", json!("debug")),
    ];
    for (key, value) in harmless {
        assert!(crate::config::leftover_is_harmless(key, &value), "{key} = {value} must warn");
    }
    let unsafe_values = [
        ("remote.max_tokens_per_step", json!(50000)),
        ("remote.max_tokens_per_execution", json!(7)),
        ("dirs.crew", json!("/x")),
        ("not.retired", json!(null)),
    ];
    for (key, value) in unsafe_values {
        assert!(!crate::config::leftover_is_harmless(key, &value), "{key} = {value} must refuse");
    }
}

/// Why: #3641.
#[test]
fn escape_text_keeping_lines_shows_escapes_and_keeps_lines_and_tabs() {
    let hostile = "a\x1b]0;owned\x07b\n\x1b[2J\tc\x1b]52;c;aGk=\x07\u{9b}31m\u{202e}d\r\ne";
    let shown = escape_text_keeping_lines(hostile);
    assert!(!shown.chars().any(|c| c.is_control() && c != '\n' && c != '\t'), "{shown:?}");
    assert!(!shown.contains('\u{202e}'), "{shown:?}");
    assert_eq!(shown, "a\\u{1b}]0;owned\\u{7}b\n\\u{1b}[2J\tc\\u{1b}]52;c;aGk=\\u{7}\\u{9b}31m\\u{202e}d\ne");
}

#[test]
fn escape_text_keeping_lines_leaves_plain_text_and_unicode_unchanged() {
    for text in ["", "plain", "two\nlines\n", "a\tb", "café 日本語 🇺🇸 👍🏽", "trailing\n\n"] {
        assert_eq!(escape_text_keeping_lines(text), text);
    }
}

/// Why: #3641.
#[test]
fn escape_text_keeps_joiners_direction_marks_and_flags() {
    for text in ["👩\u{200d}💻 👨\u{200d}👩\u{200d}👧", "می\u{200c}خواهم", "🇺🇸🇯🇵", "שלום\u{200f} world\u{200e}"] {
        assert_eq!(escape_text(text), text);
        assert_eq!(escape_text_keeping_lines(text), text);
    }
}

/// Why: #3641.
#[test]
fn escape_text_escapes_overrides_isolates_zero_width_and_tags() {
    assert_eq!(escape_text("a\u{202e}b\u{2066}c\u{2069}d\u{200b}e\u{2060}f"), "a\\u{202e}b\\u{2066}c\\u{2069}d\\u{200b}e\\u{2060}f");
    assert_eq!(escape_text("x\u{e0041}\u{e007f}y"), "x\\u{e0041}\\u{e007f}y");
}

/// A lone carriage return would let one line overwrite another, so it is
/// escaped; a `\r\n` line end is a line end.
#[test]
fn escape_text_keeping_lines_escapes_a_lone_carriage_return() {
    assert_eq!(escape_text_keeping_lines("safe\rFORGED\r\nnext"), "safe\\u{d}FORGED\nnext");
}

/// The RLM and ALM probes that would show `budget=500 / 5` and `ids=42 ,17` show every mark as text.
#[test]
fn escape_text_strict_shows_every_mark_and_joiner() {
    assert_eq!(escape_text_strict("budget=\u{200f}5 / 500\u{200f}"), "budget=\\u{200f}5 / 500\\u{200f}");
    assert_eq!(escape_text_strict("ids=\u{61c}17, 42\u{61c}"), "ids=\\u{61c}17, 42\\u{61c}");
    assert_eq!(escape_text_strict("a\u{200d}b\u{200c}c\u{200e}d"), "a\\u{200d}b\\u{200c}c\\u{200e}d");
    assert_eq!(escape_text_strict("x\x1b[2J\u{202e}y\n"), "x\\u{1b}[2J\\u{202e}y\\n");
    assert_eq!(escape_text_strict("darkmux mission launch review --param pr=42 café"), "darkmux mission launch review --param pr=42 café");
}

/// Why: #3641.
#[test]
fn escape_text_escapes_shorthand_musical_and_hangul_fillers() {
    for c in ['\u{1bca0}', '\u{1bca3}', '\u{1d173}', '\u{1d17a}', '\u{115f}', '\u{1160}', '\u{3164}', '\u{ffa0}'] {
        let text = format!("a{c}b");
        let want = format!("a\\u{{{:x}}}b", c as u32);
        assert_eq!(escape_text(&text), want);
        assert_eq!(escape_text_keeping_lines(&text), want);
        assert_eq!(escape_text_strict(&text), want);
    }
}

/// `src/ma<U+034F>in.rs` cannot show as `src/main.rs` (all 4174 in Unicode 16.0.0).
#[test]
fn escape_text_strict_escapes_every_default_ignorable_code_point() {
    let mut ignorable = 0u32;
    for cp in 0..=0x10FFFFu32 {
        let Some(c) = char::from_u32(cp) else { continue };
        if !in_ranges(c, DEFAULT_IGNORABLE) {
            continue;
        }
        ignorable += 1;
        let text = c.to_string();
        assert_eq!(escape_text_strict(&text), format!("\\u{{{cp:x}}}"), "U+{cp:04X}");
    }
    assert_eq!(ignorable, 4174, "Unicode 16.0.0 has 4174 Default_Ignorable_Code_Points");
    for cp in [0x34F, 0x17B4, 0x17B5, 0x180B, 0x180D, 0x180F, 0xFE00, 0xFE0F, 0xE0080, 0xE0FFF, 0x200D, 0x61C] {
        assert!(in_ranges(char::from_u32(cp).unwrap(), DEFAULT_IGNORABLE), "U+{cp:04X}");
    }
    assert_eq!(escape_text_strict("src/ma\u{34f}in.rs"), "src/ma\\u{34f}in.rs");
}

/// Right-to-left characters around `5 / 500` would lay it out as `500 / 5`.
#[test]
fn escape_text_strict_escapes_right_to_left_characters() {
    assert_eq!(escape_text_strict("\u{5d0}5 / 500\u{5d0}"), "\\u{5d0}5 / 500\\u{5d0}");
    assert_eq!(escape_text_strict("\u{661}5 / 500\u{661}"), "\\u{661}5 / 500\\u{661}");
    assert_eq!(escape_text_strict("\u{627}x"), "\\u{627}x");
    for (cp, _) in STRICT_RIGHT_TO_LEFT {
        assert!(escape_text_strict(&char::from_u32(*cp).unwrap().to_string()).starts_with("\\u{"), "U+{cp:04X}");
    }
}

/// Why: #3641.
#[test]
fn escape_text_strict_leaves_every_other_character_unchanged() {
    for cp in 0..=0x10FFFFu32 {
        let Some(c) = char::from_u32(cp) else { continue };
        let special = c.is_control() || is_invisible_format(c) || in_ranges(c, DEFAULT_IGNORABLE) || in_ranges(c, STRICT_RIGHT_TO_LEFT);
        let text = c.to_string();
        let shown = escape_text_strict(&text);
        assert_eq!(shown != text, special, "U+{cp:04X}");
    }
    for table in [DEFAULT_IGNORABLE, STRICT_RIGHT_TO_LEFT] {
        assert!(table.windows(2).all(|w| w[0].1 < w[1].0) && table.iter().all(|(a, b)| a <= b), "sorted, disjoint");
    }
}
