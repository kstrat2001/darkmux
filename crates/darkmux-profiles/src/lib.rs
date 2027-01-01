//! darkmux-profiles: the profile registry, the `darkmux:` ownership contract, the `lms` wrapper,
//! the gestalt host adapters, the memory ledger (#1286) and the engine facade (#316).

pub mod engine;
pub mod envelope;
pub mod gestalt_host;
mod lms;
pub mod model_ledger;
pub mod ownership;
pub mod process;
pub mod profiles;
pub mod registry_write;

/// The preflight for an entry point that starts work: the `config.json` enum and key checks, and
/// for a dispatching scope every registry check `config_enum` and `user_files` make. Why: #2902, #2947.
pub fn preflight(
    scope: darkmux_types::config_enum::Scope,
) -> Result<(), darkmux_types::config_enum::PreflightRefusal> {
    preflight_with(scope, None)
}

/// `None` for the default search. A registry that cannot be loaded adds nothing here.
pub fn preflight_with(
    scope: darkmux_types::config_enum::Scope,
    profiles_file: Option<&str>,
) -> Result<(), darkmux_types::config_enum::PreflightRefusal> {
    use darkmux_types::config_enum::{self, PreflightRefusal};
    use darkmux_types::user_files::UserFileKind;
    let mut refusal = config_enum::preflight(scope).err().unwrap_or_else(|| PreflightRefusal::none(scope));
    if UserFileKind::Profiles.scopes().contains(&scope) {
        match profiles::load_registry_quiet(profiles_file) {
            Ok(loaded) => {
                refusal.bad.extend(config_enum::bad_endpoint_budget_policies(&loaded.registry));
                refusal.bad.extend(config_enum::bad_endpoint_hardware(&loaded.registry));
                refusal.bad.extend(config_enum::bad_endpoint_assistant_prefill(&loaded.registry));
                refusal.invalid.extend(config_enum::invalid_endpoint_limits(&loaded.registry));
                refusal.invalid.extend(config_enum::invalid_endpoint_hosts(&loaded.registry));
                refusal.invalid.extend(config_enum::credentials_in_endpoint_urls(&loaded.registry));
                refusal.invalid.extend(config_enum::misplaced_endpoint_hardware(&loaded.registry));
                refusal.invalid.extend(config_enum::invalid_engine_args(&loaded.registry));
                refusal.invalid.extend(config_enum::colliding_identifiers(&loaded.registry));
                refusal.invalid.extend(config_enum::shared_darkmux_identifiers(&loaded.registry));
                refusal.invalid.extend(config_enum::utility_on_engine_server(&loaded.registry));
                refusal.invalid.extend(config_enum::extra_flint_endpoints(&loaded.registry));
                refusal
                    .invalid
                    .extend(config_enum::engine_port_collisions(&loaded.registry, &config_enum::machine_port_owners()));
                refusal.invalid.extend(darkmux_types::default_engine::invalid(&loaded.registry));
                refusal.files.extend(profiles::user_file_problem(&loaded.path));
            }
            Err(e) => refusal
                .invalid
                .extend(darkmux_types::default_engine::invalid_without_registry(&format!("{e:#}"))),
        }
    }
    refusal.into_result()
}

#[cfg(test)]
mod user_file_tests {
    use darkmux_types::config_enum::Scope;
    use darkmux_types::user_files::{open_objects, Problem};

    const CLEAN: &str = r#"{"profiles": {"p": {"models": [{"id": "m", "n_ctx": 4096}]}},
        "endpoints": {"azure": {"url": "https://h.example/v1", "limits": {"policy": "warn", "window": {"period": "1d", "tokens": 5}}}}}"#;

    fn write(text: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        std::fs::write(&path, text).unwrap();
        (dir, path.to_string_lossy().into_owned())
    }

    fn with_key(pointer: &str, key: &str) -> String {
        let mut doc: serde_json::Value = serde_json::from_str(CLEAN).unwrap();
        doc.pointer_mut(pointer).unwrap().as_object_mut().unwrap().insert(key.into(), serde_json::json!(1));
        doc.to_string()
    }

    fn probes() -> Vec<(String, &'static str, &'static str)> {
        vec![
            (with_key("", "profile"), "profile", "profiles"),
            (with_key("/profiles/p/models/0", "n_ctxx"), "profiles.p.models[0].n_ctxx", "profiles.p.models[0].n_ctx"),
            (with_key("/endpoints/azure/limits/window", "tokns"), "endpoints.azure.limits.window.tokns", "endpoints.azure.limits.window.tokens"),
            (with_key("/endpoints/azure", "hardwar"), "endpoints.azure.hardwar", "endpoints.azure.hardware"),
        ]
    }

    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn known_keys_load_and_pass_the_preflight() {
        let (_d, path) = write(CLEAN);
        crate::profiles::load_registry_quiet(Some(&path)).unwrap();
        assert_eq!(crate::preflight_with(Scope::Dispatch, Some(&path)), Ok(()));
    }

    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn an_unknown_key_is_refused_by_every_dispatching_preflight_naming_the_closest() {
        for (doc, key, closest) in probes() {
            let (_d, path) = write(&doc);
            crate::profiles::load_registry_quiet(Some(&path)).unwrap();
            for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
                let refusal = crate::preflight_with(scope, Some(&path)).expect_err(&doc);
                let msg = refusal.to_string();
                assert!(msg.contains(&format!("unknown key `{key}`: did you mean `{closest}`?")), "{msg}");
                assert!(msg.contains(&path), "the refusal names the file: {msg}");
            }
            assert_eq!(crate::preflight_with(Scope::FleetSubmission, Some(&path)), Ok(()), "fleet submission reads no registry");
        }
    }

    /// Refused by every dispatching preflight, naming the `endpoints` id to move it to.
    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn an_inline_endpoint_object_is_refused_naming_the_rewrite() {
        let inline = r#"{"profiles": {"p": {"models": [{"id": "gpt", "endpoint": {"url": "https://api.example/v1"}}]}}}"#;
        let (_d, path) = write(inline);
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let msg = crate::preflight_with(scope, Some(&path)).expect_err(inline).to_string();
            assert!(msg.contains("profiles.p.models[0].endpoint"), "names the model's endpoint: {msg}");
            assert!(
                msg.contains("removed in 5.0")
                    && msg.contains("endpoints.\"api.example\"")
                    && msg.contains("\"endpoint\": \"api.example\""),
                "names the rewrite: {msg}"
            );
        }
        let named = r#"{"profiles": {"p": {"models": [{"id": "gpt", "endpoint": "api"}]}},
                        "endpoints": {"api": {"url": "https://api.example/v1"}}}"#;
        let (_d, path) = write(named);
        assert_eq!(crate::preflight_with(Scope::Dispatch, Some(&path)), Ok(()));
    }

    /// Why: #316.
    #[test]
    #[serial_test::serial]
    fn a_default_engine_naming_no_usable_engine_is_refused() {
        let (_d, path) = write(CLEAN);
        let env = darkmux_types::default_engine::ENV;
        unsafe { std::env::set_var(env, "azur") };
        let refused: Vec<_> = [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun]
            .map(|scope| crate::preflight_with(scope, Some(&path)).map_err(|r| r.to_string()))
            .into();
        let no_registry = crate::preflight_with(Scope::Dispatch, Some("/nonexistent/profiles.json"));
        unsafe { std::env::set_var(env, "LMStudio") };
        let lmstudio = crate::preflight_with(Scope::Dispatch, Some(&path));
        unsafe { std::env::remove_var(env) };
        for r in refused {
            let msg = r.unwrap_err();
            assert!(msg.contains("env var DARKMUX_DEFAULT_ENGINE: `azur` is neither"), "{msg}");
        }
        assert_eq!(lmstudio, Ok(()));
        let msg = no_registry.expect_err("no registry is not a pass").to_string();
        assert!(msg.contains("`azur` names an endpoint, but the profile registry"), "{msg}");
    }

    /// Why: #3397, contract 9.
    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn an_unregistered_endpoint_hardware_is_refused_by_every_dispatching_preflight() {
        let doc = |hardware: &str| {
            format!(r#"{{"profiles": {{"p": {{"models": [{{"id": "flint", "endpoint": "studio"}}]}}}},
                "endpoints": {{"studio": {{"url": "http://studio.local:8080/v1", "hardware": "{hardware}"}}}}}}"#)
        };
        let (_d, path) = write(&doc("this-machine"));
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let msg = crate::preflight_with(scope, Some(&path)).expect_err("an unregistered value").to_string();
            assert!(msg.contains("`this-machine`") && msg.contains("profiles.json key `endpoints.studio.hardware`"), "{msg}");
            assert!(msg.contains("submitting-machine") && msg.contains("unknown"), "lists the valid values: {msg}");
        }
        assert_eq!(crate::preflight_with(Scope::FleetSubmission, Some(&path)), Ok(()), "fleet submission reads no registry");
        for ok in ["submitting-machine", "unknown"] {
            let (_d, path) = write(&doc(ok));
            assert_eq!(crate::preflight_with(Scope::LabRun, Some(&path)), Ok(()), "{ok}");
        }
    }

    /// Why: #3833, contract 9.
    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn an_unregistered_endpoint_assistant_prefill_is_refused_by_every_dispatching_preflight() {
        let doc = |value: &str| {
            format!(r#"{{"profiles": {{"p": {{"models": [{{"id": "q", "endpoint": "studio"}}]}}}},
                "endpoints": {{"studio": {{"url": "http://studio.local:8080/v1", "assistant_prefill": "{value}"}}}}}}"#)
        };
        let (_d, path) = write(&doc("resumes"));
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let msg = crate::preflight_with(scope, Some(&path)).expect_err("an unregistered value").to_string();
            assert!(msg.contains("`resumes`") && msg.contains("profiles.json key `endpoints.studio.assistant_prefill`"), "{msg}");
            assert!(msg.contains("continues") && msg.contains("restarts"), "lists the valid values: {msg}");
        }
        for ok in ["continues", "restarts"] {
            let (_d, path) = write(&doc(ok));
            assert_eq!(crate::preflight_with(Scope::LabRun, Some(&path)), Ok(()), "{ok}");
        }
    }

    /// Why: #3397, #3399. The host is named by its `url` key, never the URL (a credential).
    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn misplaced_hardware_and_an_unreadable_host_are_refused_by_every_dispatching_preflight() {
        let (_d, path) = write(
            r#"{"profiles": {"p": {"models": [{"id": "m", "n_ctx": 1, "endpoint": "lms"}, {"id": "g", "endpoint": "oa"},
                    {"id": "c", "endpoint": "spoof"}]}},
                "endpoints": {"lms": {"managed": "lmstudio", "hardware": "unknown"},
                    "oa": {"url": "https://api.openai.com/v1", "hardware": "submitting-machine"},
                    "spoof": {"url": "https://tok@api%2eanthropic.com/v1", "hardware": "submitting-machine"}}}"#,
        );
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let msg = crate::preflight_with(scope, Some(&path)).expect_err("refused").to_string();
            assert!(msg.contains("profiles.json key `endpoints.lms.hardware`") && msg.contains("managed"), "{msg}");
            assert!(msg.contains("profiles.json key `endpoints.oa.hardware`") && msg.contains("OpenAI API"), "{msg}");
            assert!(msg.contains("profiles.json key `endpoints.spoof.url`") && msg.contains("percent-encoded"), "{msg}");
            assert!(!msg.contains("tok@"), "the URL's credential never appears: {msg}");
        }
        assert_eq!(crate::preflight_with(Scope::FleetSubmission, Some(&path)), Ok(()), "fleet submission reads no registry");
        let (_d, clean) = write(
            r#"{"profiles": {"p": {"models": [{"id": "g", "endpoint": "studio"}]}},
                "endpoints": {"studio": {"url": "http://studio.local:8080/v1", "hardware": "unknown"}}}"#,
        );
        assert_eq!(crate::preflight_with(Scope::LabRun, Some(&clean)), Ok(()));
    }

    /// The credential itself is never quoted. Why: #3793.
    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn a_credential_in_an_endpoint_url_is_refused_by_every_dispatching_preflight_naming_the_fix() {
        let (_d, path) = write(
            r#"{"profiles": {"p": {"models": [{"id": "g", "endpoint": "proxy"}]}},
                "endpoints": {"proxy": {"url": "https://kain:s3cret@proxy.example/v1"}}}"#,
        );
        crate::profiles::load_registry_quiet(Some(&path)).unwrap();
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let msg = crate::preflight_with(scope, Some(&path)).expect_err("refused").to_string();
            assert!(msg.contains("profiles.json key `endpoints.proxy.url`") && msg.contains("before its `@`"), "{msg}");
            assert!(msg.contains(r#""auth": {"type": "bearer", "keychain": "<item>"}"#) && msg.contains("-s <item> -w`"), "{msg}");
            assert!(!msg.contains("s3cret") && !msg.contains("kain"), "{msg}");
        }
    }

    /// Why: the operator's own load of a model is named by its key; a variant id cannot tell quants apart.
    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn an_identifier_equal_to_the_model_key_is_refused_by_every_dispatching_preflight() {
        let (_d, path) = write(
            r#"{"profiles": {"p": {"models": [{"id": "qwen/q", "n_ctx": 1, "identifier": "qwen/q"},
                {"id": "qwen/q@4bit", "n_ctx": 1, "identifier": "darkmux:coder"}]}}}"#,
        );
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let msg = crate::preflight_with(scope, Some(&path)).expect_err("refused").to_string();
            assert!(msg.contains("profiles.json key `profiles.p.models[0].identifier`"), "{msg}");
            assert!(msg.contains("`qwen/q`") && msg.contains("darkmux:qwen/q"), "{msg}");
            assert!(msg.contains("profiles.json key `profiles.p.models[1].identifier`"), "{msg}");
            assert!(msg.contains("Drop the identifier") && msg.contains("`darkmux:qwen/q@4bit`"), "{msg}");
        }
        let (_d, clean) = write(r#"{"profiles": {"p": {"models": [{"id": "qwen/q", "n_ctx": 1, "identifier": "my-q"}]}}}"#);
        assert_eq!(crate::preflight_with(Scope::Dispatch, Some(&clean)), Ok(()));
    }

    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn a_darkmux_identifier_shared_by_two_models_is_refused_by_every_dispatching_preflight() {
        let (_d, path) = write(
            r#"{"profiles": {"p": {"models": [{"id": "old", "n_ctx": 1, "identifier": "darkmux:coder"},
                {"id": "new", "n_ctx": 1, "identifier": "darkmux:coder"}]}}}"#,
        );
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let msg = crate::preflight_with(scope, Some(&path)).expect_err("refused").to_string();
            assert!(msg.contains("profiles.json key `profiles.p.models[1].identifier`"), "{msg}");
            assert!(msg.contains("`darkmux:coder`") && msg.contains("profiles.p.models[0]"), "{msg}");
        }
    }

    #[test]
    fn the_file_check_reports_every_unknown_key() {
        let (_d, path) = write(&with_key("/profiles/p", "modles"));
        let p = crate::profiles::user_file_problem(std::path::Path::new(&path)).unwrap();
        let Problem::Keys(keys) = p.problem else { panic!("{p:?}") };
        assert_eq!(keys.iter().map(|k| k.path.as_str()).collect::<Vec<_>>(), ["profiles.p.modles"]);
    }

    #[test]
    fn no_registry_object_accepts_keys_it_does_not_name() {
        assert_eq!(open_objects::<darkmux_types::ProfileRegistry>(), Vec::<String>::new());
    }
}

#[cfg(test)]
mod wrong_type_tests {
    /// Why: #1282.
    #[test]
    fn a_mistyped_profile_is_quarantined_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        std::fs::write(
            &path,
            r#"{"profiles": {"good": {"models": [{"id": "m", "n_ctx": 1}]}, "bad": {"models": [{"id": "m", "n_ctx": "big"}]}}}"#,
        )
        .unwrap();
        let loaded = crate::profiles::load_registry_quiet(Some(path.to_str().unwrap())).unwrap();
        assert_eq!(loaded.registry.quarantined.len(), 1, "the bad entry is quarantined by name");
        assert!(loaded.registry.profiles.contains_key("good"));
        assert_eq!(crate::profiles::user_file_problem(&path), None);
        std::fs::write(&path, r#"{"profiles": {"good": {"models": [{"id": "m", "n_ctx": 1}]}, "bad": {}}}"#).unwrap();
        assert_eq!(crate::profiles::load_registry_quiet(Some(path.to_str().unwrap())).unwrap().registry.quarantined.len(), 1);
        assert_eq!(crate::profiles::user_file_problem(&path), None);
        let with_typo = r#"{"profiles": {"bad": {"models": [{"id": "m", "n_ctx": "big", "n_ctxx": 1}]}}}"#;
        std::fs::write(&path, with_typo).unwrap();
        let msg = crate::profiles::user_file_problem(&path).unwrap().to_string();
        assert!(msg.contains("unknown key `profiles.bad.models[0].n_ctxx`") && !msg.contains("must be"), "{msg}");
    }
}

#[cfg(test)]
mod duplicate_key_tests {
    /// The loader keeps the last copy of a duplicate key silently, so the gate says it.
    #[test]
    fn a_duplicate_registry_key_is_refused_naming_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let doc = serde_json::json!({"profiles": {"p": {"models": [{"n_ctx": 32000, "id": "m"}]}}});
        for (pointer, want) in [("", "profiles"), ("/profiles/p/models/0", "profiles.p.models[0].n_ctx")] {
            let (text, key) = darkmux_types::user_files::with_duplicate_key(&doc, pointer);
            assert_eq!(key, want);
            std::fs::write(&path, &text).unwrap();
            assert!(crate::profiles::load_registry_quiet(path.to_str()).is_ok(), "precondition: the lenient load keeps the last copy");
            let msg = crate::profiles::user_file_problem(&path).expect("refused").to_string();
            assert!(msg.contains(&format!("duplicate key `{want}`")), "{msg}");
            let refusal = crate::preflight_with(darkmux_types::config_enum::Scope::Dispatch, Some(path.to_str().unwrap())).unwrap_err();
            assert!(refusal.to_string().contains(&format!("duplicate key `{want}`")), "{refusal}");
        }
    }
}

#[cfg(test)]
mod unloadable_registry_tests {
    use darkmux_types::user_files::Problem;

    #[test]
    fn the_file_check_names_every_refusal_in_a_file_that_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "profiles": {"p": {"models": [
                    {"id": "m", "n_ctx": 1, "role": "primary"},
                    {"id": "g", "endpoint": {"url": "https://api.example/v1"}}
                ]}},
                "internal": {"utility": "util-4b"}
            })
            .to_string(),
        )
        .unwrap();
        assert!(crate::profiles::load_registry_quiet(path.to_str()).is_err(), "the fixture must not load");
        let p = crate::profiles::user_file_problem(&path).unwrap();
        let Problem::Keys(keys) = &p.problem else { panic!("{p:?}") };
        let msgs: Vec<String> = keys.iter().map(ToString::to_string).collect();
        for (at, says) in [
            ("internal.utility", r#""utility": { "id": "util-4b", "n_ctx": "#),
            ("profiles.p.models[0].role", "unknown key"),
            ("profiles.p.models[1].endpoint", "inline endpoint object was removed"),
        ] {
            assert!(msgs.iter().any(|m| m.contains(at) && m.contains(says)), "{at}: {msgs:#?}");
        }
    }

    #[test]
    fn registry_path_is_the_file_the_loader_would_read() {
        assert_eq!(
            crate::profiles::registry_path(Some("/nonexistent/x/profiles.json")),
            Some(std::path::PathBuf::from("/nonexistent/x/profiles.json"))
        );
    }
}

#[cfg(test)]
mod tensorfold_preflight_tests {
    use darkmux_types::config_enum::Scope;

    /// Why: #3448.
    #[test]
    fn every_dispatching_preflight_checks_tensorfold_args_and_the_utility_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let write = |doc: &str| std::fs::write(&path, doc).unwrap();
        write(
            r#"{"profiles":{"tf":{"models":[{"id":"TensorFold/m","n_ctx":8192,"endpoint":"tf"}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":8091}}}"#,
        );
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let refused = super::preflight_with(scope, Some(path.to_str().unwrap()));
            let invalid: Vec<String> =
                refused.err().map(|r| r.invalid.iter().map(|v| v.set_in.to_string()).collect()).unwrap_or_default();
            assert!(!invalid.iter().any(|p| p.contains("endpoints.tf")), "{scope:?}: a Tensorfold profile is dispatchable: {invalid:?}");
        }
        write(
            r#"{"profiles":{"tf":{"models":[{"id":"TensorFold/m","n_ctx":8192,"endpoint":"tf","engine_args":["--port","9"]}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":8091}},
                "internal":{"utility":{"id":"u","n_ctx":8192,"endpoint":"tf"}}}"#,
        );
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let refusal = super::preflight_with(scope, Some(path.to_str().unwrap())).expect_err("refused");
            let paths: Vec<String> = refusal.invalid.iter().map(|v| v.set_in.to_string()).collect();
            assert!(paths.iter().any(|p| p.contains("internal.utility.endpoint")), "{scope:?}: {paths:?}");
            assert!(paths.iter().any(|p| p.contains("profiles.tf.models[0].engine_args")), "{scope:?}: {paths:?}");
        }
    }
}

#[cfg(test)]
mod flint_preflight_tests {
    use darkmux_types::config_enum::Scope;

    /// Why: #3453 (rec runs one server per machine).
    #[test]
    #[serial_test::serial] // the preflight reads DARKMUX_DEFAULT_ENGINE, which a sibling test sets
    fn every_dispatching_preflight_checks_flint_endpoints_args_and_the_utility_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let file = path.to_str().unwrap();
        std::fs::write(
            &path,
            r#"{"profiles":{"fl":{"models":[{"id":"flint-int4","n_ctx":262144,"endpoint":"fl","engine_args":["--grammar","flint"]}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092}}}"#,
        )
        .unwrap();
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            assert_eq!(super::preflight_with(scope, Some(file)), Ok(()), "{scope:?}: a Flint profile is dispatchable");
        }
        std::fs::write(
            &path,
            r#"{"profiles":{"fl":{"models":[{"id":"flint-int4","n_ctx":262144,"endpoint":"fl","engine_args":["--api-key-file","/k"]}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092},"fl2":{"managed":"flint","port":8093}},
                "internal":{"utility":{"id":"u","n_ctx":8192,"endpoint":"fl"}}}"#,
        )
        .unwrap();
        crate::profiles::load_registry_quiet(Some(file)).unwrap();
        for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
            let refusal = super::preflight_with(scope, Some(file)).expect_err("refused");
            let paths: Vec<String> = refusal.invalid.iter().map(|v| v.set_in.to_string()).collect();
            for want in ["endpoints.fl2.managed", "internal.utility.endpoint", "profiles.fl.models[0].engine_args"] {
                assert!(paths.iter().any(|p| p.contains(want)), "{scope:?}: {want} in {paths:?}");
            }
            let msg = refusal.to_string();
            assert!(msg.contains("single-instance") && msg.contains("`endpoints.fl`"), "{msg}");
        }
    }
}

#[cfg(test)]
mod port_collision_tests {
    use darkmux_types::config_enum::Scope;

    /// Two servers cannot listen on one port.
    #[test]
    #[serial_test::serial] // it sets DARKMUX_LMSTUDIO_URL and DARKMUX_SERVE_PORT
    fn an_engine_port_another_server_uses_is_refused_naming_both() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let file = path.to_str().unwrap();
        std::fs::write(
            &path,
            r#"{"profiles":{"p":{"models":[{"id":"TensorFold/m","n_ctx":8192,"endpoint":"a"}]}},
                "endpoints":{"a":{"managed":"tensorfold","port":8091},"b":{"managed":"tensorfold","port":8091},
                             "c":{"managed":"tensorfold","port":1234},"d":{"managed":"flint","port":8799},
                             "e":{"managed":"tensorfold","port":8092}}}"#,
        )
        .unwrap();
        let saved: Vec<(&str, Option<String>)> =
            ["DARKMUX_LMSTUDIO_URL", "DARKMUX_SERVE_PORT"].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:1234");
            std::env::set_var("DARKMUX_SERVE_PORT", "8799");
        }
        let results: Vec<_> = [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun]
            .into_iter()
            .map(|scope| (scope, super::preflight_with(scope, Some(file))))
            .collect();
        unsafe {
            std::env::set_var("DARKMUX_LMSTUDIO_URL", "https://lms.example.com:1234");
        }
        let remote_lms = super::preflight_with(Scope::Dispatch, Some(file));
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        for (scope, result) in results {
            let refusal = result.expect_err("refused");
            let msg = refusal.to_string();
            for (path, other) in [("endpoints.b.port", "`endpoints.a`"), ("endpoints.c.port", "LM Studio"), ("endpoints.d.port", "daemon")] {
                let line = msg.lines().find(|l| l.contains(path)).unwrap_or_else(|| panic!("{scope:?}: {path} in {msg}"));
                assert!(line.contains(other), "{scope:?}: {path} names {other}: {line}");
            }
            assert!(!msg.contains("endpoints.a.port") && !msg.contains("endpoints.e.port"), "{scope:?}: {msg}");
        }
        let msg = remote_lms.expect_err("still refused").to_string();
        assert!(!msg.contains("endpoints.c.port"), "LM Studio on another machine holds no port here: {msg}");
    }
}

