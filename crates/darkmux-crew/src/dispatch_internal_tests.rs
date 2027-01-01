    use super::*;
    use crate::ctx;
    use darkmux_flow::payload::LmsEvent;
    use serial_test::serial;
    use std::io::Write;
    use tempfile::TempDir;

    /// Panics on a fixture that does not parse, so a typo cannot pass as an ignored event.
    fn ev(v: serde_json::Value) -> darkmux_trajectory::TrajectoryEvent {
        darkmux_trajectory::parse_line(&v.to_string()).unwrap_or_else(|| panic!("not a trajectory event: {v}"))
    }

    fn ev_as(event_type: &str, mut v: serde_json::Value) -> darkmux_trajectory::TrajectoryEvent {
        v["type"] = serde_json::json!(event_type);
        ev(v)
    }

    fn mc(v: serde_json::Value) -> darkmux_trajectory::ModelCompleted {
        match ev_as("model.completed", v) {
            darkmux_trajectory::TrajectoryEvent::ModelCompleted(m) => m,
            other => panic!("not model.completed: {other:?}"),
        }
    }

    fn hb(v: serde_json::Value) -> serde_json::Value {
        let payload = match ev(v) {
            darkmux_trajectory::TrajectoryEvent::Partial(p) => heartbeat_payload(&Chunk::of_partial(&p)),
            darkmux_trajectory::TrajectoryEvent::ToolCallWriting(w) => heartbeat_payload(&Chunk::of_writing(&w)),
            other => panic!("not a chunk or a tick: {other:?}"),
        };
        serde_json::to_value(payload).unwrap()
    }

    fn area_of(event_type: &str, v: serde_json::Value) -> Option<serde_json::Value> {
        detector_telemetry_payload(&ev_as(event_type, v))?.area.map(|a| serde_json::to_value(a).unwrap())
    }

    fn dw(event_type: &str, v: serde_json::Value) -> Option<DegeneracyWarning> {
        match ev_as(event_type, v) {
            darkmux_trajectory::TrajectoryEvent::Checkpoint(c) => checkpoint_degeneracy_warning(&c),
            darkmux_trajectory::TrajectoryEvent::GateObservation(g) => gate_degeneracy_warning(&g),
            _ => None,
        }
    }


    #[test]
    fn telemetry_emission_due_honors_the_knob_not_the_2s_tick() {
        assert!(telemetry_emission_due(None, 0, 5000), "first tick is always due");
        assert!(!telemetry_emission_due(Some(0), 2000, 5000), "one 2s tick in: not yet 5s");
        assert!(!telemetry_emission_due(Some(0), 4000, 5000), "two 2s ticks in: still not 5s");
        assert!(telemetry_emission_due(Some(0), 5000, 5000), "exactly the knob: due");
        assert!(telemetry_emission_due(Some(0), 6000, 5000), "past the knob: due");
    }


    #[serial]
    #[test]
    fn maybe_build_machine_telemetry_record_emits_once_per_5s_across_2s_ticks_and_stamps_the_measured_gap() {
        let sample = crate::host_probe::HostSampleFull::default();
        let mut last_emit_at_ms: Option<u64> = None;
        let mut emitted: Vec<(u64, serde_json::Value)> = Vec::new();
        for i in 0..=10u64 {
            let at_ms = i * 2000;
            if let Some((rec, new_last)) =
                maybe_build_machine_telemetry_record(last_emit_at_ms, at_ms, at_ms + 1_000_000, 5000, &sample)
            {
                last_emit_at_ms = Some(new_last);
                emitted.push((at_ms, rec.payload_json()));
            }
        }
        // Ticks land every 2000 ms, so the 5000 ms knob is first met at 6000, 12000 and 18000.
        let emitted_ticks: Vec<u64> = emitted.iter().map(|(t, _)| *t).collect();
        assert_eq!(emitted_ticks, vec![0, 6000, 12000, 18000], "emission ticks: {emitted_ticks:?}");
        assert_eq!(emitted[0].1["interval_ms"], serde_json::json!(5000), "first emission stamps the knob");
        for (at_ms, payload) in emitted.iter().skip(1) {
            assert_eq!(
                payload["interval_ms"],
                serde_json::json!(6000),
                "tick {at_ms} must stamp the MEASURED gap, not the knob verbatim"
            );
        }
    }


    #[test]
    fn identity_augmentation_is_local_only() {
        assert!(identity_augmentation_allowed(false), "local dispatch augments");
        assert!(
            !identity_augmentation_allowed(true),
            "remote-brained dispatch must never carry operator identity"
        );
    }


    #[test]
    #[serial]
    fn resolve_endpoint_secret_prefers_key_env_over_keychain_and_never_spawns_security() {
        // (#2718) The credential read writes a liveness heartbeat: keep it off the operator's `~/.darkmux`.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        // The keychain item is a fake name no real Keychain holds, so a pass proves the env tier resolved.
        let var = "DARKMUX_TEST_ENDPOINT_KEY_1312";
        let prev = std::env::var(var).ok();
        unsafe { std::env::set_var(var, "env-provided-secret"); }

        let auth = darkmux_types::EndpointAuth {
            auth_type: Some(darkmux_types::EndpointAuthType::ApiKey),
            keychain: Some("darkmux-test-nonexistent-item-1312".to_string()),
            key_env: Some(var.to_string()),
            extras: Default::default(),
        };
        let secret = resolve_endpoint_secret(&auth).expect("key_env resolves");
        assert_eq!(secret, "env-provided-secret");

        unsafe {
            match prev {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
        }
    }

    #[test]
    #[serial]
    fn resolve_endpoint_secret_bails_when_no_source_configured() {
        // (#2718) The credential read writes a liveness heartbeat: keep it off the operator's `~/.darkmux`.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let var = "DARKMUX_TEST_ENDPOINT_KEY_ABSENT_1312";
        let prev = std::env::var(var).ok();
        unsafe { std::env::remove_var(var); }

        let auth = darkmux_types::EndpointAuth {
            auth_type: Some(darkmux_types::EndpointAuthType::ApiKey),
            keychain: None,
            key_env: Some(var.to_string()),
            extras: Default::default(),
        };
        let err = resolve_endpoint_secret(&auth).expect_err("no source → bail");
        assert!(err.to_string().contains(var), "error should name the declared var: {err}");

        if let Some(v) = prev {
            unsafe { std::env::set_var(var, v); }
        }
    }


    #[test]
    fn remote_chat_url_builds_azure_and_openai_forms() {
        let az = darkmux_types::ModelEndpoint {
            url: Some(
                "https://x.cognitiveservices.azure.com/openai/deployments/gpt-4o".into(),
            ),
            api_version: Some("2025-01-01-preview".into()),
            ..Default::default()
        };
        assert_eq!(
            az.chat_url().unwrap(),
            "https://x.cognitiveservices.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2025-01-01-preview"
        );
        let oai = darkmux_types::ModelEndpoint {
            url: Some("https://api.openai.com/v1/".into()),
            ..Default::default()
        };
        assert_eq!(
            oai.chat_url().unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn remote_endpoint_label_names_kind_host_and_model() {
        let az = darkmux_types::ModelEndpoint {
            url: Some(
                "https://example-aoai.cognitiveservices.azure.com/openai/deployments/gpt-4o".into(),
            ),
            ..Default::default()
        };
        assert_eq!(
            crate::target::endpoint_route_label(&az, "gpt-4o"),
            "azure:example-aoai.cognitiveservices.azure.com/gpt-4o"
        );
        let oai = darkmux_types::ModelEndpoint {
            url: Some("https://api.openai.com/v1".into()),
            ..Default::default()
        };
        assert_eq!(
            crate::target::endpoint_route_label(&oai, "gpt-4.1"),
            "openai:api.openai.com/gpt-4.1"
        );
    }

    #[test]
    fn remote_routing_predicate_local_vs_remote() {
        let local_no_ep = darkmux_types::ProfileModel {
            id: "qwen".into(),
            n_ctx: Some(40960),
            ..Default::default()
        };
        assert!(local_no_ep.is_managed());
        let remote = darkmux_types::ProfileModel {
            id: "gpt-4o".into(),
            n_ctx: Some(200000),
            endpoint: Some(darkmux_types::ModelEndpoint {
                url: Some("https://x.azure.com/openai/deployments/gpt-4o".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!remote.is_managed());
    }


    #[test]
    fn container_path_required_honors_tools_and_force() {
        // Built through serde: `Role` has no `Default`.
        let tool_less: crate::types::Role = serde_json::from_str(
            r#"{"id":"r","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap();
        assert!(!container_path_required(&tool_less, false));
        assert!(
            container_path_required(&tool_less, true),
            "force_container routes a tool-less role through the container"
        );
        let mut tooled = tool_less.clone();
        tooled.tool_palette.allow = vec!["read".into()];
        assert!(container_path_required(&tooled, false));
    }

    #[test]
    fn single_shot_body_cap_defaults_and_overrides() {
        let default_body = single_shot_body(darkmux_types::Dialect::ChatCompletions, "m", "sys", "msg", None, None);
        assert_eq!(default_body["max_completion_tokens"], 4096);
        let capped = single_shot_body(darkmux_types::Dialect::ChatCompletions, "m", "sys", "msg", Some(16000), None);
        assert_eq!(capped["max_completion_tokens"], 16000);
        assert_eq!(capped["model"], "m");
        assert_eq!(capped["messages"][1]["content"], "msg");
    }

    /// Reasoning tokens bill inside `max_completion_tokens`: a 4096 cap under high effort
    /// returns empty content. Why: #1204.
    #[test]
    fn single_shot_body_reasoning_effort_contract() {
        let plain = single_shot_body(darkmux_types::Dialect::ChatCompletions, "m", "sys", "msg", None, None);
        assert!(
            plain.get("reasoning_effort").is_none(),
            "unset effort must OMIT the parameter, not send a default"
        );
        let effort = single_shot_body(darkmux_types::Dialect::ChatCompletions, "m", "sys", "msg", None, Some("high"));
        assert_eq!(effort["reasoning_effort"], "high");
        assert_eq!(
            effort["max_completion_tokens"], 16384,
            "effort without an explicit cap must raise the default (reasoning bills inside the cap)"
        );
        let both = single_shot_body(darkmux_types::Dialect::ChatCompletions, "m", "sys", "msg", Some(8000), Some("low"));
        assert_eq!(both["reasoning_effort"], "low");
        assert_eq!(both["max_completion_tokens"], 8000, "an explicit cap wins");
    }

    #[test]
    fn dispatch_unmanaged_passes_both_budget_gates_before_any_record() {
        let src: String = include_str!("dispatch_internal.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let body = &src[src.find("fn dispatch_unmanaged(").expect("dispatch_unmanaged")..];
        let body = &body[..body.find("\n}\n").expect("fn end")];
        let open = body.find("bookend.open(").expect("bookend opens");
        let endpoint_gate = body.find("crate::budget::admit_endpoint(ep,").expect("endpoint gate");
        let call = body.find("remote_chat_completion(").expect("the call");
        let settle = body.find("crate::budget::settle_dispatch_live(").expect("per-dispatch settle");
        assert!(endpoint_gate < open, "the window gate runs before the first record");
        assert!(settle > call, "the per-dispatch cap is settled with the call's real spend");
        assert!(!src.contains("fn admit_remote_execution("), "the pre-5.0 zero-refusal gate is gone");
        let beat = body.find("session_presence::spawn_session_emitter(").expect("heartbeat");
        assert!(beat < endpoint_gate, "the heartbeat runs through a budget wait");
    }

    #[test]
    fn dispatch_local_single_shot_passes_the_managed_endpoints_limits() {
        let src: String = include_str!("dispatch_internal.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let body = &src[src.find("pub fn dispatch_local_single_shot(").expect("the fn")..];
        let body = &body[..body.find("\n}\n").expect("fn end")];
        let open = body.find("bookend.open(").expect("bookend opens");
        let gate = body.find("admit_local_single_shot(&opts,").expect("the managed endpoint's window gate");
        let call = body.find("single_shot_chat(&req)").expect("the call");
        let settle = body.find("settle_local_single_shot(").expect("the dispatch cap settle");
        assert!(gate < open, "the gate runs before the first record");
        assert!(settle > call, "the cap settles with the call's real spend");
        let helper = &src[src.find("fn admit_local_single_shot(").expect("the gate helper")..];
        let helper = &helper[..helper.find("\n}\n").expect("fn end")];
        let beat = helper.find("let _gate_beat = matches!(crate::budget::EndpointBudget::of(ep), Ok(Some(_))).then(|| {").expect("a heartbeat across the gate");
        assert!(beat < helper.find("crate::budget::admit_endpoint(ep, caller)").expect("the gate"), "the heartbeat is held across a budget wait");
        let settle_fn = &src[src.find("fn settle_local_single_shot(").expect("the settle helper")..];
        assert!(settle_fn.contains("crate::budget::settle_dispatch_live("), "the helper settles into the dispatch cap");
        assert!(body.contains("tailer_endpoint_id(managed_pm.as_ref()).as_deref()"), "the usage record names the endpoint");
    }

    #[test]
    fn the_sampler_derives_the_pacers_view_of_the_governors_from_the_pair() {
        let src: String = include_str!("dispatch_internal.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(src.contains("pacer.on_tick(thermal_elapsed_ms, &self.host_out, &others, &caller, env)"), "the pacer tick");
        assert!(src.contains("let others = self.governors.other_pacing();"), "derived from the pair");
        assert!(!src.contains("OtherPacing {"), "no second derivation of what the governors hold");
        let tick = &src[src.find("self.governors.tick(").expect("the governor tick")..];
        let tick = &tick[..tick.find(");").expect("call end")];
        assert!(
            tick.contains("self.budget_pacer.as_ref().is_some_and(crate::budget::BudgetPacer::is_pausing)"),
            "the governor tick must carry the pacer's live pause: {tick}"
        );
    }

    #[test]
    fn the_agentic_prestart_gate_runs_under_a_heartbeat() {
        let src: String = include_str!("dispatch_internal.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let from = src.find("fn admit_container_start(").expect("the pre-start gate");
        let block = &src[from..];
        let gate = block.find("crate::budget::admit_endpoint(").expect("the gate");
        let beat = block.find("let _gate_beat = matches!(crate::budget::EndpointBudget::of(&t.endpoint), Ok(Some(_))).then(|| {")
            .expect("a heartbeat, spawned only for an endpoint with a budget (5th review C3)");
        assert!(beat < gate, "the heartbeat is held across the gate");
    }

    #[test]
    #[serial]
    fn the_endpoint_gate_fires_on_dispatch_unmanaged() {
        let (base_url, rx) = one_shot_http_mock(r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&format!("budget-gate-remote-{}", std::process::id()));
        opts.phase_id = None;
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "gpt-remote",
            None,
            serde_json::json!({"url": base_url, "limits": {"policy": "wait", "window": {"period": "1d", "tokens": 1}}}),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::full_window().stopped_after(1, "mission `m` is aborted"));
        let result = crate::budget::with_test_env(env.clone(), || {
            dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap(), true)
        });
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        let err = format!("{:#}", result.expect_err("a stopped wait must not dispatch"));
        assert!(err.contains("stopped waiting on endpoint `azure`'s budget") && err.contains("nothing was sent"), "{err}");
        assert_eq!(
            env.actions(),
            vec![darkmux_flow::FlowAction::BudgetWait, darkmux_flow::FlowAction::BudgetStop],
            "the ended wait is recorded as a stop"
        );
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "the endpoint received no request");
    }

    #[test]
    #[serial]
    fn the_agentic_remote_prestart_gate_fires_before_the_container() {
        let reg = TempDir::new().unwrap();
        let pf = reg.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"p":{"models":[{"id":"gpt-remote","endpoint":"azure"}]}},"default_profile":"p",
                "endpoints":{"azure":{"url":"http://127.0.0.1:1",
                    "limits":{"policy":"wait","window":{"period":"1d","tokens":1}}}}}"#,
        )
        .unwrap();
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "code-reviewer".to_string();
        opts.profile_name = Some("p".to_string());
        opts.config_path = Some(pf.to_string_lossy().to_string());
        opts.session = crate::test_session(&format!("budget-gate-agentic-{}", std::process::id()));
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::full_window().stopped_after(1, "mission `m` is aborted"));
        let result = crate::budget::with_test_env(env.clone(), || dispatch(opts));
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        let err = format!("{:#}", result.expect_err("a stopped wait must not start the container"));
        assert!(err.contains("stopped waiting on endpoint `azure`'s budget") && err.contains("nothing was sent"), "{err}");
        assert_eq!(
            env.actions(),
            vec![darkmux_flow::FlowAction::BudgetWait, darkmux_flow::FlowAction::BudgetStop],
            "the ended wait is recorded as a stop"
        );
    }

    #[test]
    #[serial]
    fn a_managed_endpoints_window_gates_the_container_and_the_local_single_shot() {
        let (base_url, rx) = one_shot_http_mock(r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        let reg = TempDir::new().unwrap();
        let pf = reg.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8192,"endpoint":"lms"}]}},"default_profile":"p",
                "endpoints":{"lms":{"managed":"lmstudio",
                    "limits":{"policy":"wait","window":{"period":"1d","tokens":1}}}}}"#,
        )
        .unwrap();
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let run = |role: &str, local_single_shot: bool| {
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = role.to_string();
            opts.profile_name = Some("p".to_string());
            opts.config_path = Some(pf.to_string_lossy().to_string());
            opts.session = crate::test_session(&format!("budget-gate-managed-{role}-{}", std::process::id()));
            opts.model_base_url_override = Some(base_url.clone());
            let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::full_window().stopped_after(1, "mission `m` is aborted"));
            let result = crate::budget::with_test_env(env.clone(), || {
                if local_single_shot { dispatch_local_single_shot(opts) } else { dispatch(opts) }
            });
            (format!("{:#}", result.expect_err("a stopped wait must not send")), env.actions())
        };
        let (container_err, container_actions) = run("code-reviewer", false);
        let (single_err, single_actions) = run("pr-reviewer", true);
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        for (path, err, actions) in [("container", container_err, container_actions), ("single-shot", single_err, single_actions)] {
            assert!(err.contains("stopped waiting on endpoint `lms`'s budget") && err.contains("nothing was sent"), "{path}: {err}");
            assert_eq!(actions, vec![darkmux_flow::FlowAction::BudgetWait, darkmux_flow::FlowAction::BudgetStop], "{path}");
        }
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "the endpoint received no request");
    }

    #[test]
    fn a_managed_brains_window_pauses_the_runtime_between_turns_through_the_pace_file() {
        let model = |limits: serde_json::Value| {
            let mut pm: darkmux_types::ProfileModel =
                serde_json::from_str(r#"{"id":"m","n_ctx":8192,"endpoint":"lms"}"#).unwrap();
            let mut ep: darkmux_types::ModelEndpoint = serde_json::from_value(serde_json::json!({
                "managed": "lmstudio", "limits": limits
            }))
            .unwrap();
            ep.source = darkmux_types::EndpointSource::Named("lms".into());
            pm.endpoint = Some(ep);
            crate::target::target_for("p".into(), Default::default(), pm).unwrap()
        };
        assert!(pacer_for(Some(&model(serde_json::json!({"tokens_per_dispatch": 5}))), None).unwrap().is_none(), "no window, no pacer");
        assert!(pacer_for(None, None).unwrap().is_none());
        let target = model(serde_json::json!({"policy": "wait", "window": {"period": "1d", "tokens": 1}}));
        let mut pacer = pacer_for(Some(&target), None).unwrap().expect("a managed endpoint's window is paced");
        let out = TempDir::new().unwrap();
        let env = crate::budget::tests::FakeEnv::full_window();
        let session = crate::test_session("s-managed-pacer");
        let exec = darkmux_types::execution_id::ExecutionId::mint();
        let caller = crate::budget::BudgetCaller {
            session: &session,
            execution: &exec,
            role_id: Some("coder"),
            model: Some("m"),
            phase_id: None,
            profiles_file: None,
        };
        let ev = pacer.on_tick(0, out.path(), &crate::budget::OtherPacing::default(), &caller, &env);
        assert!(matches!(ev, Some(crate::budget::PacerEvent::Paused { .. })), "{ev:?}");
        let pace: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(crate::pace_file::path(out.path())).unwrap()).unwrap();
        assert_eq!((pace["pause"].as_bool(), pace["reason"].as_str()), (Some(true), Some("budget")), "{pace}");
    }

    fn full_window_pacer() -> crate::budget::BudgetPacer {
        let mut ep: darkmux_types::ModelEndpoint = serde_json::from_str(
            r#"{"url":"http://127.0.0.1:1","limits":{"policy":"wait","window":{"period":"1d","tokens":1}}}"#,
        )
        .unwrap();
        ep.source = darkmux_types::EndpointSource::Named("azure".into());
        crate::budget::BudgetPacer::new(crate::budget::EndpointBudget::of(&ep).unwrap().unwrap(), None)
    }

    fn spawn_paced_sampler(
        mission: &'static str,
        phase: &'static str,
        local_stop: DispatchStop,
    ) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let out = TempDir::new().unwrap();
            let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::full_window().reading_disk_for_stops());
            crate::budget::with_test_env(env, || {
                run_telemetry_sampler(
                    stop_for_thread,
                    "coder".into(),
                    crate::mission_test_session(mission, phase),
                    darkmux_types::execution_id::ExecutionId::mint(),
                    "gpt-remote".into(),
                    None,
                    None,
                    Some(phase.to_string()),
                    out.path().to_path_buf(),
                    None,
                    crate::thermal_governor::ThermalGovernorConfig::from_env().unwrap(),
                    Some(full_window_pacer()),
                    local_stop,
                    true,
                )
            });
        });
        (stop, handle)
    }

    fn write_status(path: std::path::PathBuf, status: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!(r#"{{"status":"{status}"}}"#)).unwrap();
    }

    fn wait_requested(stops: &[&DispatchStop]) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !stops.iter().all(|s| s.is_requested()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        stops.iter().all(|s| s.is_requested())
    }

    #[test]
    #[serial]
    fn abandoning_one_phase_ends_only_that_phases_dispatch() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        darkmux_types::interrupt::reset_for_test();
        write_status(crate::lifecycle::mission_path("m-ph"), "active");
        write_status(crate::lifecycle::phase_path("m-ph", "p1"), "abandoned");
        write_status(crate::lifecycle::phase_path("m-ph", "p2"), "running");
        let (stop_1, stop_2) = (DispatchStop::new(docker_sandbox("c1")), DispatchStop::new(docker_sandbox("c2")));
        let (flag_1, t1) = spawn_paced_sampler("m-ph", "p1", stop_1.clone());
        let (flag_2, t2) = spawn_paced_sampler("m-ph", "p2", stop_2.clone());
        let ended = wait_requested(&[&stop_1]);
        // Give p2's sampler a few ticks to stop wrongly, were it going to.
        thread::sleep(Duration::from_millis(2_500));
        let (global, other) = (darkmux_types::interrupt::is_set(), stop_2.is_requested());
        for f in [&flag_1, &flag_2] {
            f.store(true, Ordering::SeqCst);
        }
        t1.join().unwrap();
        t2.join().unwrap();
        darkmux_types::interrupt::reset_for_test();
        assert!(ended, "the abandoned phase's dispatch is ended");
        assert!(stop_1.reason().unwrap().contains("phase `p1`"), "{:?}", stop_1.reason());
        assert!(!global, "a phase stop must not raise the process-global interrupt");
        assert!(!other, "the other phase's dispatch keeps running: {:?}", stop_2.reason());
    }

    #[test]
    #[serial]
    fn aborting_the_mission_ends_every_dispatch_of_it() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        darkmux_types::interrupt::reset_for_test();
        write_status(crate::lifecycle::mission_path("m-ab"), "aborted");
        write_status(crate::lifecycle::phase_path("m-ab", "p1"), "running");
        write_status(crate::lifecycle::phase_path("m-ab", "p2"), "running");
        let (stop_1, stop_2) = (DispatchStop::new(docker_sandbox("c1")), DispatchStop::new(docker_sandbox("c2")));
        let (flag_1, t1) = spawn_paced_sampler("m-ab", "p1", stop_1.clone());
        let (flag_2, t2) = spawn_paced_sampler("m-ab", "p2", stop_2.clone());
        let ended = wait_requested(&[&stop_1, &stop_2]);
        for f in [&flag_1, &flag_2] {
            f.store(true, Ordering::SeqCst);
        }
        t1.join().unwrap();
        t2.join().unwrap();
        let global = darkmux_types::interrupt::is_set();
        darkmux_types::interrupt::reset_for_test();
        assert!(ended, "both dispatches of an aborted mission end");
        assert!(stop_1.reason().unwrap().contains("m-ab"), "{:?}", stop_1.reason());
        assert!(!global, "still no process-global interrupt");
    }

    #[test]
    #[serial]
    fn the_tailer_ends_on_its_dispatchs_own_stop() {
        darkmux_types::interrupt::reset_for_test();
        let shim_dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&shim_dir);
        let out = TempDir::new().unwrap();
        let local_stop = DispatchStop::new(docker_sandbox("darkmux-test-local-stop"));
        local_stop.request("phase `p` of mission `m` is abandoned".into());
        let handoff = local_stop.watchdog_handoff();
        let handle = thread::spawn(move || {
            run_tailer(
                out.path().to_path_buf(),
                crate::test_session("sess-local-stop"),
                darkmux_types::execution_id::ExecutionId::mint(),
                "coder".into(),
                "darkmux:m".into(),
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600))),
                600,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                local_stop,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        let finished = handle.is_finished();
        restore_path(prev_path);
        assert!(finished, "the tailer must end on a dispatch-scoped stop");
        handle.join().unwrap();
        let recorded = std::fs::read_to_string(&record_path).expect("the stop ran `docker`");
        assert_eq!(recorded.trim(), "kill darkmux-test-local-stop", "kills this dispatch's container, only it");
        assert!(!handoff.load(Ordering::SeqCst), "a kill that worked does not wake the watchdog");
    }

    /// Records every call and fails the first `kill`, then succeeds; `ps` prints an id while `running` exists.
    fn install_scripted_docker(dir: &TempDir) -> (std::path::PathBuf, Option<String>) {
        let record = dir.path().join("invoked-with.txt");
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = warm-up ] && exit 0\necho \"$@\" >> {rec}\n\
             if [ \"$1\" = kill ]; then\n  n=$(cat {cnt} 2>/dev/null || echo 0)\n  echo $((n+1)) > {cnt}\n  [ \"$n\" = 0 ] && exit 1\nfi\n\
             if [ \"$1\" = ps ] && [ -e {run} ]; then case \"$*\" in *\"$(cat {run})\"*) echo abc123;; esac; fi\nexit 0\n",
            rec = record.display(),
            cnt = dir.path().join("kills").display(),
            run = dir.path().join("running").display(),
        );
        let path = dir.path().join("docker");
        std::fs::write(&path, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::process::Command::new(&path).arg("warm-up").status().unwrap();
        let prev = std::env::var("PATH").ok();
        unsafe { std::env::set_var("PATH", format!("{}:{}", dir.path().display(), prev.clone().unwrap_or_default())) };
        (record, prev)
    }

    #[test]
    #[serial]
    fn a_failed_local_stop_kill_hands_off_to_the_watchdogs_retried_kill() {
        let dir = TempDir::new().unwrap();
        let (record, prev_path) = install_scripted_docker(&dir);
        let stop = DispatchStop::new(docker_sandbox("darkmux-test-handoff"));
        let (_guard, handle) = spawn_guarded_watchdog(
            &stop.watchdog_handoff(),
            docker_sandbox("darkmux-test-handoff"),
            Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600))),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU8::new(KillDisposition::Unconfirmed.code())),
            600,
        );
        stop.kill_container(); // the shim fails this first kill
        let deadline = Instant::now() + Duration::from_secs(60);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        let finished = handle.is_finished();
        restore_path(prev_path);
        assert!(finished, "the watchdog never took the handoff");
        assert_eq!(handle.join().unwrap(), WatchdogWake::Abandoned, "woken by the handoff, not the deadline");
        let kills = std::fs::read_to_string(&record).unwrap().lines().filter(|l| l.starts_with("kill ")).count();
        assert_eq!(kills, 2, "the stop's own kill failed once, the watchdog's retried kill landed");
    }

    #[test]
    #[serial]
    fn a_successful_local_stop_kill_does_not_wake_the_watchdog() {
        let dir = TempDir::new().unwrap();
        let (_record, prev_path) = install_fake_docker(&dir);
        let stop = DispatchStop::new(docker_sandbox("darkmux-test-ok"));
        stop.kill_container();
        restore_path(prev_path);
        assert!(!stop.watchdog_handoff().load(Ordering::SeqCst));
    }

    #[test]
    #[serial]
    fn a_resume_is_refused_while_the_origins_container_is_still_running() {
        let (_ws, prior, _) = origin_dir();
        record_origin_container(prior.path(), "darkmux-dispatch-orphan", None);
        let dir = TempDir::new().unwrap();
        let (record, prev_path) = install_scripted_docker(&dir);
        std::fs::write(dir.path().join("running"), "").unwrap();
        let refused = claim_resume_origin(prior.path()).err().map(|e| e.to_string());
        std::fs::remove_file(dir.path().join("running")).unwrap();
        let allowed = claim_resume_origin(prior.path()).is_ok();
        restore_path(prev_path);
        let msg = refused.expect("refused while the container is up");
        assert!(msg.contains("RESUME REFUSED") && msg.contains("darkmux-dispatch-orphan") && msg.contains("docker kill"), "{msg}");
        assert!(allowed, "allowed once the container is gone");
        let ps = std::fs::read_to_string(&record).unwrap();
        assert!(ps.contains("name=^darkmux-dispatch-orphan$"), "asked docker about the recorded name: {ps}");
    }

    #[test]
    #[serial]
    fn a_resume_asks_the_origins_own_sandbox_whether_its_container_runs() {
        let (_ws, prior, _) = origin_dir();
        record_origin_container(prior.path(), "darkmux-dispatch-orphan-3112", None);
        let dir = TempDir::new().unwrap();
        let (record, prev_path) = install_scripted_docker(&dir);
        std::fs::write(dir.path().join("running"), "").unwrap();
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        // SAFETY: serialized via #[serial].
        unsafe { std::env::set_var("DARKMUX_SANDBOX", "seatbelt") };
        let refused = claim_resume_origin(prior.path()).err().map(|e| format!("{e:#}"));
        // SAFETY: serialized via #[serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SANDBOX", v),
                None => std::env::remove_var("DARKMUX_SANDBOX"),
            }
        }
        restore_path(prev_path);
        let msg = refused.expect("refused while the origin's Docker container is up");
        assert!(msg.contains("darkmux-dispatch-orphan-3112") && msg.contains("docker kill"), "{msg}");
        let ps = std::fs::read_to_string(&record).unwrap_or_default();
        assert!(ps.contains("name=^darkmux-dispatch-orphan-3112$"), "asked docker, where it ran: {ps}");
    }

    #[test]
    fn the_containers_are_recorded_on_the_origin_record() {
        let (_ws, origin, _) = origin_dir();
        let (_ws2, resume, _) = origin_dir();
        record_origin_container(origin.path(), "darkmux-dispatch-c0", None);
        assert_eq!(origin_containers(origin.path()), vec!["darkmux-dispatch-c0"]);
        record_origin_container(resume.path(), "darkmux-dispatch-c1", Some(origin.path()));
        record_origin_container(resume.path(), "darkmux-dispatch-c1", Some(origin.path()));
        assert_eq!(origin_containers(resume.path()), vec!["darkmux-dispatch-c1"], "its own record");
        assert_eq!(
            origin_containers(origin.path()),
            vec!["darkmux-dispatch-c0", "darkmux-dispatch-c1"],
            "the origin names the resume's container too, once"
        );
        let full = include_str!("dispatch_internal.rs");
        let src = &full[..full.rfind("mod tests;").unwrap()];
        assert_eq!(
            src.matches("record_origin_container(&run.host_out, &container_name, opts.resume_from.as_deref());").count(),
            1,
            "dispatch() records its container, and on the origin when it resumes"
        );
    }

    #[test]
    #[serial]
    fn a_resume_is_refused_while_a_previous_resumes_container_still_runs() {
        let (_ws, origin, _) = origin_dir();
        let (_ws2, r1, _) = origin_dir();
        record_origin_container(origin.path(), "darkmux-dispatch-c0", None);
        record_origin_container(r1.path(), "darkmux-dispatch-c1", Some(origin.path()));
        let dir = TempDir::new().unwrap();
        let (_record, prev_path) = install_scripted_docker(&dir);
        std::fs::write(dir.path().join("running"), "darkmux-dispatch-c1").unwrap();
        let refused = claim_resume_origin(origin.path()).err().map(|e| e.to_string());
        std::fs::remove_file(dir.path().join("running")).unwrap();
        let allowed = claim_resume_origin(origin.path()).is_ok();
        restore_path(prev_path);
        let msg = refused.expect("refused while C1 runs");
        assert!(msg.contains("darkmux-dispatch-c1") && !msg.contains("darkmux-dispatch-c0"), "{msg}");
        assert!(allowed, "allowed once C1 is gone");
    }

    #[test]
    fn a_redirect_is_not_charged_but_a_non_json_success_is() {
        for status in [301, 302, 307, 308] {
            let e = classified_hosted_error(Some(status), "<html>moved</html>");
            assert!(!call_may_have_spent(&e), "{status}");
            assert!(e.to_string().contains("redirected") && e.to_string().contains("base URL"), "{e}");
        }
        let odd = classified_hosted_error(Some(100), "");
        assert!(!call_may_have_spent(&odd) && odd.to_string().contains("unexpected HTTP status 100"), "{odd}");
        assert!(call_may_have_spent(&classified_hosted_error(Some(200), "<html>ok?</html>")), "a non-JSON 200");
        assert!(call_may_have_spent(&classified_hosted_error(Some(204), "")), "an empty 204");
    }

    #[test]
    fn a_running_dispatch_holds_its_out_dir_execution_lock() {
        let out = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let out_dir = out.path().join("darkmux-out-held");
        std::fs::create_dir(&out_dir).unwrap();
        let lock_path = darkmux_types::paths::execution_lock_path(&out_dir).unwrap();
        let mut held = ExecutionLock { _guards: Vec::new() };
        stamp_own_execution(&mut held, &out_dir, (ws.path(), false, None), &ExecutionId::mint(), darkmux_sandbox::BackendKind::Docker).unwrap();
        assert!(
            darkmux_types::flock::try_lock_exclusive_owned(&lock_path).unwrap().is_none(),
            "another try_lock on the running dispatch's lock fails"
        );
        assert!(read_resume_origin(&out_dir).is_ok(), "and its origin record was written");
        drop(held);
        assert!(darkmux_types::flock::try_lock_exclusive_owned(&lock_path).unwrap().is_some(), "released on drop");

        let full = include_str!("dispatch_internal.rs");
        let src = &full[..full.rfind("mod tests;").expect("the test module declaration")];
        assert_eq!(
            src.matches("stamp_own_execution(\n        execution_lock,").count(),
            1,
            "dispatch() stamps its identity and takes its lock through stamp_own_execution"
        );
    }


    #[test]
    fn parse_hosted_response_classifies_errors_and_rate_limits() {
        let ok = parse_hosted_response(
            br#"{"choices":[{"message":{"content":"hi"}}]}"#,
        );
        assert!(ok.is_ok());

        match parse_hosted_response(br#"{"error":{"code":401,"message":"bad key"}}"#) {
            Err(HostedCallError::Other(e)) => assert!(e.to_string().contains("bad key")),
            _ => panic!("object-shaped non-429 error must be terminal"),
        }
        match parse_hosted_response(br#"{"error":{"code":429,"message":"quota"}}"#) {
            Err(HostedCallError::RateLimited(m)) => assert!(m.contains("quota")),
            _ => panic!("object-shaped 429 must classify retryable"),
        }
        // Google's OpenAI-compat layer returns its error as an array (observed live 2026-07-05).
        match parse_hosted_response(
            br#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your current quota"}}]"#,
        ) {
            Err(HostedCallError::RateLimited(m)) => assert!(m.contains("exceeded")),
            _ => panic!("array-shaped 429 must classify retryable"),
        }
        match parse_hosted_response(br#"[{"error":{"code":400,"message":"bad request"}}]"#) {
            Err(HostedCallError::Other(e)) => assert!(e.to_string().contains("bad request")),
            _ => panic!("array-shaped non-429 must be terminal"),
        }
        // Capacity shedding in its three observed shapes: 503, `UNAVAILABLE`, and Google's HTTP-200 "high demand".
        match parse_hosted_response(br#"{"error":{"code":503,"message":"overloaded"}}"#) {
            Err(HostedCallError::ServerShed(_)) => {}
            _ => panic!("503 must classify retryable"),
        }
        match parse_hosted_response(
            br#"[{"error":{"status":"UNAVAILABLE","message":"The service is currently unavailable."}}]"#,
        ) {
            Err(HostedCallError::ServerShed(_)) => {}
            _ => panic!("UNAVAILABLE must classify retryable"),
        }
        match parse_hosted_response(
            br#"{"error":{"message":"This model is currently experiencing high demand. Spikes in demand are usually temporary. Please try again later."}}"#,
        ) {
            Err(HostedCallError::ServerShed(m)) => assert!(m.contains("high demand")),
            _ => panic!("high-demand shedding must classify retryable"),
        }
        match parse_hosted_response(br#"{"id":"x"}"#) {
            Err(HostedCallError::Other(e)) => {
                assert!(e.to_string().contains("missing choices[0].message"))
            }
            _ => panic!("choices-less body must fail loud"),
        }
        // (#1222) Some OpenAI-compat reasoning backends omit `content` on length truncation.
        assert!(
            parse_hosted_response(br#"{"choices":[{"message":{"role":"assistant"},"finish_reason":"length"}]}"#).is_ok(),
            "message object without a content field must classify as Ok"
        );
        match parse_hosted_response(b"not json") {
            Err(HostedCallError::Other(e)) => assert!(e.to_string().contains("parsing")),
            _ => panic!("non-JSON must fail loud"),
        }
    }

    #[test]
    fn model_endpoint_reasoning_effort_round_trips() {
        let e: darkmux_types::ModelEndpoint = serde_json::from_str(
            r#"{"url":"https://x/v1","reasoning_effort":"high"}"#,
        )
        .unwrap();
        assert_eq!(e.reasoning_effort.as_deref(), Some("high"));
        let none: darkmux_types::ModelEndpoint =
            serde_json::from_str(r#"{"url":"https://x/v1"}"#).unwrap();
        assert!(none.reasoning_effort.is_none());
    }


    /// No HTTP-mock dependency: the probe shells out to real `curl`, so a real socket is the honest test.
    fn one_shot_http_mock(
        body_json: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write as IoWrite};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head_end, content_len) = loop {
                let n = stream.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let cl = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    break (pos + 4, cl);
                }
            };
            while buf.len() < head_end + content_len {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_json.len(),
                body_json
            );
            stream.write_all(resp.as_bytes()).unwrap();
            let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
        });
        (format!("http://127.0.0.1:{port}/v1"), rx)
    }

    #[test]
    fn probe_unmanaged_endpoint_round_trips_and_reports_served_model_and_cost() {
        let (base_url, rx) = one_shot_http_mock(
            r#"{"model":"mock-model-v1","usage":{"total_tokens":7},"choices":[{"message":{"content":"ok"}}]}"#,
        );
        let ep = darkmux_types::ModelEndpoint {
            url: Some(base_url),
            ..Default::default() // no auth ⇒ Keychain untouched (CI-safe)
        };
        let report = probe_unmanaged_endpoint(&ep, "probe-model-x", 15).unwrap();
        assert_eq!(report.served_model.as_deref(), Some("mock-model-v1"));
        assert_eq!(report.total_tokens, Some(7));
        assert!(
            report.label.contains("127.0.0.1") && report.label.ends_with("/probe-model-x"),
            "label carries host + model: {}",
            report.label
        );
        let request = rx.recv().unwrap();
        assert!(request.contains("POST /v1/chat/completions"), "{request}");
        assert!(request.contains("\"max_completion_tokens\":64"), "{request}");
        assert!(request.contains("\"model\":\"probe-model-x\""), "{request}");
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_FLOWS_DIR
    fn usage_conformance_probe_unmanaged_endpoint() {
        let (base_url, _rx) = one_shot_http_mock(
            r#"{"model":"served-by-mock","usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":9},"choices":[{"message":{"content":"ok"}}]}"#,
        );
        let flows_dir = TempDir::new().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let ep = darkmux_types::ModelEndpoint { url: Some(base_url), ..Default::default() };
        let report = probe_unmanaged_endpoint(&ep, "probe-model-x", 15);
        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        let report = report.unwrap();
        let records = drain_flow_records(flows_dir.path());
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::SingleShot, "probe_unmanaged_endpoint");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "probe-model-x");
        assert_eq!(p["reported_model"], "served-by-mock");
        assert_eq!(p["endpoint"], report.label.as_str());
        assert_eq!(p["total_tokens"], 9);
        assert_eq!(p["purpose"], "work");
        assert!(rec.get("session_id").is_none_or(|s| s.is_null()), "the probe belongs to no run: {rec}");
    }

    #[test]
    fn probe_unmanaged_endpoint_surfaces_the_endpoint_error_verbatim() {
        let (base_url, _rx) = one_shot_http_mock(
            r#"{"error":{"message":"Access denied due to invalid subscription key"}}"#,
        );
        let ep = darkmux_types::ModelEndpoint {
            url: Some(base_url),
            ..Default::default()
        };
        let err = probe_unmanaged_endpoint(&ep, "probe-model-x", 15).unwrap_err();
        assert!(
            err.to_string()
                .contains("Access denied due to invalid subscription key"),
            "endpoint error must surface verbatim: {err:#}"
        );
    }


    #[test]
    fn auto_workspace_cleanup_removes_dir_when_armed_on_drop() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("darkmux-dispatch-coder-123");
        std::fs::create_dir_all(workspace.join("subdir")).unwrap();
        std::fs::write(workspace.join("subdir/scratch.txt"), b"agent work").unwrap();
        {
            let _guard = AutoWorkspaceCleanup {
                workspace: Some(workspace.clone()),
                reclaim: Reclaim::Always,
            };
        } // drop here
        assert!(!workspace.exists(), "armed guard must reclaim the workspace on drop");
    }

    #[test]
    fn auto_workspace_cleanup_retains_dir_when_disarmed() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("darkmux-dispatch-coder-456");
        std::fs::create_dir_all(&workspace).unwrap();
        {
            let mut guard = AutoWorkspaceCleanup {
                workspace: Some(workspace.clone()),
                reclaim: Reclaim::Always,
            };
            guard.disarm();
        } // drop here
        assert!(workspace.exists(), "disarmed guard must retain the workspace");
    }

    #[test]
    fn auto_workspace_cleanup_never_touches_operator_workdir() {
        let tmp = TempDir::new().unwrap();
        let operator_workdir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&operator_workdir).unwrap();
        {
            let _guard = AutoWorkspaceCleanup {
                workspace: None,
                reclaim: Reclaim::Always,
            };
        } // drop here — must NOT touch anything
        assert!(operator_workdir.exists(), "operator --workdir must never be cleaned");
    }

    /// A panic or an early `?` in a started run drops the guard with nobody to decide for it.
    #[test]
    fn a_started_runs_workspace_goes_only_when_it_is_empty() {
        let tmp = TempDir::new().unwrap();
        for (is_lab, wrote, stays) in [(false, true, true), (false, false, false), (true, true, false)] {
            let workspace = tmp.path().join(format!("darkmux-dispatch-coder-{is_lab}-{wrote}"));
            std::fs::create_dir(&workspace).unwrap();
            let mut guard = AutoWorkspaceCleanup { workspace: Some(workspace.clone()), reclaim: Reclaim::Always };
            guard.run_started(is_lab);
            if wrote {
                std::fs::write(workspace.join("report.md"), "partial").unwrap();
            }
            assert_eq!(guard.kept().is_some(), stays, "lab {is_lab}, wrote {wrote}");
            drop(guard);
            assert_eq!(workspace.exists(), stays, "lab {is_lab}, wrote {wrote}");
        }
    }

    #[test]
    fn a_resume_command_keeps_the_workspace_it_names() {
        let tmp = TempDir::new().unwrap();
        for is_lab in [false, true] {
            let workspace = tmp.path().join(format!("darkmux-dispatch-coder-{is_lab}"));
            std::fs::create_dir(&workspace).unwrap();
            let mut guard = AutoWorkspaceCleanup { workspace: Some(workspace.clone()), reclaim: Reclaim::Always };
            guard.run_started(is_lab);
            guard.keep_for_resume();
            assert_eq!(guard.kept(), Some(workspace.as_path()));
            drop(guard);
            assert!(workspace.exists(), "lab {is_lab}");
        }
    }

    #[test]
    fn only_a_failed_run_in_an_auto_workspace_names_the_folder_it_keeps() {
        let auto = AutoWorkspaceCleanup { workspace: Some("/w/auto".into()), reclaim: Reclaim::Never };
        let given = AutoWorkspaceCleanup { workspace: None, reclaim: Reclaim::Never };
        for (cleanup, exit_code, stderr, named) in [(&auto, 1, "boom", true), (&auto, 137, "", true), (&auto, 0, "note\n", false), (&given, 1, "boom", false)] {
            let said = cleanup.named_after_exit(exit_code, stderr.to_string());
            assert!(said.starts_with(stderr), "{said}");
            let own_lines = said.lines().filter(|l| l.starts_with("darkmux dispatch: its workspace is kept") && l.ends_with(" at /w/auto"));
            assert_eq!(own_lines.count(), usize::from(named), "{said}");
            assert!(named || said == stderr, "{said}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_that_cannot_be_listed_is_not_called_empty() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let locked = tmp.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let listed = std::fs::read_dir(&locked).is_ok();
        let empty = is_empty_or_gone(&locked);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(empty, listed, "only a reader no permission stops sees it empty");
        assert!(is_empty_or_gone(&tmp.path().join("gone")));
    }


    #[test]
    fn the_docker_bail_names_the_remedy_it_is_given() {
        let with = preflight_result_for(DockerRuntimeStatus::BinaryMissing, Some("`runtime.sandbox` is `docker`, so Docker must run"))
            .unwrap_err()
            .to_string();
        assert!(with.ends_with("\n`runtime.sandbox` is `docker`, so Docker must run."), "{with}");
        let without = preflight_result_for(DockerRuntimeStatus::BinaryMissing, None).unwrap_err().to_string();
        assert!(without.ends_with("and retry."), "{without}");
    }

    #[test]
    fn preflight_ready_is_ok() {
        assert!(preflight_result_for(DockerRuntimeStatus::Ready, None).is_ok());
    }

    #[test]
    fn preflight_binary_missing_bails_with_install_hint() {
        let msg = preflight_result_for(DockerRuntimeStatus::BinaryMissing, darkmux_sandbox::Selection { kind: darkmux_sandbox::BackendKind::Docker, source: darkmux_types::config_access::Source::Config }.docker_remedy().as_deref())
            .unwrap_err()
            .to_string();
        assert!(msg.contains("isn't on PATH"), "{msg}");
        assert!(msg.contains("Install Docker Desktop"), "{msg}");
        assert!(msg.contains("`runtime.sandbox` is `docker`"), "{msg}");
    }

    #[test]
    fn preflight_daemon_unreachable_surfaces_stderr_and_start_hint() {
        let msg = preflight_result_for(DockerRuntimeStatus::DaemonUnreachable(
            "Cannot connect to the Docker daemon".to_string(),
        ), darkmux_sandbox::Selection { kind: darkmux_sandbox::BackendKind::Docker, source: darkmux_types::config_access::Source::Config }.docker_remedy().as_deref())
        .unwrap_err()
        .to_string();
        assert!(msg.contains("`docker version` failed"), "{msg}");
        assert!(msg.contains("Start Docker Desktop"), "{msg}");
        assert!(msg.contains("Cannot connect to the Docker daemon"), "{msg}");
        assert!(msg.contains("`runtime.sandbox` is `docker`"), "{msg}");
    }

    #[test]
    fn preflight_image_missing_mentions_pull_then_build_fallback() {
        let msg = preflight_result_for(DockerRuntimeStatus::ImageMissing, None)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("GHCR"), "{msg}");
        assert!(msg.contains("ghcr.io/kstrat2001/darkmux-runtime:"), "{msg}");
        assert!(
            msg.contains(&format!(
                "docker build --build-arg DARKMUX_VERSION={} -f runtime/Dockerfile -t darkmux-runtime:latest .",
                env!("CARGO_PKG_VERSION")
            )),
            "{msg}"
        );
    }

    #[test]
    fn a_default_image_plan_dispatch_would_refuse_reads_refused_not_missing() {
        use crate::runtime_image::{pinned_runtime_image, plan_default_image, ImageInspection, ImageInspector};
        struct Contradicting;
        impl ImageInspector for Contradicting {
            fn inspect(&self, image: &str) -> ImageInspection {
                if image == pinned_runtime_image("9.9.9") {
                    ImageInspection::Present { id: "sha256:x".into(), version_label: Some("1.0.0".into()) }
                } else {
                    ImageInspection::Absent
                }
            }
        }
        struct Empty;
        impl ImageInspector for Empty {
            fn inspect(&self, _: &str) -> ImageInspection {
                ImageInspection::Absent
            }
        }
        match status_for_plan(plan_default_image(&Contradicting, "9.9.9", None)) {
            DockerRuntimeStatus::ImageRefused(msg) => assert!(msg.contains("1.0.0"), "{msg}"),
            other => panic!("expected ImageRefused, got {other:?}"),
        }
        assert_eq!(
            status_for_plan(plan_default_image(&Empty, "9.9.9", None)),
            DockerRuntimeStatus::ImageMissing
        );
        assert!(preflight_result_for(DockerRuntimeStatus::ImageRefused("refusing: x".into()), None)
            .unwrap_err()
            .to_string()
            .contains("refusing: x"));
    }

    #[test]
    fn ghcr_image_pins_to_the_crate_version() {
        assert_eq!(
            ghcr_runtime_image(),
            format!("ghcr.io/kstrat2001/darkmux-runtime:{}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn darkmux_runtime_image_recognized_no_inject() {
        assert!(is_darkmux_runtime_image(RUNTIME_IMAGE));
        assert!(is_darkmux_runtime_image(&ghcr_runtime_image()));
        assert!(is_darkmux_runtime_image(
            "ghcr.io/kstrat2001/darkmux-runtime:1.2.3"
        ));
        assert!(is_darkmux_runtime_image("darkmux-runtime:4.0-rc"));
        assert!(!is_darkmux_runtime_image("darkmux-runtime-bun:local"));
        assert!(!is_darkmux_runtime_image("rust:slim"));
        assert!(!is_darkmux_runtime_image("ubuntu:24.04"));
        assert!(!is_darkmux_runtime_image(
            "ghcr.io/kstrat2001/darkmux-runtime-evil:latest"
        ));
    }

    #[test]
    fn preflight_probe_error_bails_with_underlying_error() {
        let msg = preflight_result_for(DockerRuntimeStatus::ProbeError("boom".to_string()), None)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("running `docker images`"), "{msg}");
        assert!(msg.contains("boom"), "{msg}");
    }



    #[test]
    fn effective_turn_delay_ms_forces_zero_for_agentic_remote_regardless_of_config() {
        assert_eq!(effective_turn_delay_ms(3000, true), 0);
        assert_eq!(effective_turn_delay_ms(0, true), 0);
    }

    #[test]
    fn effective_turn_delay_ms_passes_through_unchanged_for_local() {
        assert_eq!(effective_turn_delay_ms(3000, false), 3000);
        assert_eq!(effective_turn_delay_ms(0, false), 0);
    }


    #[test]
    #[serial]
    fn dispatch_start_payload_carries_the_bounds_key_with_the_expected_shape() {
        let prev = std::env::var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL").ok();
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL") };

        let payload = serde_json::to_value(dispatch_start_payload(
            "darkmux-runtime:latest",
            "read x.txt",
            "system prompt",
            std::path::Path::new("/tmp/ws"),
            false,
            None,
            None,
            None,
            &[],
            &Default::default(),
        ).unwrap()).unwrap();

        assert!(payload.get("bounds").is_some(), "dispatch_start_payload must carry a bounds key: {payload}");
        assert_eq!(
            payload["bounds"]["max_tokens_per_call"],
            serde_json::json!({"value": null, "source": "built-in"}),
            "bounds must be the SAME shape resolved_runtime_bounds produces: {payload}"
        );
        assert!(payload.get("runtime").is_none(), "no topology key: {payload}");
        assert_eq!(payload["image"], serde_json::json!("darkmux-runtime:latest"));
        assert_eq!(payload["prompt_chars"], serde_json::json!("read x.txt".chars().count()));
        assert_eq!(payload["workspace"], serde_json::json!("/tmp/ws"));
        assert_eq!(
            payload["flow_schema"],
            serde_json::json!(darkmux_flow::FLOW_SCHEMA_VERSION),
            "dispatch.start must stamp the flow schema version: {payload}"
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL"),
            }
        }
    }

    #[serial]
    #[test]
    fn dispatch_start_payload_forces_turn_delay_ms_for_agentic_remote() {
        let payload = serde_json::to_value(dispatch_start_payload(
            "darkmux-runtime:latest",
            "msg",
            "sys",
            std::path::Path::new("/tmp/ws"),
            true,
            None,
            None,
            None,
            &[],
            &Default::default(),
        ).unwrap()).unwrap();
        assert_eq!(payload["bounds"]["turn_delay_ms"]["source"], serde_json::json!("forced-agentic-remote"));
        assert_eq!(payload["turn_delay_ms"], serde_json::json!(0), "the top-level stamp is also forced");
    }

    // (#811) `config_access::config()` is the empty default in this crate's tests, so only ENV and BUILT-IN are
    // reachable here; the CONFIG tier is pinned in `darkmux-types::config_access`.
    #[test]
    #[serial]
    fn resolved_runtime_bounds_names_built_in_when_nothing_is_set() {
        for k in [
            "DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL",
            "DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL",
            "DARKMUX_INACTIVITY_TIMEOUT_SECONDS",
            "DARKMUX_RUNTIME_MAX_TURNS",
            "DARKMUX_RUNTIME_MAX_TOKENS",
            "DARKMUX_TURN_DELAY_MS",
            "DARKMUX_FEEDBACK_INJECTION",
        ] {
            unsafe { std::env::remove_var(k) };
        }
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, None, None).unwrap()).unwrap();
        assert_eq!(
            bounds["max_tokens_per_call"],
            serde_json::json!({"value": null, "source": "built-in"}),
            "an unset optional knob names built-in with a null value, not an absent field: {bounds}"
        );
        assert_eq!(
            bounds["reasoning_checkpoint_interval_tokens"],
            serde_json::json!({"value": null, "source": "built-in"})
        );
        assert_eq!(
            bounds["inactivity_timeout_seconds"],
            serde_json::json!({"value": 600, "source": "built-in"})
        );
        assert_eq!(bounds["max_turns"], serde_json::json!({"value": null, "source": "built-in"}));
        assert_eq!(bounds["max_tokens"], serde_json::json!({"value": null, "source": "built-in"}));
        assert_eq!(bounds["feedback_injection"], serde_json::json!({"value": true, "source": "built-in"}));
    }


    #[test]
    #[serial]
    fn resolved_runtime_bounds_names_built_in_for_thermal_and_battery_pacing() {
        for k in [
            "DARKMUX_THERMAL_ENABLED",
            "DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN",
            "DARKMUX_POWER_MIN_BATTERY_PCT",
        ] {
            unsafe { std::env::remove_var(k) };
        }
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, None, None).unwrap()).unwrap();
        assert_eq!(
            bounds["thermal_pacing_enabled"],
            serde_json::json!({"value": true, "source": "built-in"}),
            "thermal pacing defaults to armed: {bounds}"
        );
        assert_eq!(
            bounds["battery_pause_enabled"],
            serde_json::json!({"value": true, "source": "built-in"}),
            "battery pause defaults to armed: {bounds}"
        );
        assert_eq!(
            bounds["battery_pause_floor_pct"],
            serde_json::json!({"value": 50, "source": "built-in"}),
            "battery floor defaults to 50: {bounds}"
        );
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_names_env_when_thermal_and_battery_pacing_are_overridden() {
        for k in [
            "DARKMUX_THERMAL_ENABLED",
            "DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN",
            "DARKMUX_POWER_MIN_BATTERY_PCT",
        ] {
            unsafe { std::env::remove_var(k) };
        }
        unsafe { std::env::set_var("DARKMUX_THERMAL_ENABLED", "false") };
        unsafe { std::env::set_var("DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN", "off") };
        unsafe { std::env::set_var("DARKMUX_POWER_MIN_BATTERY_PCT", "35") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, None, None).unwrap()).unwrap();
        assert_eq!(bounds["thermal_pacing_enabled"], serde_json::json!({"value": false, "source": "env"}));
        assert_eq!(bounds["battery_pause_enabled"], serde_json::json!({"value": false, "source": "env"}));
        assert_eq!(bounds["battery_pause_floor_pct"], serde_json::json!({"value": 35, "source": "env"}));
        for k in [
            "DARKMUX_THERMAL_ENABLED",
            "DARKMUX_POWER_PAUSE_RUNNING_BELOW_MIN",
            "DARKMUX_POWER_MIN_BATTERY_PCT",
        ] {
            unsafe { std::env::remove_var(k) };
        }
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_names_env_when_an_env_var_wins() {
        for k in [
            "DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL",
            "DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL",
            "DARKMUX_INACTIVITY_TIMEOUT_SECONDS",
        ] {
            unsafe { std::env::remove_var(k) };
        }
        unsafe { std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", "4000") };
        unsafe { std::env::set_var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL", "500") };
        unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "120") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, None, None).unwrap()).unwrap();
        assert_eq!(bounds["max_tokens_per_call"], serde_json::json!({"value": 4000, "source": "env"}));
        assert_eq!(
            bounds["reasoning_checkpoint_interval_tokens"],
            serde_json::json!({"value": 500, "source": "env"})
        );
        assert_eq!(
            bounds["inactivity_timeout_seconds"],
            serde_json::json!({"value": 120, "source": "env"})
        );
        for k in [
            "DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL",
            "DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL",
            "DARKMUX_INACTIVITY_TIMEOUT_SECONDS",
        ] {
            unsafe { std::env::remove_var(k) };
        }
    }


    #[test]
    #[serial]
    fn effective_max_turns_uses_the_override_when_the_operator_set_nothing() {
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_MAX_TURNS") };
        assert_eq!(effective_max_turns(Some(20)), Some(20));
        assert_eq!(effective_max_turns(None), None, "no override, nothing configured ⇒ uncapped");
    }

    #[test]
    #[serial]
    fn effective_max_turns_lets_an_operators_explicit_env_setting_win_over_the_override() {
        unsafe { std::env::set_var("DARKMUX_RUNTIME_MAX_TURNS", "5") };
        assert_eq!(effective_max_turns(Some(20)), Some(5));
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_MAX_TURNS") };
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_max_turns_names_launcher_when_the_override_wins() {
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_MAX_TURNS") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, Some(15), None).unwrap()).unwrap();
        assert_eq!(bounds["max_turns"], serde_json::json!({"value": 15, "source": "launcher"}));
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_max_turns_names_env_when_the_operator_set_one() {
        unsafe { std::env::set_var("DARKMUX_RUNTIME_MAX_TURNS", "5") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, Some(15), None).unwrap()).unwrap();
        assert_eq!(
            bounds["max_turns"],
            serde_json::json!({"value": 5, "source": "env"}),
            "the operator's own env setting must win over the launcher's derived override"
        );
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_MAX_TURNS") };
    }


    #[test]
    #[serial]
    fn effective_inactivity_timeout_seconds_uses_the_default_when_nothing_is_set() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS") };
        assert_eq!(
            effective_inactivity_timeout_seconds(None),
            (
                600,
                crate::dispatch_internal::InactivityBudgetSource::Resolved(
                    darkmux_types::config_access::Source::BuiltIn,
                ),
            )
        );
        if let Some(v) = prev {
            unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v) };
        }
    }

    #[test]
    #[serial]
    fn effective_inactivity_timeout_seconds_applies_the_cli_override_when_nothing_else_is_set() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS") };
        assert_eq!(
            effective_inactivity_timeout_seconds(Some(45)),
            (45, crate::dispatch_internal::InactivityBudgetSource::Cli),
            "an explicit --timeout must actually take effect on the container path — \
             this is the exact bug #2480 was filed against, and (#2480 review, \
             finding 5) the tier it reports must be `cli`, not a borrowed `env`"
        );
        if let Some(v) = prev {
            unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v) };
        }
    }

    #[test]
    #[serial]
    fn effective_inactivity_timeout_seconds_cli_override_wins_over_a_configured_env_value() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "1200") };
        assert_eq!(
            effective_inactivity_timeout_seconds(Some(30)),
            (30, crate::dispatch_internal::InactivityBudgetSource::Cli)
        );
        assert_eq!(
            effective_inactivity_timeout_seconds(None),
            (
                1200,
                crate::dispatch_internal::InactivityBudgetSource::Resolved(
                    darkmux_types::config_access::Source::Env,
                ),
            ),
            "no override ⇒ the operator's own configured value is untouched, and it \
             still reports as `env` — the tier that actually decided it"
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_inactivity_timeout_names_cli_when_the_override_wins() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "1200") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, None, Some(30)).unwrap()).unwrap();
        assert_eq!(
            bounds["inactivity_timeout_seconds"],
            serde_json::json!({"value": 30, "source": "cli"}),
            "the operator-facing bounds block must show the number that ACTUALLY \
             governed the dispatch, not the configured value it overrode: {bounds}"
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_inactivity_timeout_passes_through_with_no_override() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, None, None).unwrap()).unwrap();
        assert_eq!(
            bounds["inactivity_timeout_seconds"],
            serde_json::json!({"value": 600, "source": "built-in"})
        );
        if let Some(v) = prev {
            unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v) };
        }
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_turn_delay_ms_passes_through_for_a_local_dispatch() {
        let prev = std::env::var("DARKMUX_TURN_DELAY_MS").ok();
        unsafe { std::env::set_var("DARKMUX_TURN_DELAY_MS", "3000") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(false, None, None).unwrap()).unwrap();
        assert_eq!(
            bounds["turn_delay_ms"],
            serde_json::json!({"value": 3000, "source": "env"}),
            "a LOCAL dispatch's turn_delay_ms row is the plain {{value, source}} shape, \
             same as every other knob — got {bounds}"
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_TURN_DELAY_MS", v),
                None => std::env::remove_var("DARKMUX_TURN_DELAY_MS"),
            }
        }
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_turn_delay_ms_is_self_explaining_when_forced_agentic_remote() {
        let prev = std::env::var("DARKMUX_TURN_DELAY_MS").ok();
        unsafe { std::env::set_var("DARKMUX_TURN_DELAY_MS", "5000") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(true, None, None).unwrap()).unwrap();
        assert_eq!(
            bounds["turn_delay_ms"],
            serde_json::json!({
                "value": 0,
                "source": "forced-agentic-remote",
                "configured_value": {"value": 5000, "source": "env"},
            }),
            "the row must show the forced 0 AND the configured 5000 it overrode, not just the \
             forced value paired with the configured value's source — got {bounds}"
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_TURN_DELAY_MS", v),
                None => std::env::remove_var("DARKMUX_TURN_DELAY_MS"),
            }
        }
    }

    #[test]
    #[serial]
    fn resolved_runtime_bounds_turn_delay_ms_forced_shape_holds_even_at_the_default() {
        let prev = std::env::var("DARKMUX_TURN_DELAY_MS").ok();
        unsafe { std::env::remove_var("DARKMUX_TURN_DELAY_MS") };
        let bounds = serde_json::to_value(resolved_runtime_bounds(true, None, None).unwrap()).unwrap();
        assert_eq!(
            bounds["turn_delay_ms"],
            serde_json::json!({
                "value": 0,
                "source": "forced-agentic-remote",
                "configured_value": {"value": 0, "source": "built-in"},
            }),
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_TURN_DELAY_MS", v),
                None => std::env::remove_var("DARKMUX_TURN_DELAY_MS"),
            }
        }
    }

    #[test]
    #[serial]
    fn config_path_reaches_dispatch_resolvers_not_just_env() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"probe":{"models":[{"id":"probe-model","n_ctx":12345,"role":"primary"}],"runtime":{"compaction":{"mode":"default"}}}},"default_profile":"probe"}"#,
        )
        .unwrap();
        // Clear the env so this proves the flag (`config_path`), not the env.
        let prev = std::env::var("DARKMUX_PROFILES").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::remove_var("DARKMUX_PROFILES") };
        let from_flag = resolve_context_window_internal(None, None, pf.to_str()).unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_PROFILES", v),
                None => std::env::remove_var("DARKMUX_PROFILES"),
            }
        }
        assert_eq!(
            from_flag,
            Some(12345),
            "config_path (lab --profiles-file) must reach the dispatch resolver, \
             not fall through to env/default (#984)"
        );
    }


    #[test]
    fn resolve_dispatch_model_internal_hard_fails_on_malformed_registry_no_probe_fallback() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(&pf, "this is not valid json at all").unwrap();

        let role: crate::types::Role = serde_json::from_str(
            r#"{"id":"r","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap();

        let err = resolve_dispatch_model_internal(&role, None, pf.to_str(), false, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("not loadable"),
            "expected the hard-stop registry-load error, got: {msg}"
        );
    }

    #[test]
    #[serial]
    fn resolve_context_window_internal_unaffected_by_invalid_sibling_crew() {
        // Context-window resolution, because model selection runs `lms`, which a unit test must not.
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"models":[{"id":"model-a","n_ctx":32000}]},
                    "cloud":{"models":[
                        {"id":"gpt-remote","n_ctx":100000,"endpoint":"azure"}
                    ]}
                },
                "endpoints":{"azure":{"url":"https://example.azure.com/openai"}},
                "default_profile":"fast",
                "crews":{"bad":{"seats":{"review-probe":[{"profile":"cloud"}]}}}}"#,
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_PROFILES").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::remove_var("DARKMUX_PROFILES") };
        let window = resolve_context_window_internal(None, None, pf.to_str()).unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_PROFILES", v),
                None => std::env::remove_var("DARKMUX_PROFILES"),
            }
        }
        assert_eq!(
            window,
            Some(32000),
            "an invalid crew elsewhere in the registry must not affect \
             resolution of the sibling default profile (#1269)"
        );
    }


    fn quarantine_test_role() -> crate::types::Role {
        serde_json::from_str(
            r#"{"id":"r","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap()
    }

    #[test]
    fn resolve_dispatch_model_internal_bails_on_quarantined_requested_profile() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"models":[{"id":"model-a","n_ctx":32000}]},
                    "review":{"models":[{"n_ctx":32000}]}
                },
                "default_profile":"fast"}"#,
        )
        .unwrap();

        let err =
            resolve_dispatch_model_internal(&quarantine_test_role(), Some("review"), pf.to_str(), false, false)
                .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("quarantined"), "got: {msg}");
        assert!(msg.contains("\"review\""), "got: {msg}");
        assert!(msg.contains("missing field `id`"), "got: {msg}");
        assert!(msg.contains("darkmux doctor"), "got: {msg}");
    }

    #[test]
    fn resolve_dispatch_model_internal_bails_on_quarantined_default_profile() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"models":[{"id":"model-a","n_ctx":32000}]},
                    "broken":{"models":[{"n_ctx":32000}]}
                },
                "default_profile":"broken"}"#,
        )
        .unwrap();

        let err = resolve_dispatch_model_internal(&quarantine_test_role(), None, pf.to_str(), false, false)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("quarantined"), "got: {msg}");
        assert!(msg.contains("\"broken\""), "got: {msg}");
        assert!(msg.contains("darkmux doctor"), "got: {msg}");
        assert!(!msg.contains("no profile resolves"), "the quarantine error, not the generic one: {msg}");
    }


    #[test]
    fn resolve_dispatch_model_internal_hard_fails_when_no_profile_resolves() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(&pf, r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#).unwrap();

        let err = resolve_dispatch_model_internal(&quarantine_test_role(), None, pf.to_str(), false, false)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("no profile resolves for role `r`"), "got: {msg}");
        assert!(msg.contains("default_profile"), "names the fix: {msg}");
    }

    #[test]
    fn resolve_dispatch_model_internal_names_an_undefined_requested_profile() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(&pf, r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#).unwrap();
        let err = resolve_dispatch_model_internal(&quarantine_test_role(), Some("ghost"), pf.to_str(), false, false)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`--profile ghost` is not defined"), "got: {msg}");
        assert!(!msg.contains("no --profile"), "a --profile WAS given: {msg}");
        assert!(msg.contains("Set `\"default_profile\": \"<name>\"`"), "the one fix wording: {msg}");
    }

    /// Why: #1311, #4026.
    #[test]
    fn a_keychain_read_gives_the_secret_or_names_the_item_and_the_fix() {
        use darkmux_flow::KeychainRead;
        let read = |outcome| secret_or_why(outcome, "my-item", " export `KEY`, or").map_err(|e| e.to_string());
        assert_eq!(read(KeychainRead::Found("s3cret\n".into())).unwrap(), "s3cret");
        for (outcome, tag, says) in [
            (KeychainRead::NotText, "not-text", "not UTF-8 text"),
            (KeychainRead::Absent, "absent", "security add-generic-password -s my-item -a <account> -w\n"),
            (KeychainRead::TimedOut, "timeout", "security unlock-keychain"),
            (KeychainRead::Unavailable, "unavailable", "Could not run"),
        ] {
            assert_eq!(format!("{outcome:?}"), tag);
            let why = read(outcome).unwrap_err();
            assert!(why.contains("`my-item`") && why.contains(says), "{tag}: {why}");
        }
        assert!(!format!("{:?}", KeychainRead::Found("s3cret".into())).contains("s3cret"));
    }

    /// Why: #3726.
    #[test]
    fn a_default_profile_that_names_no_profile_is_named_not_called_missing() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(&pf, r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}},"default_profile":"ghost"}"#).unwrap();
        for requested in [None, Some("other")] {
            let err = resolve_dispatch_model_internal(&quarantine_test_role(), requested, pf.to_str(), false, false).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("default_profile `ghost` is not defined in"), "got: {msg}");
            assert!(!msg.contains("no default_profile"), "it is set: {msg}");
            assert!(msg.contains("`darkmux profile list`") && msg.contains("profiles.json"), "names the fix: {msg}");
        }
    }

    #[test]
    fn resolve_target_fails_early_when_no_profile_resolves() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(&pf, r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#).unwrap();
        let err = super::resolve_target(&quarantine_test_role(), None, pf.to_str(), false).unwrap_err();
        assert!(format!("{err:#}").contains("no profile resolves for role `r`"), "got: {err:#}");
    }

    #[test]
    fn resolve_dispatch_model_internal_hard_fails_when_the_profile_selects_no_model() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"fast":{"models":[{"id":"util-4b","n_ctx":32000}]}},
                "default_profile":"fast",
                "internal":{"utility":{"id":"util-4b","n_ctx":32000}}}"#,
        )
        .unwrap();

        let err = resolve_dispatch_model_internal(&quarantine_test_role(), None, pf.to_str(), false, false)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("profile `fast` selects no model for role `r`"), "got: {msg}");
    }

    #[test]
    fn resolve_context_window_internal_bails_on_quarantined_profile() {
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"models":[{"id":"model-a","n_ctx":32000}]},
                    "review":{"models":[{"n_ctx":32000}]}
                },
                "default_profile":"fast"}"#,
        )
        .unwrap();
        let err = resolve_context_window_internal(None, Some("review"), pf.to_str()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("quarantined") && msg.contains("\"review\""), "got: {msg}");

        let window = resolve_context_window_internal(None, Some("fast"), pf.to_str()).unwrap();
        assert_eq!(window, Some(32000));
    }

    // (#811) `config_access` is empty in this crate's tests, so these drive the pure
    // `resolve_role_aware_profile_with` with the binding passed in.

    fn role_profiles_test_registry() -> darkmux_types::ProfileRegistry {
        serde_json::from_str(
            r#"{"profiles":{
                    "fast":{"models":[{"id":"model-fast","n_ctx":32000}]},
                    "big":{"models":[{"id":"model-big","n_ctx":128000}]}
                },
                "default_profile":"fast"}"#,
        )
        .unwrap()
    }

    #[test]
    fn resolve_role_aware_profile_with_honors_the_mapped_binding_when_unmapped_by_override() {
        let reg = role_profiles_test_registry();
        let resolved = resolve_role_aware_profile_with("coder", None, Some("big".to_string()), &reg)
            .unwrap()
            .expect("a mapped role must resolve to its bound profile, not fall through to None");
        assert_eq!(resolved.0, "big", "role_profiles.coder=big must resolve to the `big` profile, not `default_profile`");
        assert_eq!(resolved.1.models[0].id, "model-big");
    }

    #[test]
    fn resolve_role_aware_profile_with_explicit_override_wins_over_the_map() {
        let reg = role_profiles_test_registry();
        let resolved = resolve_role_aware_profile_with("coder", Some("fast"), Some("big".to_string()), &reg)
            .unwrap()
            .expect("an explicit override must still resolve");
        assert_eq!(resolved.0, "fast", "explicit --profile must win over the role_profiles map binding");
    }

    #[test]
    fn resolve_role_aware_profile_with_falls_to_default_profile_when_unmapped() {
        let reg = role_profiles_test_registry();
        let resolved = resolve_role_aware_profile_with("coder", None, None, &reg)
            .unwrap()
            .expect("default_profile must still resolve when unmapped");
        assert_eq!(resolved.0, "fast");
    }

    #[test]
    fn resolve_role_aware_profile_with_dangling_mapped_binding_is_a_loud_error() {
        let reg = role_profiles_test_registry();
        let err = resolve_role_aware_profile_with("coder", None, Some("ghost-profile".to_string()), &reg)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("coder"), "names the role: {msg}");
        assert!(msg.contains("ghost-profile"), "names the dangling profile: {msg}");
        assert!(
            msg.contains("config set role_profiles.coder"),
            "hint names the fix: {msg}"
        );
    }

    // (#2914) Both profiles still list `util-4b` with a window of their own; the compactor must read
    // `internal.utility` (120000) instead.
    fn role_windows_registry(state: &darkmux_types::test_isolation::IsolatedState) -> std::path::PathBuf {
        let pf = state.join("profiles-2905.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"default_model":"model-fast","models":[
                        {"id":"model-fast","n_ctx":32000},
                        {"id":"util-4b","n_ctx":16000}
                    ]},
                    "big":{"default_model":"model-big","models":[
                        {"id":"model-big","n_ctx":128000},
                        {"id":"util-4b","n_ctx":64000}
                    ]}
                },
                "internal":{"utility":{"id":"util-4b","n_ctx":120000}},
                "default_profile":"fast"}"#,
        )
        .unwrap();
        pf
    }

    fn windows_role(skills: &[&str]) -> crate::types::Role {
        serde_json::from_value(serde_json::json!({
            "id": "coder",
            "description": "d",
            "skills": skills,
            "tool_palette": {"allow": [], "deny": []},
            "escalation_contract": "bail-with-explanation",
        }))
        .unwrap()
    }

    #[test]
    #[serial]
    fn the_proposer_profile_is_the_one_the_dispatch_resolved() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = state.join("profiles-2265-proposer.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                "main":{"default_model":"m","models":[{"id":"m","n_ctx":32000,"capabilities":{"code":1.0}}]},
                "alt":{"default_model":"m","models":[{"id":"m","n_ctx":32000,"capabilities":{"code":1.0}}]}},
                "default_profile":"main"}"#,
        )
        .unwrap();
        let role = windows_role(&["coding"]);
        let no_load = |_: &darkmux_types::ProfileModel| Ok(());
        let nothing_loaded = || Ok(Vec::new());
        let resolve = |profile: Option<&str>| {
            resolve_dispatch_model_with_hosts(&role, profile, pf.to_str(), true, false, &no_load, &nothing_loaded)
                .unwrap()
                .profile_name
        };
        assert_eq!(resolve(None), "main");
        assert_eq!(resolve(Some("alt")), "alt");
    }

    #[test]
    #[serial]
    fn dispatch_compaction_reads_the_utility_endpoint() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let role = windows_role(&["coding"]);
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "coder".to_string();
        let resolve = |utility: &str, opts: &mut crate::dispatch::DispatchOpts| {
            let pf = state.join("profiles-3207.json");
            std::fs::write(
                &pf,
                format!(
                    r#"{{"profiles":{{"p":{{"models":[{{"id":"w","n_ctx":32000}}]}}}},"default_profile":"p",
                        "endpoints":{{"mlx":{{"url":"http://127.0.0.1:8080/v1"}},"lms":{{"managed":"lmstudio"}}}},
                        "internal":{{"utility":{utility}}}}}"#
                ),
            )
            .unwrap();
            opts.config_path = Some(pf.to_str().unwrap().to_string());
            resolve_dispatch_compaction(&role, opts)
        };
        let unmanaged = resolve(r#"{"id":"mlx-util","n_ctx":16384,"endpoint":"mlx"}"#, &mut opts).unwrap();
        let u = unmanaged.unmanaged_compactor.expect("the unmanaged binding compacts");
        assert_eq!((u.id.as_str(), u.n_ctx), ("mlx-util", Some(16_384)));
        assert_eq!(unmanaged.compaction.compactor_model.as_deref(), Some("mlx-util"));
        assert!(resolve(r#"{"id":"u","n_ctx":8,"endpoint":"lms"}"#, &mut opts).unwrap().unmanaged_compactor.is_none());
        assert!(resolve(r#"{"id":"u","n_ctx":8}"#, &mut opts).unwrap().unmanaged_compactor.is_none());
        let err = resolve(r#"{"id":"u","n_ctx":8,"endpoint":"nope"}"#, &mut opts).expect_err("a dangling endpoint fails the dispatch");
        assert!(format!("{err:#}").contains("`nope`"), "{err:#}");
    }

    #[test]
    #[serial]
    fn dispatch_compaction_refuses_a_utility_binding_on_an_engine_server() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let role = windows_role(&["coding"]);
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "coder".to_string();
        for (endpoint, backend) in [("fl", "flint"), ("tf", "tensorfold")] {
            let pf = state.join("profiles-3698.json");
            std::fs::write(
                &pf,
                format!(
                    r#"{{"profiles":{{"p":{{"models":[{{"id":"w","n_ctx":32000}}]}}}},"default_profile":"p",
                        "endpoints":{{"fl":{{"managed":"flint","port":8092}},"tf":{{"managed":"tensorfold","port":8091}}}},
                        "internal":{{"utility":{{"id":"u","n_ctx":8192,"endpoint":"{endpoint}"}}}}}}"#
                ),
            )
            .unwrap();
            opts.config_path = Some(pf.to_str().unwrap().to_string());
            let err = resolve_dispatch_compaction(&role, &opts).expect_err(backend);
            assert!(format!("{err:#}").contains(&format!("`{backend}` endpoint")), "{err:#}");
        }
    }

    #[test]
    #[serial]
    fn prepare_unmanaged_compactor_reads_the_endpoints_auth() {
        // The credential read writes a liveness line: keep it in this test's own tree.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let mut reg: darkmux_types::ProfileRegistry = serde_json::from_str(
            r#"{"profiles":{},"endpoints":{"mlx":{"url":"http://127.0.0.1:8080/v1",
                "auth":{"type":"bearer","key_env":"DARKMUX_TEST_3207_UTIL_KEY"}}},
                "internal":{"utility":{"id":"mlx-util","n_ctx":16384,"endpoint":"mlx"}}}"#,
        )
        .unwrap();
        reg.materialize_endpoints();
        let utility = crate::target::utility_target_in(&reg).unwrap().unwrap();
        let prev = std::env::var("DARKMUX_TEST_3207_UTIL_KEY").ok();
        unsafe { std::env::set_var("DARKMUX_TEST_3207_UTIL_KEY", "util-secret") };
        let mut on = crate::dispatch::CompactionDispatchArgs { compactor_model: Some("mlx-util".into()), ..Default::default() };
        let header = prepare_unmanaged_compactor(&mut on, &utility, darkmux_sandbox::BackendKind::Docker);
        let mut no_window = utility.clone();
        no_window.n_ctx = None;
        let mut off = crate::dispatch::CompactionDispatchArgs { compactor_model: Some("mlx-util".into()), ..Default::default() };
        let refused = prepare_unmanaged_compactor(&mut off, &no_window, darkmux_sandbox::BackendKind::Docker);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_TEST_3207_UTIL_KEY", v),
                None => std::env::remove_var("DARKMUX_TEST_3207_UTIL_KEY"),
            }
        }
        assert_eq!(header.unwrap(), Some(("Authorization".to_string(), "Bearer util-secret".to_string())));
        assert_eq!(on.compactor_chat_url.as_deref(), Some("http://host.docker.internal:8080/v1/chat/completions"));
        assert_eq!(refused.unwrap(), None, "no compaction, no credential read");
    }

    #[test]
    #[serial]
    fn the_window_is_the_selected_models_own_not_the_profile_defaults() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = state.join("profiles-2902-window.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"mixed":{"default_model":"generalist","models":[
                    {"id":"generalist","n_ctx":32000,"capabilities":{"reasoning":1.0}},
                    {"id":"codestar","n_ctx":128000,"capabilities":{"code":1.0}}
                ]}},
                "default_profile":"mixed"}"#,
        )
        .unwrap();
        let role = windows_role(&["coding"]);
        let picked = resolve_target(&role, None, pf.to_str(), false).unwrap().unwrap();
        assert_eq!(picked.model.id, "codestar", "precondition: selection picks the non-default model");
        let window = resolve_dispatch_windows_with(&role, None, None, pf.to_str(), false).unwrap();
        assert_eq!(window, Some(128_000), "the selected model's window, not the default model's 32000");
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "coder".to_string();
        opts.config_path = Some(pf.to_str().unwrap().to_string());
        let resolved = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(resolved.compaction.context_window, Some(128_000), "dispatch() compacts at the same window");

        let reg = darkmux_profiles::profiles::load_registry(pf.to_str()).unwrap().registry;
        opts.compaction = crate::dispatch::CompactionDispatchArgs::from_profile(&reg.profiles["mixed"]);
        let prefilled = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(prefilled.compaction.context_window, Some(128_000), "a profile-prefilled args still compacts at the selected model's window");
        opts.compaction.context_window = Some(50_000);
        assert_eq!(resolve_dispatch_compaction(&role, &opts).unwrap().compaction.context_window, Some(50_000));
        assert_eq!(dispatch_window("coder", Some("mixed"), pf.to_str(), true).unwrap(), Some(128_000));
    }

    #[test]
    #[serial]
    fn dispatch_windows_follow_the_role_profiles_mapping() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = role_windows_registry(&state);
        let reg = darkmux_profiles::profiles::load_registry(pf.to_str()).unwrap().registry;
        let (model_profile, _) =
            resolve_role_aware_profile_with("coder", None, Some("big".to_string()), &reg).unwrap().unwrap();
        assert_eq!(model_profile, "big", "precondition: the model comes from the mapped profile");
        let window = resolve_dispatch_windows_with(&windows_role(&[]), None, Some("big".to_string()), pf.to_str(), false).unwrap();
        assert_eq!(window, Some(128_000), "a role mapped to `big` must compact at `big`'s window, not default_profile's");
    }

    #[test]
    #[serial]
    fn dispatch_windows_explicit_profile_wins_over_the_role_mapping() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = role_windows_registry(&state);
        let window = resolve_dispatch_windows_with(&windows_role(&[]), Some("fast"), Some("big".to_string()), pf.to_str(), false).unwrap();
        assert_eq!(window, Some(32_000), "an explicit --profile still wins over role_profiles");
    }

    #[test]
    #[serial]
    fn dispatch_windows_unmapped_role_uses_default_profile() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = role_windows_registry(&state);
        let window = resolve_dispatch_windows_with(&windows_role(&[]), None, None, pf.to_str(), false).unwrap();
        assert_eq!(window, Some(32_000), "no mapping, no override: default_profile's window");
    }

    #[test]
    #[serial]
    fn compactor_window_comes_from_internal_utility_never_from_a_profile_entry() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = role_windows_registry(&state);
        let role: crate::types::Role = serde_json::from_str(
            r#"{"id":"coder","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap();
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "coder".to_string();
        opts.config_path = Some(pf.to_str().unwrap().to_string());

        let unmapped = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(unmapped.compaction.context_window, Some(32_000), "the trigger window is still the profile's");
        assert_eq!(
            unmapped.compactor_n_ctx,
            Some(120_000),
            "the compactor loads at internal.utility's n_ctx, not the profile's 16000 leftover"
        );
        assert_eq!(unmapped.utility_model.as_deref(), Some("util-4b"));

        opts.profile_name = Some("big".to_string());
        let explicit = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(explicit.compaction.context_window, Some(128_000));
        assert_eq!(explicit.compactor_n_ctx, Some(120_000), "switching profiles never changes the compactor's window");
    }

    #[test]
    #[serial]
    fn compactor_window_is_undeclared_for_a_binding_without_n_ctx_even_when_a_profile_lists_the_model() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = state.join("profiles-2914-no-window.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"default_model":"model-fast","models":[
                        {"id":"model-fast","n_ctx":32000},
                        {"id":"util-4b","n_ctx":16000}
                    ]}
                },
                "internal":{"utility":{"id":"darkmux:util-4b"}},
                "default_profile":"fast"}"#,
        )
        .unwrap();
        let role: crate::types::Role = serde_json::from_str(
            r#"{"id":"coder","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap();
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "coder".to_string();
        opts.config_path = Some(pf.to_str().unwrap().to_string());
        let resolved = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(resolved.compaction.context_window, Some(32_000));
        assert_eq!(resolved.compactor_n_ctx, None, "a profile entry is not a source for the compactor's window");
        let mut compaction = resolved.compaction;
        let (window, used_fallback) = apply_compactor_window(&mut compaction, resolved.compactor_n_ctx);
        assert_eq!((window, used_fallback), (Some(32_000), true));
    }

    #[test]
    #[serial]
    fn dispatch_compaction_reads_role_profiles_from_config() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = state.join("profiles-2905-live.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"default_model":"model-fast","models":[
                        {"id":"model-fast","n_ctx":32000},
                        {"id":"util-4b","n_ctx":16000}
                    ]},
                    "big":{"default_model":"model-big","models":[
                        {"id":"model-big","n_ctx":128000},
                        {"id":"util-4b","n_ctx":64000}
                    ]}
                },
                "internal":{"utility":{"id":"util-4b","n_ctx":120000}},
                "default_profile":"fast"}"#,
        )
        .unwrap();
        let role: crate::types::Role = serde_json::from_str(
            r#"{"id":"coder","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap();
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "coder".to_string();
        opts.config_path = Some(pf.to_str().unwrap().to_string());

        let unmapped = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(unmapped.compaction.context_window, Some(32_000));
        assert_eq!(unmapped.compactor_n_ctx, Some(120_000));

        let cfg = darkmux_types::config::DarkmuxConfig {
            role_profiles: Some([("coder".to_string(), "big".to_string())].into_iter().collect()),
            ..Default::default()
        };
        let _guard = darkmux_types::config_access::set_config_for_test(cfg);

        let mapped = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(
            mapped.compaction.context_window,
            Some(128_000),
            "role_profiles.coder=big (from config) must size the compaction window from `big`"
        );
        assert_eq!(mapped.compactor_n_ctx, Some(120_000), "the compactor's n_ctx never follows the profile (#2914)");
        assert_eq!(mapped.utility_model.as_deref(), Some("util-4b"));

        opts.profile_name = Some("fast".to_string());
        let explicit = resolve_dispatch_compaction(&role, &opts).unwrap();
        assert_eq!(explicit.compaction.context_window, Some(32_000));
        assert_eq!(explicit.compactor_n_ctx, Some(120_000));
    }

    #[test]
    #[serial]
    fn dispatch_windows_dangling_role_mapping_is_a_loud_error() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = role_windows_registry(&state);
        let err = resolve_dispatch_windows_with(&windows_role(&[]), None, Some("ghost".to_string()), pf.to_str(), false).unwrap_err();
        assert!(format!("{err:#}").contains("ghost"), "got: {err:#}");
    }


    #[test]
    fn apply_compactor_window_records_the_compactors_own_window_not_the_primarys() {
        let mut args = crate::dispatch::CompactionDispatchArgs {
            context_window: Some(32_000),
            compactor_context_window: None,
            ..Default::default()
        };

        let (returned, used_fallback) = super::apply_compactor_window(&mut args, Some(16_000));

        assert_eq!(
            args.compactor_context_window,
            Some(16_000),
            "the COMPACTOR's declared n_ctx must be recorded, not the primary's 32,000 — \
             recording the primary's is the defect #2808 is about"
        );
        assert_ne!(args.compactor_context_window, args.context_window);
        assert_eq!(returned, Some(16_000));
        assert!(!used_fallback, "the compactor declared its own window; no fallback");
    }

    #[test]
    fn apply_compactor_window_falls_back_to_the_primary_and_reports_it() {
        let mut args = crate::dispatch::CompactionDispatchArgs {
            context_window: Some(32_000),
            compactor_context_window: None,
            ..Default::default()
        };

        let (_, used_fallback) = super::apply_compactor_window(&mut args, None);

        assert_eq!(args.compactor_context_window, Some(32_000));
        assert!(used_fallback, "a fallback must be reported, never silent (#44)");
    }

    #[test]
    fn resolve_compactor_load_window_prefers_the_compactor_s_own_n_ctx() {
        let (window, used_fallback) = resolve_compactor_load_window(Some(120_000), Some(262_144));
        assert_eq!(window, Some(120_000));
        assert!(!used_fallback, "the compactor's own n_ctx must not be reported as a fallback");
    }

    #[test]
    fn resolve_compactor_load_window_falls_back_to_the_primary_s_window_when_undeclared() {
        let (window, used_fallback) = resolve_compactor_load_window(None, Some(262_144));
        assert_eq!(window, Some(262_144));
        assert!(used_fallback, "borrowing the primary's window must be reported as a fallback");
    }

    #[test]
    fn resolve_compactor_load_window_is_none_when_neither_side_declares_one() {
        let (window, used_fallback) = resolve_compactor_load_window(None, None);
        assert_eq!(window, None);
        assert!(used_fallback, "still a fallback attempt, even though it resolved to nothing");
    }


    #[test]
    fn volume_mounts_are_the_workspace_and_out_dir() {
        // Must match `runtime::trajectory::RUNTIME_OUT_BASE` (#611): the runtime is built into
        // the image and cannot share the const.
        use darkmux_sandbox::{Access, Mount};
        let args = volume_mounts(Path::new("/host/workspace"), Path::new("/host/out"), false);
        assert_eq!(
            args,
            [Mount { host: PathBuf::from("/host/workspace"), at: "/workspace".to_string(), access: Access::ReadWrite }, Mount { host: PathBuf::from("/host/out"), at: "/darkmux-out".to_string(), access: Access::ReadWrite }],
            "both binds present; out-dir mounts at /darkmux-out"
        );
        assert!(
            !args
                .iter()
                .any(|m| m.at == "/workspace" && m.host == Path::new("/host/out")),
            "out-dir must not be mounted at /workspace"
        );
    }

    #[test]
    fn volume_mounts_make_only_the_workspace_read_only_when_asked() {
        use darkmux_sandbox::{Access, Mount};
        let args = volume_mounts(Path::new("/host/workspace"), Path::new("/host/out"), true);
        assert_eq!(
            args,
            [Mount { host: PathBuf::from("/host/workspace"), at: "/workspace".to_string(), access: Access::ReadOnly }, Mount { host: PathBuf::from("/host/out"), at: "/darkmux-out".to_string(), access: Access::ReadWrite }],
            "workspace bind gains :ro; out-dir bind is unaffected"
        );
    }

    // Git config is isolated so the fixture's shape never depends on this machine's
    // `worktree.useRelativePaths` or `commit.gpgsign`.

    fn run_git_for_test(args: &[&str], cwd: &Path) {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(["-c", "commit.gpgsign=false", "-c", "worktree.useRelativePaths=false"])
            .args(args)
            .output()
            .expect("git must be on PATH to run this test");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn real_worktree_for_test() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let main_repo = tmp.path().join("main-repo");
        std::fs::create_dir(&main_repo).unwrap();
        run_git_for_test(&["init", "-q", "-b", "main"], &main_repo);
        std::fs::write(main_repo.join("f.txt"), "hi\n").unwrap();
        run_git_for_test(&["add", "f.txt"], &main_repo);
        run_git_for_test(&["commit", "-q", "-m", "init"], &main_repo);
        let worktree = tmp.path().join("the-worktree");
        run_git_for_test(
            &["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "wt"],
            &main_repo,
        );
        (tmp, worktree)
    }

    #[test]
    #[serial]
    fn dispatch_warns_at_the_call_site_for_a_real_worktree_workdir() {
        let (_tmp, worktree) = real_worktree_for_test();
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let mut opts = dispatch_preflight_probe_opts();
        opts.workdir = Some(worktree.clone());
        let captured = capture_preflight_warnings(|| {
            // The role id is bogus, so `dispatch()` bails right after the preflight.
            let _ = dispatch(opts);
        });

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        let msg = captured
            .iter()
            .find(|m| m.contains("WARNING"))
            .unwrap_or_else(|| panic!("dispatch() must warn for a worktree workdir; got {captured:?}"));
        assert!(msg.contains("git WORKTREE"), "{msg}");
        assert!(
            msg.contains(&worktree.display().to_string()),
            "the message must name the operator's own workdir value: {msg}"
        );
        assert!(
            msg.contains("worktrees"),
            "the message must surface the real `gitdir:` target: {msg}"
        );
    }

    #[test]
    #[serial]
    fn dispatch_notes_how_a_checkouts_git_dir_was_mounted() {
        let tmp = TempDir::new().unwrap();
        let checkout = tmp.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        let init = std::process::Command::new("git").current_dir(&checkout).args(["init", "-q"]).output().unwrap();
        assert!(init.status.success());
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let run = |read_only: bool, git_writable: bool| {
            let mut opts = dispatch_preflight_probe_opts();
            opts.workdir = Some(checkout.clone());
            opts.workspace_read_only = read_only;
            opts.workdir_git_writable = git_writable;
            capture_preflight_warnings(|| {
                let _ = dispatch(opts);
            })
        };
        // Read-only first: the note prints once per message per process.
        let read_only = run(true, true);
        let default = run(false, false);
        let writable = run(false, true);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        let note = writable
            .iter()
            .find(|m| m.contains("mounted read-write"))
            .unwrap_or_else(|| panic!("dispatch() must note the writable `.git`; got {writable:?}"));
        assert!(note.contains(&checkout.display().to_string()), "{note}");
        let note = default
            .iter()
            .find(|m| m.contains("mounted read-only"))
            .unwrap_or_else(|| panic!("dispatch() must note the read-only `.git`; got {default:?}"));
        assert!(note.contains(&checkout.display().to_string()), "{note}");
        assert!(!default.iter().any(|m| m.contains("mounted read-write")), "{default:?}");
        assert!(!read_only.iter().any(|m| m.contains("`.git`")), "{read_only:?}");
    }

    #[test]
    fn workdir_git_mount_is_read_only_for_a_real_git_dir_unless_opted_in() {
        use darkmux_flow::payload::WorkdirGitMount as M;
        let tmp = TempDir::new().unwrap();
        let w = Some(tmp.path());
        assert_eq!(workdir_git_mount(None, false, false), None, "no --workdir");
        assert_eq!(workdir_git_mount(w, false, false), None, "no .git");
        std::fs::write(tmp.path().join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(workdir_git_mount(w, false, false), None, "a worktree's pointer file");
        assert_eq!(workdir_git_mount(w, false, true), None, "a pointer file, opted in");
        std::fs::remove_file(tmp.path().join(".git")).unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        assert_eq!(workdir_git_mount(w, false, false), Some(M::ReadOnly), "the default");
        assert_eq!(workdir_git_mount(w, false, true), Some(M::ReadWrite), "the opt-in");
        assert_eq!(workdir_git_mount(w, true, false), None, "the whole workspace is read-only");
        #[cfg(unix)]
        {
            let linked = TempDir::new().unwrap();
            std::os::unix::fs::symlink(tmp.path().join(".git"), linked.path().join(".git")).unwrap();
            assert_eq!(workdir_git_mount(Some(linked.path()), false, false), None, "a link is not its own .git");
        }
    }

    #[test]
    fn a_coder_phase_worktree_gets_no_git_mount() {
        // Identity as `-c`, so no `GIT_AUTHOR_*` in the environment for a commit guard to refuse.
        let tmp = TempDir::new().unwrap();
        let (main_repo, worktree) = (tmp.path().join("main-repo"), tmp.path().join("the-worktree"));
        std::fs::create_dir(&main_repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&main_repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "wt"]);
        assert!(std::fs::symlink_metadata(worktree.join(".git")).unwrap().is_file(), "a pointer file");
        let mount = workdir_git_mount(Some(&worktree), false, false);
        assert_eq!(mount, None);
        assert_eq!(read_only_git_dir(&worktree, mount), None);
        assert_eq!(writable_git_dir_note(&worktree, mount), None);
    }

    #[test]
    fn the_git_dir_note_says_how_it_was_mounted() {
        use darkmux_flow::payload::WorkdirGitMount as M;
        let w = Path::new("/tmp/checkout");
        assert_eq!(writable_git_dir_note(w, None), None);
        let ro = writable_git_dir_note(w, Some(M::ReadOnly)).unwrap();
        assert!(ro.contains("`.git` was mounted read-only") && ro.contains("--workdir-git-writable"), "{ro}");
        let rw = writable_git_dir_note(w, Some(M::ReadWrite)).unwrap();
        assert!(rw.contains("`.git` was mounted read-write") && rw.contains("--workdir-git-writable"), "{rw}");
        assert!(rw.contains("hooks"), "{rw}");
        for note in [&ro, &rw] {
            assert!(note.contains("nested or bare") && note.contains("subdirectory of a repository"), "{note}");
        }
        assert!(ro.contains("`git checkout -- <file>`"), "{ro}");
    }

    #[test]
    fn a_read_only_git_dir_is_mounted_over_the_workspace() {
        use darkmux_flow::payload::WorkdirGitMount as M;
        assert_eq!(read_only_git_dir(Path::new("/tmp/ws"), Some(M::ReadOnly)), Some(PathBuf::from("/tmp/ws/.git")));
        assert_eq!(read_only_git_dir(Path::new("/tmp/ws"), Some(M::ReadWrite)), None);
        assert_eq!(read_only_git_dir(Path::new("/tmp/ws"), None), None);
        let mut config = base_argv_config();
        config.workdir_git_read_only = Some(PathBuf::from("/tmp/ws/.git"));
        let argv = build_docker_run_argv(&config);
        let mounts: Vec<&String> = argv.windows(2).filter(|w| w[0] == "-v").map(|w| &w[1]).collect();
        let ws = mounts.iter().position(|m| *m == "/tmp/ws:/workspace").expect("workspace mount");
        let git = mounts
            .iter()
            .position(|m| *m == "/tmp/ws/.git:/workspace/.git:ro")
            .unwrap_or_else(|| panic!("{argv:?}"));
        assert!(ws < git, "the .git bind must come after the workspace's: {argv:?}");
        let fence = argv.iter().position(|a| a == "--").unwrap();
        assert!(argv.iter().position(|a| a == "/tmp/ws/.git:/workspace/.git:ro").unwrap() < fence);
        let plain = build_docker_run_argv(&base_argv_config());
        assert!(!plain.iter().any(|a| a.contains("/.git")), "{plain:?}");
    }

    #[test]
    fn a_failed_git_mount_record_names_the_file() {
        let none = TempDir::new().unwrap();
        let err = record_origin_git_mount(none.path(), false).unwrap_err();
        assert!(err.contains(&resume_origin_path(none.path()).display().to_string()), "{err}");
        let bad = TempDir::new().unwrap();
        std::fs::write(resume_origin_path(bad.path()), "not json").unwrap();
        let err = record_origin_git_mount(bad.path(), true).unwrap_err();
        assert!(err.contains(&resume_origin_path(bad.path()).display().to_string()), "{err}");
    }

    #[test]
    fn dispatch_start_names_the_workdir_git_mount() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        let mut opts = dispatch_preflight_probe_opts();
        let mut payload = DispatchStartPayload::default();
        stamp_workdir_git(&mut payload, &opts);
        assert_eq!(payload.workdir_git, None, "no --workdir");
        opts.workdir = Some(tmp.path().to_path_buf());
        stamp_workdir_git(&mut payload, &opts);
        assert_eq!(serde_json::to_value(&payload).unwrap()["workdir_git"], "read_only");
        opts.workdir_git_writable = true;
        stamp_workdir_git(&mut payload, &opts);
        assert_eq!(serde_json::to_value(&payload).unwrap()["workdir_git"], "read_write");
    }

    #[test]
    fn the_resume_hint_carries_the_git_opt_in_when_the_origin_had_it() {
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        write_resume_origin_meta(prior.path(), ws.path(), false, None, &ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        record_origin_git_mount(prior.path(), false).unwrap();
        let hint = resume_hint_from_origin(prior.path(), "coder");
        assert!(!parse_hint_args(&hint).iter().any(|a| a == "--workdir-git-writable"), "{hint}");
        record_origin_git_mount(prior.path(), true).unwrap();
        let hint = resume_hint_from_origin(prior.path(), "coder");
        assert!(parse_hint_args(&hint).iter().any(|a| a == "--workdir-git-writable"), "{hint}");
    }

    #[test]
    fn a_resume_never_escalates_the_git_mount() {
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        write_resume_origin_meta(prior.path(), ws.path(), false, None, &ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        check_resume_git_mount(prior.path(), false).expect("no record, read-only asked: fine");
        let err = check_resume_git_mount(prior.path(), true).unwrap_err().to_string();
        assert!(err.contains("RESUME GIT MOUNT ESCALATION"), "no record reads as read-only: {err}");
        record_origin_git_mount(prior.path(), false).unwrap();
        check_resume_git_mount(prior.path(), false).expect("read-only to read-only");
        let err = check_resume_git_mount(prior.path(), true).unwrap_err().to_string();
        assert!(err.contains("RESUME GIT MOUNT ESCALATION"), "{err}");
        record_origin_git_mount(prior.path(), true).unwrap();
        check_resume_git_mount(prior.path(), false).expect("read-write to read-only is no escalation");
        check_resume_git_mount(prior.path(), true).expect("read-write to read-write");
    }

    #[test]
    #[serial]
    fn dispatch_does_not_warn_at_the_call_site_for_a_plain_workdir() {
        let tmp = TempDir::new().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let mut opts = dispatch_preflight_probe_opts();
        opts.workdir = Some(plain);
        let captured = capture_preflight_warnings(|| {
            let _ = dispatch(opts);
        });

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert!(
            captured.is_empty(),
            "a plain directory workdir must produce no preflight warning; got {captured:?}"
        );
    }

    #[test]
    #[serial]
    fn dispatch_warns_at_the_call_site_for_the_crawl_tree_root_shape() {
        let (tmp, worktree) = real_worktree_for_test();
        let main_repo = worktree.parent().unwrap().join("main-repo");
        let tree_root = tmp.path().join("tree");
        std::fs::create_dir(&tree_root).unwrap();
        let source_tree = tree_root.join("the-source");
        run_git_for_test(
            &["worktree", "add", "-q", "--detach", source_tree.to_str().unwrap()],
            &main_repo,
        );

        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let mut opts = dispatch_preflight_probe_opts();
        opts.workdir = Some(tree_root.clone());
        let captured = capture_preflight_warnings(|| {
            let _ = dispatch(opts);
        });

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        let msg = captured.iter().find(|m| m.contains("WARNING")).unwrap_or_else(|| {
            panic!("dispatch() must warn for the crawl tree-root shape; got {captured:?}")
        });
        assert!(msg.contains(&source_tree.display().to_string()), "{msg}");
        assert!(msg.contains("git is unavailable in /workspace/the-source"), "{msg}");
    }

    #[test]
    #[serial]
    fn dispatch_appends_the_no_git_note_at_the_call_site() {
        let (_tmp, worktree) = real_worktree_for_test();
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let mut opts = dispatch_preflight_probe_opts();
        // A real built-in role, so role loading and prompt resolution succeed.
        opts.role_id = "coder".to_string();
        // A missing registry file: the dispatch bails at model resolution, after prompt assembly.
        opts.config_path = Some(
            home.path()
                .join("no-such-profiles-2294.json")
                .display()
                .to_string(),
        );
        opts.workdir = Some(worktree.clone());

        let prompts = capture_system_prompts(|| {
            let err = dispatch(opts).expect_err("no registry ⇒ model selection must fail");
            assert!(
                format!("{err:#}").contains("model selection failed"),
                "the dispatch must get as far as model resolution, and no further: {err:#}"
            );
        });

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        let assembled = prompts
            .last()
            .unwrap_or_else(|| panic!("dispatch() must assemble a system prompt; got {prompts:?}"));
        assert!(
            assembled.contains("<workspace-note>"),
            "the model-facing note must reach the assembled system prompt: {assembled}"
        );
        assert!(
            assembled.contains("Git is not available in /workspace."),
            "and it must name the container path: {assembled}"
        );
    }

    #[test]
    #[serial]
    fn dispatch_appends_no_note_at_the_call_site_for_a_plain_workdir() {
        let tmp = TempDir::new().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "coder".to_string();
        opts.config_path = Some(
            home.path()
                .join("no-such-profiles-2294.json")
                .display()
                .to_string(),
        );
        opts.workdir = Some(plain);

        let prompts = capture_system_prompts(|| {
            let _ = dispatch(opts);
        });

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        let assembled = prompts
            .last()
            .unwrap_or_else(|| panic!("dispatch() must assemble a system prompt; got {prompts:?}"));
        assert!(
            !assembled.contains("<workspace-note>"),
            "a plain directory workdir must not get the note: {assembled}"
        );
    }


    /// Rests on a missing `config_path` being a hard stop at model selection: were that a fallback, this
    /// test would go vacuous and touch the real LM Studio. Why: #2162.
    #[test]
    #[serial]
    fn dispatch_internal_resume_from_validates_before_model_selection() {
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let resume_from = TempDir::new().unwrap();
        // Canonicalized so `validate_workdir`'s symlink check passes (macOS TempDirs sit under a firmlink).
        let workdir = TempDir::new().unwrap();
        let workdir_path = workdir.path().canonicalize().unwrap();

        let run = |workdir: Option<std::path::PathBuf>| {
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = "coder".to_string(); // a real built-in role
            opts.resume_from = Some(resume_from.path().to_path_buf());
            opts.workdir = workdir;
            opts.config_path = Some(
                home.path()
                    .join("no-such-profiles-2162.json")
                    .display()
                    .to_string(),
            );
            let err = dispatch(opts).expect_err("a --resume-from with no checkpoint must refuse");
            format!("{err:#}")
        };

        let auto_tempdir_case = run(None);
        let workdir_case = run(Some(workdir_path));

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        for (case, msg) in [
            ("no --workdir (auto tempdir workspace)", &auto_tempdir_case),
            ("--workdir (operator-named workspace)", &workdir_case),
        ] {
            assert!(
                msg.contains("RESUME CHECKPOINT NOT FOUND"),
                "[{case}] the resume gate must be the thing that refuses — it never got a \
                 turn: {msg}"
            );
            assert!(
                msg.contains("darkmux dispatch --resume-from"),
                "[{case}] the refusal must come from dispatch()'s own --resume-from gate, \
                 identified by the context it wraps that call in: {msg}"
            );
            assert!(
                !msg.contains("model selection failed"),
                "[{case}] model selection must never run for a resume that was always going \
                 to be refused (this is exactly the residency-shuffle-before-refusal bug \
                 #2162 filed): {msg}"
            );
        }
    }

    #[serial_test::serial]
    #[test]
    fn both_dispatch_primitives_refuse_bad_enum_config_first() {
        use darkmux_types::config_enum::{Scope, ENUM_SETTINGS};
        let mut exercised = 0;
        for s in ENUM_SETTINGS.iter().filter(|s| s.scopes.contains(&Scope::Dispatch)) {
            let set = darkmux_types::config_access::set_enum_for_test(s, "zz-bad-dispatch");
            let errs = [
                crate::dispatch_internal::dispatch(dispatch_preflight_probe_opts()).unwrap_err(),
                crate::dispatch_internal::dispatch_local_single_shot(dispatch_preflight_probe_opts()).unwrap_err(),
            ];
            for e in errs {
                let msg = format!("{e:#}");
                assert!(msg.contains("dispatch: refusing to start: bad config"), "{}: {msg}", s.key);
                assert!(msg.contains("`zz-bad-dispatch`") && msg.contains(set.named), "{}: {msg}", s.key);
                for (t, _) in s.values {
                    assert!(msg.contains(t), "{}: `{t}` missing: {msg}", s.key);
                }
            }
            exercised += 1;
        }
        assert!(exercised >= 3, "only {exercised} Dispatch-scope settings exercised");
    }

    /// A role id no manifest declares, and `skip_preflight`, so no Docker daemon is contacted.
    fn dispatch_preflight_probe_opts() -> crate::dispatch::DispatchOpts {
        crate::dispatch::DispatchOpts {
            declared_runtimes: Default::default(),
            finding_sites: None,
            allow_utility_model: false,
            remote_origin: None,
            live_channel: true,
            brief_refs: Vec::new(),
            workspace_read_only: false,
            workdir_git_writable: false,
            record_context: None,
            resume_from: None,
            host_out: None,
            max_turns_override: None,
            timeout_override_seconds: None,
            role_id: "no-such-role-2294-preflight-probe".to_string(),
            message: "probe".to_string(),
            session: crate::test_session("n"),
            timeout_seconds: 5,
            skip_preflight: true,
            json: true,
            workdir: None,
            phase_id: None,
            machine: None,
            wait: true,
            compaction: crate::dispatch::CompactionDispatchArgs::default(),
            profile_name: None,
            config_path: None,
            force_container: false,
            max_completion_tokens: None,
            image: None,
            sandbox: None,
            model_base_url_override: None,
            step_id: None,
            system_prompt_override: None,
            lab_inputs: None,
        }
    }


    #[test]
    #[serial]
    fn dispatch_unmanaged_refuses_resume_from_before_the_http_call() {
        let (base_url, rx) =
            one_shot_http_mock(r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            format!(
                r#"{{"profiles":{{"cloud":{{"models":[
                        {{"id":"gpt-remote","n_ctx":100000,"endpoint":"mock"}}
                    ]}}}},
                    "endpoints":{{"mock":{{"url":"{base_url}"}}}},
                    "default_profile":"cloud"}}"#
            ),
        )
        .unwrap();

        let resume_from = TempDir::new().unwrap();

        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string(); // real built-in, tool-less
        opts.resume_from = Some(resume_from.path().to_path_buf());
        opts.config_path = Some(pf.to_str().unwrap().to_string());

        let err = dispatch(opts).expect_err(
            "--resume-from on a dispatch that resolves to the unmanaged-endpoint single-shot path must refuse",
        );
        let msg = format!("{err:#}");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        assert!(
            msg.contains("not supported on the unmanaged-endpoint single-shot dispatch path"),
            "must name the unmanaged-endpoint single-shot path as the reason: {msg}"
        );
        assert!(
            msg.contains(
                "darkmux never silently starts a dispatch fresh under a name that looked \
                 like a resume"
            ),
            "must carry the same promise the container-path gate states: {msg}"
        );

        // The mock's channel fires only after it read a request, so a timeout proves no HTTP call went out.
        match rx.recv_timeout(std::time::Duration::from_millis(300)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Ok(request) => panic!(
                "the remote HTTP call must never happen for a refused resume, but the mock \
                 received a request: {request}"
            ),
            Err(e) => panic!("unexpected mock channel state: {e:?}"),
        }
    }

    #[test]
    #[serial]
    fn one_call_context_follows_the_dispatch_route() {
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "cloud":{"models":[{"id":"gpt-remote","n_ctx":100000,"endpoint":"mock"}]},
                    "local":{"models":[{"id":"qwen3-1.7b","n_ctx":32768}]}},
                "endpoints":{"mock":{"url":"http://127.0.0.1:1/v1"}},
                "default_profile":"cloud"}"#,
        )
        .unwrap();
        let opts = || {
            let mut o = dispatch_preflight_probe_opts();
            o.role_id = "pr-reviewer".to_string(); // built-in, tool-less
            o.config_path = Some(pf.to_str().unwrap().to_string());
            o
        };
        let one_call = one_call_context(&opts());
        let mut forced = opts();
        forced.force_container = true;
        let forced = one_call_context(&forced);
        let mut local = opts();
        local.profile_name = Some("local".into());
        let local = one_call_context(&local);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        let ctx = one_call.unwrap().expect("a tool-less role on an unmanaged endpoint is one call");
        assert_eq!((ctx.model.as_str(), ctx.n_ctx), ("gpt-remote", Some(100_000)));
        let role_prompt = crate::loader::role_prompt("pr-reviewer").unwrap();
        assert!(ctx.system_prompt_bytes > role_prompt.len(), "the preamble is counted too: {ctx:?}");
        assert_eq!(forced.unwrap(), None, "a forced container is not one call");
        assert_eq!(local.unwrap(), None, "a managed target runs in the container");
    }

    #[test]
    #[serial]
    fn a_tensorfold_target_takes_the_request_path_and_routing_starts_nothing() {
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"tf":{"models":[{"id":"TensorFold/Qwen3.8-27B-MLX-4bit","n_ctx":32768,"endpoint":"tf"}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":8091}},
                "default_profile":"tf"}"#,
        )
        .unwrap();
        let mut o = dispatch_preflight_probe_opts();
        o.role_id = "pr-reviewer".to_string();
        o.config_path = Some(pf.to_str().unwrap().to_string());
        let routed = one_call_context(&o);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        let ctx = routed.unwrap().expect("a tool-less role on a Tensorfold endpoint is one call");
        assert_eq!(ctx.model, "TensorFold/Qwen3.8-27B-MLX-4bit");
        assert!(
            darkmux_types::engine_record::list_in(&home.path().join("run").join("engines")).0.is_empty(),
            "routing starts no server"
        );
    }

    #[test]
    #[serial]
    fn a_tensorfold_dispatch_starts_the_server_then_reuses_it() {
        let home = TempDir::new().unwrap();
        let flows = TempDir::new().unwrap();
        let bin_dir = TempDir::new().unwrap();
        let requests = bin_dir.path().join("requests.jsonl");
        let server = bin_dir.path().join("serve.py");
        std::fs::write(
            &server,
            format!(
                r#"
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
a = sys.argv[1:]
port = int(a[a.index("--port") + 1]); name = a[a.index("--name") + 1]
class H(BaseHTTPRequestHandler):
    def reply(self, doc):
        body = json.dumps(doc).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_GET(self):
        self.reply({{"object": "list", "data": [{{"id": name}}]}})
    def do_POST(self):
        req = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        open({requests:?}, "ab").write(req + b"\n")
        self.reply({{"choices": [{{"message": {{"content": "ok"}}}}], "usage": {{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}}})
    def log_message(self, *args): pass
class S(HTTPServer):
    def server_bind(self):
        import socketserver
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "localhost", self.server_address[1]
S(("127.0.0.1", port), H).serve_forever()
"#,
                requests = requests.to_string_lossy()
            ),
        )
        .unwrap();
        let fake = |version: &str| {
            let bin = bin_dir.path().join(format!("tensorfold-native-{version}"));
            std::fs::write(
                &bin,
                format!(
                    "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'tensorfold-native {version}' ;;\n  info) printf 'weights: 0.01 GiB (1024 bytes)\\nmemory floor: 0.01 GiB (weights plus a margin)\\n' ;;\n  serve) shift; exec python3 -u {} serve \"$@\" ;;\nesac\n",
                    server.display()
                ),
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            bin
        };
        let good = fake("1.2.4");
        let unverified = fake("1.3.0");
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let pm: darkmux_types::ProfileModel = {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "TensorFold/m", "n_ctx": 8192, "endpoint": "tf"}]}},
                "endpoints": {"tf": {"managed": "tensorfold", "port": port}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            reg.profiles["p"].models[0].clone()
        };
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let saved: Vec<(&str, Option<String>)> =
            ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_TENSORFOLD_BIN"].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows.path());
            std::env::set_var("DARKMUX_TENSORFOLD_BIN", &good);
        }
        let run = |name: &str| {
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = "pr-reviewer".to_string();
            opts.session = crate::mission_test_session("m-3448", &format!("tf-{name}-{}", std::process::id()));
            opts.json = false;
            let session = opts.session.wire();
            // Priced against a stand-in with room, never the host's memory.
            let roomy = std::rc::Rc::new(crate::engine_dispatch::tests::RealLeases);
            let result = crate::engine_dispatch::with_test_machine(roomy, || {
                dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "s", &Default::default(), &target, true)
            });
            (result, session)
        };
        let (first, first_session) = run("first");
        let (second, second_session) = run("second");
        unsafe { std::env::set_var("DARKMUX_TENSORFOLD_BIN", &unverified) };
        for rec in darkmux_types::engine_record::list_in(&home.path().join("run").join("engines")).0 {
            let _ = darkmux_types::child_registry::kill_pid(rec.pid, darkmux_types::child_registry::SIGKILL);
        }
        let (refused, refused_session) = run("refused");
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        let actions = |session: &str| -> Vec<serde_json::Value> {
            let mut out = Vec::new();
            for entry in std::fs::read_dir(flows.path()).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                for line in std::fs::read_to_string(&path).unwrap().lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                        if v.get("session_id").and_then(|s| s.as_str()) == Some(session) {
                            out.push(v);
                        }
                    }
                }
            }
            out
        };
        let names = |recs: &[serde_json::Value]| -> Vec<String> {
            recs.iter().filter_map(|r| r.get("action").and_then(|a| a.as_str()).map(str::to_string)).collect()
        };
        first.expect("the first dispatch succeeds against the started server");
        let first_actions = names(&actions(&first_session));
        let at = |a: &str| first_actions.iter().position(|x| x == a).unwrap_or_else(|| panic!("{a} in {first_actions:?}"));
        assert!(at("dispatch.start") < at("dispatch.model.start"), "{first_actions:?}");
        assert!(at("dispatch.model.start") < at("dispatch.model.ready"), "{first_actions:?}");
        assert!(at("dispatch.model.ready") < at("dispatch.complete"), "{first_actions:?}");
        let start = actions(&first_session).into_iter().find(|r| r["action"] == "dispatch.start").expect("dispatch.start");
        let label = darkmux_flow::unmanaged_route_label(&format!("127.0.0.1:{port}"), "TensorFold/m");
        assert_eq!(start["payload"]["endpoint"], label, "{start}");
        second.expect("the second dispatch succeeds against the same server");
        let second_actions = names(&actions(&second_session));
        assert!(second_actions.iter().all(|a| !a.starts_with("dispatch.model.")), "{second_actions:?}");
        let sent: Vec<serde_json::Value> =
            std::fs::read_to_string(&requests).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(sent.len(), 2, "one request per dispatch");
        assert!(sent.iter().all(|b| b["model"] == "darkmux:TensorFold/m"), "the darkmux: name on the wire: {sent:?}");
        let err = refused.expect_err("an unverified release refuses the dispatch");
        assert_eq!(crate::engine_dispatch::refusal_code(&err), Some("engine_unavailable"));
        let refused_recs = actions(&refused_session);
        let terminal = refused_recs.iter().find(|r| r["action"] == "dispatch.error").expect("a dispatch.error terminal");
        assert_eq!(terminal["payload"]["code"], "engine_unavailable", "{terminal}");
        assert!(names(&refused_recs).contains(&"dispatch.start".to_string()), "the refusal follows its dispatch.start");
    }

    #[test]
    #[serial]
    fn the_container_path_closes_an_engine_refusal_with_its_code() {
        let home = TempDir::new().unwrap();
        let bin_dir = TempDir::new().unwrap();
        let bin = bin_dir.path().join("tensorfold-native");
        std::fs::write(&bin, "#!/bin/sh\necho 'tensorfold-native 1.3.0'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::process::Command::new(&bin).output();
        let engine = |endpoint: serde_json::Value| -> crate::target::Target {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "TensorFold/m", "n_ctx": 8192, "endpoint": "tf"}]}},
                "endpoints": {"tf": endpoint}
            }))
            .unwrap();
            reg.materialize_endpoints();
            crate::target::target_for("p".into(), Default::default(), reg.profiles["p"].models[0].clone()).unwrap()
        };
        let tf = engine(serde_json::json!({"managed": "tensorfold", "port": 8091}));
        let hosted = engine(serde_json::json!({"url": "https://h.example/v1"}));
        let saved: Vec<(&str, Option<String>)> =
            ["DARKMUX_HOME", "DARKMUX_TENSORFOLD_BIN"].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_TENSORFOLD_BIN", &bin);
        }
        let opts = dispatch_preflight_probe_opts();
        let execution = darkmux_types::execution_id::ExecutionId::mint();
        let mut closed: Vec<darkmux_flow::FlowRecord> = Vec::new();
        let (none, refused) = {
            let mut sink = |r: darkmux_flow::FlowRecord| closed.push(r);
            let mut bookend = DispatchBookendGuard::new(
                &mut sink,
                opts.role_id.clone(),
                opts.session.clone(),
                execution.clone(),
                "TensorFold/m".into(),
                None,
                None,
            );
            bookend.open(crate::dispatch::build_dispatch_record(
                darkmux_flow::Level::Info,
                &opts.role_id,
                &opts.session,
                &execution,
                Some("TensorFold/m"),
                None,
                darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()),
            ));
            let started = std::time::Instant::now();
            let none = container_model_resident(&opts, &execution, "TensorFold/m", None, None, &mut bookend, started)
                .map(|r| r.is_none());
            let hosted = container_model_resident(&opts, &execution, "TensorFold/m", Some((&hosted, &Default::default())), None, &mut bookend, started)
                .map(|r| r.is_none());
            assert!(matches!(hosted, Ok(true)), "a hosted brain starts nothing");
            let refused = container_model_resident(&opts, &execution, "TensorFold/m", Some((&tf, &Default::default())), None, &mut bookend, started);
            (none, refused)
        };
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert!(matches!(none, Ok(true)), "no brain target starts nothing");
        let err = refused.err().expect("an unverified engine refuses");
        assert_eq!(crate::engine_dispatch::refusal_code(&err), Some("engine_unavailable"));
        let records: Vec<serde_json::Value> = closed.iter().map(|r| serde_json::to_value(r).unwrap()).collect();
        let actions: Vec<&str> = records.iter().filter_map(|r| r["action"].as_str()).collect();
        assert_eq!(actions, ["dispatch.start", "dispatch.error"], "one terminal, the refusal's: {records:?}");
        assert_eq!(records[1]["payload"]["code"], "engine_unavailable", "{}", records[1]);
        assert_eq!(records[1]["level"], "error", "{}", records[1]);
    }

    #[test]
    fn a_dispatch_whose_wait_was_stopped_ends_in_dispatch_error_with_no_code() {
        use crate::engine_dispatch::{EngineRefusal, NotResident};
        let code_of = |nr: &NotResident| match refusal_terminal(nr, 5, None, None) {
            darkmux_flow::Payload::DispatchError(p) => (p.code, p.error),
            other => panic!("not a dispatch.error: {other:?}"),
        };
        let timed_out = NotResident::Refused(EngineRefusal { code: "busy", message: "still busy".into(), waiting_on: None });
        assert_eq!(code_of(&timed_out), (Some("busy".into()), Some("still busy".into())));
        let stopped = NotResident::Stopped("stopped waiting".into());
        assert_eq!(code_of(&stopped), (None, Some("stopped waiting".into())));
        assert_eq!(crate::engine_dispatch::refusal_code(&stopped.into_error()), None);
    }

    #[test]
    fn the_container_path_sends_a_tensorfold_model_under_its_darkmux_name() {
        let pm: darkmux_types::ProfileModel = {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "TensorFold/m", "n_ctx": 8192, "endpoint": "tf"}]}},
                "endpoints": {"tf": {"managed": "tensorfold", "port": 8091}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            reg.profiles["p"].models[0].clone()
        };
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let role = crate::loader::load_roles().unwrap().into_iter().find(|r| r.id == "coder").expect("the coder role");
        let opts = dispatch_preflight_probe_opts();
        let (model, profile, _, _) = resolve_container_model(&role, &opts, Some(&target)).unwrap();
        assert_eq!((model.as_str(), profile.as_str()), ("darkmux:TensorFold/m", "p"));
    }

    #[test]
    #[serial]
    fn a_flint_target_takes_the_request_path_and_routing_starts_nothing() {
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"fl":{"models":[{"id":"flint-int4","n_ctx":32768,"endpoint":"fl"}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092}},
                "default_profile":"fl"}"#,
        )
        .unwrap();
        let mut o = dispatch_preflight_probe_opts();
        o.role_id = "pr-reviewer".to_string();
        o.config_path = Some(pf.to_str().unwrap().to_string());
        let routed = one_call_context(&o);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        let ctx = routed.unwrap().expect("a tool-less role on a Flint endpoint is one call");
        assert_eq!(ctx.model, "flint-int4");
        assert!(
            darkmux_types::engine_record::list_in(&home.path().join("run").join("engines")).0.is_empty(),
            "routing starts no server"
        );
    }

    #[test]
    #[serial]
    fn a_flint_dispatch_starts_recs_server_then_reuses_it_and_refuses_recs_own() {
        let home = TempDir::new().unwrap();
        let flows = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let rec = crate::engine_dispatch::tests::fake_rec(root.path(), "0.1.0");
        let requests = root.path().join("requests.jsonl");
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let pm: darkmux_types::ProfileModel = {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "flint-int4", "n_ctx": 8192, "endpoint": "fl"}]}},
                "endpoints": {"fl": {"managed": "flint", "port": port}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            reg.profiles["p"].models[0].clone()
        };
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_FLINT_BIN", "XDG_DATA_HOME"];
        let saved: Vec<(&str, Option<String>)> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows.path());
            std::env::set_var("DARKMUX_FLINT_BIN", root.path().join("rec"));
            std::env::set_var("XDG_DATA_HOME", root.path().join("share"));
        }
        let _ = rec;
        /// Kills every server the dispatch started when the test ends, pass or fail.
        struct Reap(std::path::PathBuf);
        impl Drop for Reap {
            fn drop(&mut self) {
                for rec in darkmux_types::engine_record::list_in(&self.0).0 {
                    use darkmux_types::child_registry::{kill_group, kill_pid, SIGKILL};
                    let _ = kill_group(rec.pid, SIGKILL).or_else(|_| kill_pid(rec.pid, SIGKILL));
                }
            }
        }
        let _reap = Reap(home.path().join("run").join("engines"));
        let run = |name: &str| {
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = "pr-reviewer".to_string();
            opts.session = crate::mission_test_session("m-3453", &format!("fl-{name}-{}", std::process::id()));
            opts.json = false;
            let session = opts.session.wire();
            // Priced against a stand-in with room, never the host's memory.
            let roomy = std::rc::Rc::new(crate::engine_dispatch::tests::RealLeases);
            let result = crate::engine_dispatch::with_test_machine(roomy, || {
                dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "s", &Default::default(), &target, true)
            });
            (result, session)
        };
        let (first, first_session) = run("first");
        let (second, second_session) = run("second");
        std::fs::write(root.path().join("status.json"), r#"{"ready":true,"endpoint":"http://127.0.0.1:11500/v1"}"#).unwrap();
        let (refused, refused_session) = run("refused");
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        let actions = |session: &str| -> Vec<serde_json::Value> {
            let mut out = Vec::new();
            for entry in std::fs::read_dir(flows.path()).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                for line in std::fs::read_to_string(&path).unwrap().lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                        if v.get("session_id").and_then(|s| s.as_str()) == Some(session) {
                            out.push(v);
                        }
                    }
                }
            }
            out
        };
        let names = |recs: &[serde_json::Value]| -> Vec<String> {
            recs.iter().filter_map(|r| r.get("action").and_then(|a| a.as_str()).map(str::to_string)).collect()
        };
        first.expect("the first dispatch succeeds against the started server");
        let first_actions = names(&actions(&first_session));
        let at = |a: &str| first_actions.iter().position(|x| x == a).unwrap_or_else(|| panic!("{a} in {first_actions:?}"));
        assert!(at("dispatch.start") < at("dispatch.model.start"), "{first_actions:?}");
        assert!(at("dispatch.model.ready") < at("dispatch.complete"), "{first_actions:?}");
        second.expect("the second dispatch succeeds against the same server");
        assert!(names(&actions(&second_session)).iter().all(|a| !a.starts_with("dispatch.model.")));
        let sent: Vec<serde_json::Value> =
            std::fs::read_to_string(&requests).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(sent.len(), 2, "one request per dispatch");
        assert!(sent.iter().all(|b| b["model"] == "flint"), "`flint` on the wire: {sent:?}");
        let err = refused.expect_err("rec's own server refuses the dispatch");
        assert_eq!(crate::engine_dispatch::refusal_code(&err), Some("engine_in_use"));
        let terminal = actions(&refused_session).into_iter().find(|r| r["action"] == "dispatch.error").expect("a dispatch.error");
        assert_eq!(terminal["payload"]["code"], "engine_in_use", "{terminal}");
    }

    #[test]
    #[serial]
    fn a_flint_dispatch_goes_to_recs_own_server_when_it_serves_the_model() {
        let home = TempDir::new().unwrap();
        let flows = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let _rec = crate::engine_dispatch::tests::fake_rec(root.path(), "0.1.0");
        let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (ours, recs) = (free(), free());
        let own_requests = root.path().join("own-requests.jsonl");
        let py = crate::engine_dispatch::tests::stable_script("rec_mlx.py", crate::engine_dispatch::tests::REC_MLX_PY);
        let own = std::process::Command::new("python3")
            .arg("-u")
            .arg(&py)
            .arg(&own_requests)
            .args(["serve", "flint", "--port", &recs.to_string()])
            .spawn()
            .unwrap();
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let own_guard = Kill(own);
        let up = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(25));
            std::net::TcpStream::connect(("127.0.0.1", recs)).is_ok()
        });
        assert!(up, "rec's own server listens");
        std::fs::write(
            root.path().join("status.json"),
            format!(r#"{{"ready":true,"endpoint":"http://127.0.0.1:{recs}/v1","revision":"flint-int4","context":8192}}"#),
        )
        .unwrap();
        let pm: darkmux_types::ProfileModel = {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "flint-int4", "n_ctx": 8192, "endpoint": "fl"}]}},
                "endpoints": {"fl": {"managed": "flint", "port": ours}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            reg.profiles["p"].models[0].clone()
        };
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_FLINT_BIN", "XDG_DATA_HOME"];
        let saved: Vec<(&str, Option<String>)> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows.path());
            std::env::set_var("DARKMUX_FLINT_BIN", root.path().join("rec"));
            std::env::set_var("XDG_DATA_HOME", root.path().join("share"));
        }
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::mission_test_session("m-3574", &format!("fl-recs-{}", std::process::id()));
        opts.json = false;
        let session = opts.session.wire();
        let roomy = std::rc::Rc::new(crate::engine_dispatch::tests::RealLeases);
        let result = crate::engine_dispatch::with_test_machine(roomy, || {
            dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "s", &Default::default(), &target, true)
        });
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        drop(own_guard);
        result.expect("the dispatch succeeds against rec's own server");
        let sent: Vec<serde_json::Value> =
            std::fs::read_to_string(&own_requests).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(sent.len(), 1, "one request, to rec's server");
        assert_eq!(sent[0]["model"], "flint", "{sent:?}");
        let auth = std::fs::read_to_string(own_requests.with_extension("jsonl.auth")).unwrap();
        assert_eq!(auth.trim(), "Bearer placeholder-key-for-tests", "rec's key, as a bearer");
        assert!(darkmux_types::engine_record::list_in(&home.path().join("run").join("engines")).0.is_empty(), "darkmux started nothing");
        let mut records = String::new();
        for entry in std::fs::read_dir(flows.path()).unwrap() {
            records.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default());
        }
        let mine: Vec<serde_json::Value> = records
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["session_id"].as_str() == Some(session.as_str()))
            .collect();
        let actions: Vec<&str> = mine.iter().filter_map(|r| r["action"].as_str()).collect();
        assert!(actions.contains(&"dispatch.complete"), "{actions:?}");
        assert!(!actions.iter().any(|a| a.starts_with("dispatch.model.")), "{actions:?}");
        assert!(!records.contains("placeholder-key-for-tests"), "the key is in no flow record");
        for action in ["dispatch.start", "dispatch.complete"] {
            let record = mine.iter().find(|r| r["action"] == action).unwrap_or_else(|| panic!("{action}"));
            let endpoint = record["payload"]["endpoint"].as_str().unwrap_or_default();
            assert!(endpoint.contains(&format!("127.0.0.1:{recs}")), "{action}: {endpoint}");
            assert!(!endpoint.contains(&format!(":{ours}")), "{action}: {endpoint}");
        }
    }

    #[test]
    #[serial]
    fn the_container_path_routes_its_brain_and_credential_to_recs_own_server() {
        let root = TempDir::new().unwrap();
        let _rec = crate::engine_dispatch::tests::fake_rec(root.path(), "0.1.0");
        let target_on = |port: u16| {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "flint-int4", "n_ctx": 8192, "endpoint": "fl"}]}},
                "endpoints": {"fl": {"managed": "flint", "port": port}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            let pm = reg.profiles["p"].models[0].clone();
            crate::target::target_for("p".into(), Default::default(), pm).unwrap()
        };
        let keys = ["DARKMUX_FLINT_BIN", "XDG_DATA_HOME", "DARKMUX_HOME"];
        let saved: Vec<(&str, Option<String>)> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_FLINT_BIN", root.path().join("rec"));
            std::env::set_var("XDG_DATA_HOME", root.path().join("share"));
            std::env::set_var("DARKMUX_HOME", root.path().join("home"));
        }
        let route = |port: u16| {
            let brain = ContainerBrain { agentic_pm: Some(target_on(port)), managed_pm: None };
            container_brain_route(&dispatch_preflight_probe_opts(), brain).unwrap()
        };
        let (mine, mine_own, mine_auth) = route(8092);
        std::fs::write(
            root.path().join("status.json"),
            r#"{"ready":true,"endpoint":"http://127.0.0.1:11500/v1","revision":"flint-int4","context":8192}"#,
        )
        .unwrap();
        let (theirs, own, auth) = route(8092);
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert!(matches!(own, crate::engine_dispatch::OwnRoute::Reuse(_)), "{own:?}");
        let brain = theirs.agentic_pm.as_ref().unwrap();
        let (chat_url, _) = agentic_brain_flags(Some(brain), darkmux_sandbox::BackendKind::Docker);
        assert!(chat_url.as_deref().is_some_and(|u| u.contains(":11500/v1/chat/completions")), "{chat_url:?}");
        assert!(brain.route_label().unwrap().contains("127.0.0.1:11500"), "{:?}", brain.route_label());
        assert_eq!(auth, Some(("Authorization".to_string(), "Bearer placeholder-key-for-tests".to_string())), "rec's key is handed on");
        assert!(matches!(mine_own, crate::engine_dispatch::OwnRoute::Free), "{mine_own:?}");
        let (chat_url, _) = agentic_brain_flags(mine.agentic_pm.as_ref(), darkmux_sandbox::BackendKind::Docker);
        assert!(chat_url.as_deref().is_some_and(|u| u.contains(":8092/v1/chat/completions")), "{chat_url:?}");
        assert_eq!(mine_auth, None, "darkmux's own server takes no key");
    }

    #[test]
    fn the_container_path_sends_a_flint_model_as_flint() {
        let pm: darkmux_types::ProfileModel = {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "flint-int4", "n_ctx": 8192, "endpoint": "fl"}]}},
                "endpoints": {"fl": {"managed": "flint", "port": 8092}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            reg.profiles["p"].models[0].clone()
        };
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let role = crate::loader::load_roles().unwrap().into_iter().find(|r| r.id == "coder").expect("the coder role");
        let (model, profile, _, _) = resolve_container_model(&role, &dispatch_preflight_probe_opts(), Some(&target)).unwrap();
        assert_eq!((model.as_str(), profile.as_str()), ("flint", "p"));
    }

    #[test]
    fn the_container_path_starts_the_engine_server_before_the_container() {
        let src = include_str!("dispatch_internal.rs");
        let body_of = |name: &str| {
            let start = src.find(&format!("fn {name}(")).unwrap_or_else(|| panic!("{name} exists"));
            let body = &src[start..];
            &body[..body.find("\nfn ").unwrap_or(body.len())]
        };
        let run = body_of("run_container");
        let resident = run.find("container_model_resident(").expect("run_container makes the model resident");
        let launch = run.find("launch_container(").expect("run_container launches the container");
        assert!(resident < launch, "the server is made resident before the container starts");
        assert!(body_of("container_model_resident").contains("engine_resident("), "through the engine's own start");
    }


    #[test]
    #[serial]
    fn dispatch_unmanaged_stamps_mission_id_resolved_from_phase_on_every_record() {
        let (base_url, _rx) = one_shot_http_mock(
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
        );

        let crew_dir = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();

        const MISSION_ID: &str = "mock-mission-1645-remote";
        const PHASE_ID: &str = "mock-phase-1645-remote";
        let phases_dir = crew_dir.path().join("missions").join(MISSION_ID).join("phases");
        std::fs::create_dir_all(&phases_dir).unwrap();
        std::fs::write(
            phases_dir.join(format!("{PHASE_ID}.json")),
            format!(
                r#"{{"id":"{PHASE_ID}","mission_id":"{MISSION_ID}","description":"d","status":"planned","depends_on":[],"created_ts":0}}"#
            ),
        )
        .unwrap();

        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", crew_dir.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }

        let session = crate::mission_test_session(
            MISSION_ID,
            &format!("mock-dispatch-remote-mission-proof-{}", std::process::id()),
        );
        let session_id = session.wire();
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = session.clone();
        opts.phase_id = Some(PHASE_ID.to_string());
        opts.json = false;

        let pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", Some(100000), serde_json::json!({"url": base_url}));

        let result = dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap(), true);

        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        result.expect("dispatch_unmanaged must succeed against the mock server");

        let mut records = Vec::new();
        for entry in std::fs::read_dir(flows_dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let contents = std::fs::read_to_string(&path).unwrap();
            for line in contents.lines() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    if v.get("session_id").and_then(|s| s.as_str()) == Some(session_id.as_str()) {
                        records.push(v);
                    }
                }
            }
        }
        assert!(!records.is_empty(), "dispatch_unmanaged must have written flow records for this session");
        for rec in &records {
            assert_eq!(
                rec.get("mission_id").and_then(|v| v.as_str()),
                Some(MISSION_ID),
                "every dispatch_unmanaged record must carry its session's mission, got: {rec:?}"
            );
        }
        let actions: Vec<&str> = records.iter().filter_map(|r| r["action"].as_str()).collect();
        assert!(actions.contains(&"dispatch.start"), "must have emitted dispatch start: {actions:?}");
        assert!(actions.contains(&"dispatch.complete"), "must have emitted dispatch complete: {actions:?}");
    }

    fn with_redis_url<T>(url: &str, f: impl FnOnce() -> T) -> T {
        let prev = std::env::var("DARKMUX_REDIS_URL").ok();
        unsafe { std::env::set_var("DARKMUX_REDIS_URL", url) };
        let out = f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        out
    }

    fn healthy_and_refused_hubs() -> [(String, bool); 2] {
        let (port, _log) = darkmux_flow::spawn_acking_redis_peer();
        [
            (format!("redis://127.0.0.1:{port}"), true),
            (format!("redis://127.0.0.1:{}", darkmux_flow::refused_redis_port()), false),
        ]
    }

    #[test]
    #[serial]
    fn dispatch_unmanaged_promises_its_beat_exactly_when_the_first_beat_landed() {
        for (url, landed) in healthy_and_refused_hubs() {
            let (base_url, _rx) = one_shot_http_mock(
                r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
            );
            let home = TempDir::new().unwrap();
            let flows_dir = TempDir::new().unwrap();
            let prev_home = std::env::var("DARKMUX_HOME").ok();
            let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
            unsafe {
                std::env::set_var("DARKMUX_HOME", home.path());
                std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            }
            let session = crate::test_session(&format!("beats-3125-hosted-{landed}"));
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = "pr-reviewer".to_string();
            opts.session = session.clone();
            opts.json = false;
            let pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", Some(100000), serde_json::json!({"url": base_url}));
            let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
            let result = with_redis_url(&url, || {
                dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &target, true)
            });
            unsafe {
                match prev_home {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
                match prev_flows {
                    Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                    None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
                }
            }
            result.expect("dispatch_unmanaged must succeed against the mock server");
            let start = start_payload_on_disk(flows_dir.path(), &session.wire());
            assert_eq!(start.get("beats").and_then(|b| b.as_bool()), landed.then_some(true), "hub {url}: {start}");
        }
    }

    fn start_payload_on_disk(flows_dir: &std::path::Path, session_id: &str) -> serde_json::Value {
        for entry in std::fs::read_dir(flows_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                if v["session_id"] == session_id && v["action"] == "dispatch.start" {
                    return v.get("payload").cloned().unwrap_or_else(|| serde_json::json!({}));
                }
            }
        }
        panic!("no dispatch.start for {session_id} under {}", flows_dir.display());
    }

    #[test]
    #[serial]
    fn the_container_start_promises_its_beat_exactly_when_the_first_beat_landed() {
        for (url, landed) in healthy_and_refused_hubs() {
            let session = crate::test_session(&format!("beats-3125-container-{landed}"));
            let emitter = with_redis_url(&url, || darkmux_flow::session_presence::spawn_session_emitter(&session, None, None));
            let payload = container_start_payload(
                DispatchStartPayload::default(),
                Some("azure:host/gpt"),
                Some(std::path::Path::new("/prior/out")),
                emitter.as_ref(),
                &None,
            );
            let darkmux_flow::Payload::DispatchStart(p) = payload else { panic!("a dispatch.start payload") };
            assert_eq!(p.beats, landed, "hub {url}");
            assert_eq!(p.endpoint.as_deref(), Some("azure:host/gpt"));
            assert_eq!(p.resumed_from.as_deref(), Some("/prior/out"));
            if let Some(e) = emitter {
                e.stop();
            }
        }
    }

    #[test]
    #[serial]
    fn dispatch_unmanaged_scopes_a_config_derived_session_id_by_mission_so_two_missions_diverge() {
        let crew_dir = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();

        for (mission_id, phase_id) in [("mission-a-1645", "p1-a-1645"), ("mission-b-1645", "p1-b-1645")] {
            let phases_dir = crew_dir.path().join("missions").join(mission_id).join("phases");
            std::fs::create_dir_all(&phases_dir).unwrap();
            std::fs::write(
                phases_dir.join(format!("{phase_id}.json")),
                format!(
                    r#"{{"id":"{phase_id}","mission_id":"{mission_id}","description":"d","status":"planned","depends_on":[],"created_ts":0}}"#
                ),
            )
            .unwrap();
        }

        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", crew_dir.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }

        // The default `dispatch_opts_for` hands an unconfigured step, identical whichever mission launches it.

        let mut seen_session_ids = std::collections::HashSet::new();
        for (mission_id, phase_id) in [("mission-a-1645", "p1-a-1645"), ("mission-b-1645", "p1-b-1645")] {
            let (base_url, _rx) = one_shot_http_mock(
                r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
            );
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = "pr-reviewer".to_string();
            let step_session = darkmux_types::session_id::SessionId::step(
                darkmux_types::session_id::RunId::mission(mission_id).unwrap(),
                "s1-1645",
            );
            opts.session = step_session.clone();
            opts.phase_id = Some(phase_id.to_string());
            opts.json = false;
            let pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", Some(100000), serde_json::json!({"url": base_url}));
            let result =
                dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap(), true).expect("dispatch_unmanaged must succeed");
            assert_eq!(result.session_id, step_session, "dispatch_unmanaged runs under its caller's session");
            seen_session_ids.insert(result.session_id);
        }

        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        assert_eq!(
            seen_session_ids.len(),
            2,
            "two missions launching the identical config-derived session_id default must diverge \
             once scoped to their own mission — without scope_to_run both dispatches would collide \
             on the SAME session_id while now carrying DIFFERENT mission_ids"
        );
    }

    #[test]
    #[serial]
    fn the_one_call_envelope_carries_the_finish_reason() {
        let crew_dir = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", crew_dir.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let mut seen = Vec::new();
        for reply in [
            r#"{"choices":[{"message":{"content":"{\"a\":"},"finish_reason":"length"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
        ] {
            let (base_url, _rx) = one_shot_http_mock(reply);
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = "pr-reviewer".to_string();
            opts.json = true;
            let pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", Some(100000), serde_json::json!({"url": base_url}));
            let result = dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &crate::target::target_for("p".into(), Default::default(), pm).unwrap(), true)
                .expect("dispatch_unmanaged must succeed");
            let envelope: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
            seen.push(envelope["metrics"].get("finish_reason").cloned());
        }
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        assert_eq!(seen, vec![Some(serde_json::json!("length")), None]);
    }

    fn classified_hosted_error(status: Option<u16>, body: &str) -> anyhow::Error {
        match classify_hosted_response(status, body.as_bytes()) {
            Err(HostedCallError::Other(e)) => e,
            Err(retried) => exhausted_hosted_error(Some(retried), 4),
            Ok(_) => panic!("{status:?} {body} must be an error"),
        }
    }

    const OPENAI_500: &str = r#"{"error":{"message":"The server had an error","type":"server_error","param":null,"code":null}}"#;
    const AZURE_500: &str = r#"{"error":{"code":"InternalServerError","message":"Internal server error"}}"#;
    const HTML_404: &str = "<html><body><h1>404 Not Found</h1></body></html>";
    const HTML_502: &str = "<html><body><h1>502 Bad Gateway</h1></body></html>";

    /// (#2925) Keyed on the HTTP status curl reports, never the body's `error.code`, which providers disagree on.
    #[test]
    fn call_may_have_spent_charges_only_calls_the_endpoint_may_have_processed() {
        for exit in [28, 52, 56, 55, 18] {
            let e = failure(curl_failure_kind(exit), describe_curl_failure("u", exit, ""));
            assert!(call_may_have_spent(&e), "curl exit {exit} came after the request went out");
        }
        for (status, body, what) in [
            (500, OPENAI_500, "an OpenAI 500 (code null)"),
            (500, AZURE_500, "an Azure 500 (code a string)"),
            (502, HTML_502, "an HTML 502"),
            (500, "", "an empty 500"),
            (504, r#"{"error":{"code":401,"message":"body says 401"}}"#, "a 504 whose body claims 401"),
        ] {
            assert!(call_may_have_spent(&classified_hosted_error(Some(status), body)), "{what}");
        }
        for exit in [6, 7, 35, 60, 3] {
            let e = failure(curl_failure_kind(exit), describe_curl_failure("u", exit, ""));
            assert!(!call_may_have_spent(&e), "curl exit {exit} failed before the request went out");
        }
        for (status, body, what) in [
            (404, HTML_404, "an HTML 404"),
            (400, OPENAI_500, "a 400 whose body looks like a 500"),
            (401, r#"{"error":{"code":500,"message":"body says 500"}}"#, "a 401 whose body claims 500"),
            (403, "", "an empty 403"),
            (429, r#"{"error":{"code":429,"message":"slow down"}}"#, "a 429"),
            (429, HTML_404, "an HTML 429"),
            (503, r#"{"error":{"code":503,"message":"overloaded"}}"#, "a 503 (shed load)"),
            (503, HTML_502, "an HTML 503"),
        ] {
            assert!(!call_may_have_spent(&classified_hosted_error(Some(status), body)), "{what}");
        }
        assert!(!call_may_have_spent(&classified_hosted_error(None, r#"{"error":{"code":503,"message":"overloaded"}}"#)), "body 503");
        assert!(!call_may_have_spent(&classified_hosted_error(None, r#"{"error":{"code":429,"message":"slow"}}"#)), "body 429");
        assert!(!call_may_have_spent(&classified_hosted_error(None, r#"{"error":{"code":401,"message":"no"}}"#)), "body 401");
        assert!(call_may_have_spent(&classified_hosted_error(None, r#"{"error":{"code":500,"message":"boom"}}"#)), "body 500");
        assert!(call_may_have_spent(&classified_hosted_error(None, "<html>garbled</html>")), "an unreadable reply with no status");
        assert!(!call_may_have_spent(&anyhow!("an error from nowhere near the hosted call")), "unclassed");
        assert!(!call_may_have_spent(&failure(HostedFailure::NotSent, "x").context("wrapped")), "context keeps the class");
        assert!(call_may_have_spent(&failure(HostedFailure::Unanswered, "x").context("wrapped")), "context keeps the class");
    }

    #[test]
    fn exhausted_retries_name_their_own_cause() {
        let shed = classified_hosted_error(Some(503), r#"{"error":{"message":"overloaded"}}"#);
        let limited = classified_hosted_error(Some(429), r#"{"error":{"message":"slow down"}}"#);
        assert!(shed.to_string().contains("unavailable (503") && !shed.to_string().contains("429"), "{shed}");
        assert!(shed.to_string().contains("overloaded"), "{shed}");
        assert!(limited.to_string().contains("rate-limited (429)") && limited.to_string().contains("slow down"), "{limited}");
        let kind = |e: &anyhow::Error| e.chain().find_map(|c| c.downcast_ref::<HostedFailureError>()).map(|f| f.kind);
        assert_eq!((kind(&shed), kind(&limited)), (Some(HostedFailure::Shed), Some(HostedFailure::RateLimited)));
    }

    #[test]
    fn unanswered_hosted_spend_is_conservative_or_zero() {
        let body = serde_json::json!({"messages": [{"role": "user", "content": "hello"}]});
        let charged = unanswered_hosted_spend(&failure(HostedFailure::Unanswered, "x"), 4096, &body);
        assert_eq!(charged, crate::budget::conservative_hosted_spend(None, 4096, &body));
        assert!(charged >= 4096);
        assert_eq!(unanswered_hosted_spend(&failure(HostedFailure::Rejected, "x"), 4096, &body), 0);
        assert_eq!(unanswered_hosted_spend(&failure(HostedFailure::NotSent, "x"), 4096, &body), 0);
    }

    use crate::budget::tests::status_http_mock;

    #[test]
    #[serial]
    fn dispatch_unmanaged_charges_by_http_status_not_by_body_code() {
        for (status, body) in [
            ("500 Internal Server Error", OPENAI_500),
            ("500 Internal Server Error", AZURE_500),
            ("502 Bad Gateway", HTML_502),
            ("504 Gateway Timeout", r#"{"error":{"code":401,"message":"body says 401"}}"#),
        ] {
            let (result, charged, unreported, sources) = run_capped_hosted_dispatch(&status_http_mock(status, body));
            assert!(result.is_err());
            assert_eq!(charged, Some(unreported), "{status} {body}: the endpoint may have processed it");
            assert_eq!(sources, vec!["absent"], "{status} {body}");
        }
        for (status, body) in [
            ("404 Not Found", HTML_404),
            ("401 Unauthorized", r#"{"error":{"code":500,"message":"body says 500"}}"#),
        ] {
            let (result, charged, _, sources) = run_capped_hosted_dispatch(&status_http_mock(status, body));
            assert!(result.is_err());
            assert_eq!((charged, sources.len()), (None, 0), "{status}: rejected, not processed");
        }
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://127.0.0.1:{}/v1/chat/completions", l.local_addr().unwrap().port())
        };
        let (result, charged, _, sources) = run_capped_hosted_dispatch(&dead);
        assert!(result.is_err());
        assert_eq!((charged, sources.len()), (None, 0), "a refused connection never sent anything");
    }

    /// Takes the request and never answers; dropping the sender frees it.
    fn silent_http_mock() -> (String, std::sync::mpsc::Sender<()>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, held) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut chunk = [0u8; 4096];
            let _ = stream.read(&mut chunk);
            let _ = held.recv_timeout(Duration::from_secs(20));
        });
        (format!("http://127.0.0.1:{port}/v1/chat/completions"), release)
    }

    fn run_capped_hosted_dispatch(base_url: &str) -> (Result<DispatchResult>, Option<u64>, u64, Vec<String>) {
        let (result, charged, unreported, sources, _) = run_capped_hosted_dispatch_within(base_url, 1);
        (result, charged, unreported, sources)
    }

    fn run_capped_hosted_dispatch_within(
        base_url: &str,
        timeout_seconds: u32,
    ) -> (Result<DispatchResult>, Option<u64>, u64, Vec<String>, Vec<String>) {
        let flows_dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let session = crate::test_session("unanswered-call");
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = session.clone();
        opts.json = false;
        opts.timeout_seconds = timeout_seconds;
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "gpt-remote",
            Some(100000),
            serde_json::json!({"url": base_url, "limits": {"tokens_per_dispatch": 1}}),
        );
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let result = crate::budget::with_test_env(env.clone(), || {
            dispatch_unmanaged(&opts, &ExecutionId::mint(), "system prompt", &Default::default(), &target, true)
        });
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        let charged = env
            .record(darkmux_flow::FlowAction::BudgetWarn)
            .and_then(|r| r.payload_json()["spent"].as_u64());
        let unreported = crate::budget::conservative_hosted_spend(
            None,
            single_shot_cap(opts.max_completion_tokens, None),
            &crate::direct_stream::stream_body(
                &single_shot_body(target.dialect, "gpt-remote", "system prompt", &opts.message, opts.max_completion_tokens, None),
                crate::direct_stream::Shape::Chat,
            ),
        );
        let (mut sources, mut actions) = (Vec::new(), Vec::new());
        for entry in std::fs::read_dir(flows_dir.path()).unwrap().flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
            for line in text.lines() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                actions.push(v["action"].as_str().unwrap_or("?").to_string());
                if v["action"] == "telemetry.tokens" {
                    sources.push(v["payload"]["token_source"].as_str().unwrap_or("?").to_string());
                }
            }
        }
        (result, charged, unreported, sources, actions)
    }

    /// (#3296) Sends its headers and one event, then goes silent with the connection open; dropping the sender
    /// frees it.
    fn stalled_stream_http_mock(beats: u32, every: Duration) -> (String, std::sync::mpsc::Sender<()>) {
        use std::io::{Read, Write as IoWrite};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, held) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut chunk = [0u8; 4096];
            let _ = stream.read(&mut chunk);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: keepalive\n\n",
            );
            let _ = stream.flush();
            for _ in 0..beats {
                std::thread::sleep(every);
                let _ = stream.write_all(b": keepalive\n\n");
                let _ = stream.flush();
            }
            let _ = held.recv_timeout(Duration::from_secs(30));
        });
        (format!("http://127.0.0.1:{port}/v1/chat/completions"), release)
    }

    #[test]
    #[serial]
    fn a_stream_that_goes_silent_ends_at_the_inactivity_cutoff() {
        let _budget = darkmux_types::test_isolation::InactivityBudget::seconds(1);
        let (url, _held) = stalled_stream_http_mock(0, Duration::ZERO);
        let t0 = Instant::now();
        let (result, charged, unreported, _, actions) = run_capped_hosted_dispatch_within(&url, 30);
        let took = t0.elapsed();
        let err = format!("{:#}", result.expect_err("the silent call fails"));
        assert!(took < Duration::from_secs(15), "ended at the cutoff, not the 30 s total timeout: {took:?}");
        assert!(err.contains("no data") && err.contains("runtime.inactivity_timeout_seconds"), "{err}");
        assert_eq!(charged, Some(unreported), "charged as a call the server may have processed");
        assert!(actions.iter().any(|a| a == "dispatch.error"), "terminal dispatch.error: {actions:?}");
    }

    /// (#3296) LM Studio sends no body byte while it prefills: this holds silent for `prefill`, then streams.
    fn slow_prefill_http_mock(prefill: Duration) -> String {
        use std::io::{Read, Write as IoWrite};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut chunk = [0u8; 4096];
            let _ = stream.read(&mut chunk);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
            let _ = stream.flush();
            std::thread::sleep(prefill);
            let _ = stream.write_all(concat!(
                "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
                "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ).as_bytes());
        });
        format!("http://127.0.0.1:{port}/v1/chat/completions")
    }

    fn rate_limited_http_mock() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write as IoWrite};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&taken);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut chunk = [0u8; 8192];
                let _ = stream.read(&mut chunk);
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = r#"{"error":{"code":429,"message":"slow down"}}"#;
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        (format!("http://127.0.0.1:{port}/v1/chat/completions"), taken)
    }

    #[test]
    #[serial]
    fn a_stop_during_the_rate_limit_backoff_returns_at_once_and_sends_nothing_more() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        darkmux_types::interrupt::reset_for_test();
        let (url, taken) = rate_limited_http_mock();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(remote_chat_completion(&url, None, &serde_json::json!({"model": "m", "messages": []}), 30, None));
        });
        let first = Instant::now();
        while taken.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            assert!(first.elapsed() < Duration::from_secs(20), "the first request never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        // The 429 is answered; the call is now in its 30 s backoff.
        std::thread::sleep(Duration::from_millis(200));
        let stopped = Instant::now();
        darkmux_types::interrupt::raise_for_test();
        let outcome = result.recv_timeout(Duration::from_secs(3));
        let waited = stopped.elapsed();
        // Room for a request the call would wrongly send after waking.
        std::thread::sleep(Duration::from_millis(300));
        darkmux_types::interrupt::reset_for_test();
        let err = outcome.expect("the call must return within seconds of the stop, not after its backoff").unwrap_err();
        assert!(waited < Duration::from_millis(1500), "returned {waited:?} after the stop");
        assert!(err.to_string().contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{err:#}");
        assert!(!call_may_have_spent(&err), "a request never sent is never charged: {err:#}");
        assert_eq!(taken.load(std::sync::atomic::Ordering::SeqCst), 1, "no request after the stop");
    }

    #[test]
    #[serial]
    fn a_silent_prefill_before_the_first_byte_is_not_cut() {
        let _budget = darkmux_types::test_isolation::InactivityBudget::seconds(1);
        let url = slow_prefill_http_mock(Duration::from_millis(1800));
        let req = crate::direct_stream::stream_body(&serde_json::json!({"model": "m", "messages": []}), crate::direct_stream::Shape::Chat);
        let mut on = |_: &crate::direct_stream::SseProgress| {};
        let reply = remote_chat_completion(&url, None, &req, 30, Some(&mut on)).expect("a slow prefill keeps its reply");
        assert_eq!(crate::single_shot::extract_reply(&reply).content, "Hello");
    }

    #[test]
    #[serial]
    fn a_stream_sending_keepalives_outlives_the_inactivity_cutoff() {
        let _budget = darkmux_types::test_isolation::InactivityBudget::seconds(1);
        let (url, held) = stalled_stream_http_mock(6, Duration::from_millis(400));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2600));
            drop(held);
        });
        let (result, _, _, _, _) = run_capped_hosted_dispatch_within(&url, 30);
        let err = format!("{:#}", result.expect_err("a stream the server cut off fails"));
        assert!(!err.contains("runtime.inactivity_timeout_seconds"), "kept alive past 1 s: {err}");
    }

    #[test]
    #[serial]
    fn a_zero_inactivity_budget_never_cuts_a_silent_stream() {
        let _budget = darkmux_types::test_isolation::InactivityBudget::seconds(0);
        let (url, held) = stalled_stream_http_mock(0, Duration::ZERO);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            drop(held);
        });
        let (result, _, _, _, _) = run_capped_hosted_dispatch_within(&url, 30);
        let err = format!("{:#}", result.expect_err("a stream the server cut off fails"));
        assert!(!err.contains("runtime.inactivity_timeout_seconds"), "no cutoff at 0: {err}");
    }

    #[test]
    #[serial]
    fn a_timed_out_hosted_call_is_charged_once() {
        let (url, _held) = silent_http_mock();
        let (result, charged, unreported, sources) = run_capped_hosted_dispatch(&url);
        assert!(result.is_err(), "the unanswered call fails");
        assert_eq!(charged, Some(unreported), "charged like a reply that reported no usage");
        assert_eq!(sources, vec!["absent"], "one usage record, marked absent");
    }

    #[test]
    #[serial]
    fn an_unanswered_call_settles_the_dispatch_cap_exactly_once() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "gpt-remote",
            Some(100000),
            serde_json::json!({"url": "http://127.0.0.1:1", "limits": {"tokens_per_dispatch": 1000000}}),
        );
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let body = single_shot_body(target.dialect, "gpt-remote", "system prompt", &opts.message, opts.max_completion_tokens, None);
        let bucket = Mutex::new(crate::dispatch_budget::DispatchBudget::for_endpoint(&target.endpoint).unwrap());
        let execution = ExecutionId::mint();
        let caller = crate::budget::BudgetCaller {
            role_id: Some(&opts.role_id),
            session: &opts.session,
            execution: &execution,
            model: Some("gpt-remote"),
            phase_id: None,
            profiles_file: None,
        };
        charge_unanswered_hosted_call(&opts, &execution, &target, "label", &body, &bucket, &caller);
        let expected = crate::budget::conservative_hosted_spend(None, single_shot_cap(opts.max_completion_tokens, None), &body);
        assert_eq!(bucket.lock().unwrap().settled(), expected);
        assert!(expected >= u64::from(single_shot_cap(opts.max_completion_tokens, None)), "at least the granted cap");
    }

    #[test]
    #[serial]
    fn a_completed_hosted_call_still_charges_exactly_once() {
        let (url, _rx) = one_shot_http_mock(
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#,
        );
        let (result, charged, _, sources) = run_capped_hosted_dispatch(&url);
        result.expect("the answered call succeeds");
        assert_eq!(charged, Some(7), "charged by the reported total");
        assert_eq!(sources, vec!["provider"], "one usage record");
    }


    #[test]
    #[serial]
    fn dispatch_local_single_shot_refuses_resume_from_before_the_http_call() {
        let (base_url, rx) =
            one_shot_http_mock(r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let tmp = TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            format!(
                r#"{{"profiles":{{"cloud":{{"models":[
                        {{"id":"gpt-remote","n_ctx":100000,"endpoint":"mock"}}
                    ]}}}},
                    "endpoints":{{"mock":{{"url":"{base_url}"}}}},
                    "default_profile":"cloud"}}"#
            ),
        )
        .unwrap();

        let resume_from = TempDir::new().unwrap();

        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string(); // real built-in, tool-less
        opts.resume_from = Some(resume_from.path().to_path_buf());
        opts.config_path = Some(pf.to_str().unwrap().to_string());

        let err = dispatch_local_single_shot(opts).expect_err(
            "--resume-from on dispatch_local_single_shot resolving to the remote path must refuse",
        );
        let msg = format!("{err:#}");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        assert!(
            msg.contains("not supported on the unmanaged-endpoint single-shot dispatch path"),
            "must name the unmanaged-endpoint single-shot path as the reason: {msg}"
        );
        assert!(
            msg.contains(
                "darkmux never silently starts a dispatch fresh under a name that looked \
                 like a resume"
            ),
            "must carry the same promise the other guard states: {msg}"
        );

        match rx.recv_timeout(std::time::Duration::from_millis(300)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Ok(request) => panic!(
                "the remote HTTP call must never happen for a refused resume, but the mock \
                 received a request: {request}"
            ),
            Err(e) => panic!("unexpected mock channel state: {e:?}"),
        }
    }

    /// (#2580, #2614) Sound because `dispatch_unmanaged` is private and this file declares no other module; blind to
    /// calls through an alias or an unnamed helper, and an `impl` or macro body fails loudly.
    #[test]
    fn every_dispatch_unmanaged_call_site_is_guarded_against_resume_from() {
        const DEFINITION_MARKER: &str = "fn dispatch_unmanaged(";

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dispatch_internal.rs");
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {} for resume_from conformance: {e}", path.display()));

        let functions = top_level_function_spans(&src);
        assert!(
            functions.len() > 10,
            "sanity: found only {} top-level fns in dispatch_internal.rs — the \
             extractor is almost certainly broken, not this file suddenly tiny",
            functions.len()
        );

        // `fn dispatch_unmanaged(` is a substring of `pub fn dispatch_unmanaged(`, so the line's prefix is checked.
        assert_eq!(
            src.matches(DEFINITION_MARKER).count(),
            1,
            "expected exactly one `{DEFINITION_MARKER}` declaration — found {}",
            src.matches(DEFINITION_MARKER).count()
        );
        let def_at = src.find(DEFINITION_MARKER).expect("checked above: exactly one occurrence");
        let line_prefix = src[..def_at].rsplit('\n').next().unwrap_or("");
        assert_eq!(
            line_prefix,
            "",
            "`dispatch_unmanaged` must stay module-PRIVATE for this whole scan's premise to hold \
             (see this test's own doc comment): found `{line_prefix}fn dispatch_unmanaged(`, \
             which reads as a widened visibility (`pub fn` / `pub(crate) fn`). Reviewer-proven \
             (#2580 round 2): flipping `fn` to `pub fn` here compiled and passed the pre-pin \
             version of this test green. If `dispatch_unmanaged` genuinely needs wider visibility, \
             this scan's premise is gone and it needs a real redesign, not a bigger pin."
        );

        // (#2580) A private item is visible to every descendant module, so no other module may be declared here.
        let mod_decls = top_level_mod_declarations(&src);
        assert_eq!(
            mod_decls,
            vec!["mod tests;".to_string()],
            "this scan's premise requires this file to declare NO descendant module other than \
             its own `#[cfg(test)] mod tests`: found: {mod_decls:?}. A new `mod` here is a \
             place a call to `dispatch_unmanaged(` could live that this scan cannot see; if one is \
             genuinely needed, this test must grow to also scan that module's file."
        );

        let call_offsets = find_dispatch_unmanaged_calls(&src);
        assert!(
            !call_offsets.is_empty(),
            "found zero calls to `dispatch_unmanaged(`: either the extractor regressed or the \
             function was deleted; either way this test's premise no longer holds"
        );

        for call_at in call_offsets {
            let (fn_name, fn_start, fn_end) = functions
                .iter()
                .find(|(_, start, end)| *start <= call_at && call_at < *end)
                .unwrap_or_else(|| {
                    panic!(
                        "a `dispatch_unmanaged(` call at byte offset {call_at} is not inside any \
                         top-level (column-0 `fn`/`pub fn`) function this scan indexes. This is \
                         not necessarily a broken extractor: the two shapes this scan cannot map \
                         to an enclosing function are a call inside an `impl` block METHOD \
                         (nested, not column-0) and a call inside a MACRO body. If the call is \
                         one of those, extend `top_level_function_spans` to index that shape \
                         before this test can vouch for it; if it really is inside a plain \
                         top-level fn, the extractor regressed."
                    )
                });
            let body = &src[*fn_start..*fn_end];
            let call_at_in_body = call_at - fn_start;

            assert!(
                resume_from_guard_precedes(body, call_at_in_body, &src),
                "`{fn_name}` calls `dispatch_unmanaged(` at file offset {call_at} without a \
                 `resume_from`-conditioned guard preceding it: this scan requires an `if` \
                 block whose condition mentions `resume_from`, closes BEFORE the call, contains \
                 a diverging bail!/return Err/panic!, and EITHER inlines the anchor \
                 {RESUME_FROM_GUARD_ANCHOR:?} directly OR calls the one named helper \
                 {RESUME_FROM_GUARD_ALLOWED_HELPER:?} whose own body carries that anchor. This \
                 is the #2561/#2580 bypass class: a caller can silently spend real tokens under \
                 a --resume-from flag that was never honored. If the guard's message text is \
                 factored into some OTHER helper function instead of inlined at the \
                 bail!/return site, that does not count here: inline it, route it through \
                 `resume_from_bare_hosted_refusal` (matching both existing guards' shape), or \
                 point `RESUME_FROM_GUARD_ALLOWED_HELPER` at the new helper and update this \
                 test: that constant names exactly one helper today (a single `&str`, not a \
                 collection), so a SECOND legitimately-factored helper needs this test widened \
                 to a set of allowed names before the constant can name both."
            );
        }
    }

    /// Messages wrap with `\` continuations, so the anchor is matched against what the literal says; other
    /// escapes are not resolved, since no anchor holds one.
    fn collapse_str_continuations(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let cs: Vec<char> = s.chars().collect();
        let mut i = 0usize;
        while i < cs.len() {
            if cs[i] == '\\' && cs.get(i + 1) == Some(&'\n') {
                i += 2;
                while i < cs.len() && matches!(cs[i], ' ' | '\t' | '\r' | '\n') {
                    i += 1;
                }
                continue;
            }
            out.push(cs[i]);
            i += 1;
        }
        out
    }

    /// The one lexical rule every extractor here shares, so all of them agree on what counts as code.
    fn skip_non_code_span(cs: &[char], i: usize) -> Option<usize> {
        let c = cs[i];
        let next = cs.get(i + 1).copied();
        match c {
            '/' if next == Some('/') => {
                let mut j = i;
                while j < cs.len() && cs[j] != '\n' {
                    j += 1;
                }
                Some(j)
            }
            '/' if next == Some('*') => {
                let mut j = i + 2;
                while j + 1 < cs.len() && !(cs[j] == '*' && cs[j + 1] == '/') {
                    j += 1;
                }
                Some((j + 2).min(cs.len()))
            }
            'r' if next == Some('"') || next == Some('#') => {
                let mut hashes = 0usize;
                let mut j = i + 1;
                while cs.get(j) == Some(&'#') {
                    hashes += 1;
                    j += 1;
                }
                if cs.get(j) != Some(&'"') {
                    return None;
                }
                j += 1;
                loop {
                    if j >= cs.len() {
                        break;
                    }
                    if cs[j] == '"' && (1..=hashes).all(|k| cs.get(j + k) == Some(&'#')) {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                Some(j)
            }
            '"' => {
                let mut j = i + 1;
                while j < cs.len() && cs[j] != '"' {
                    if cs[j] == '\\' {
                        j += 1;
                    }
                    j += 1;
                }
                Some((j + 1).min(cs.len()))
            }
            '\'' => {
                let is_char_lit = match next {
                    Some('\\') => true,
                    Some(_) => cs.get(i + 2) == Some(&'\''),
                    None => false,
                };
                if is_char_lit {
                    let mut j = i + 1;
                    while j < cs.len() && cs[j] != '\'' {
                        if cs[j] == '\\' {
                            j += 1;
                        }
                        j += 1;
                    }
                    Some((j + 1).min(cs.len()))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn top_level_function_spans(src: &str) -> Vec<(String, usize, usize)> {
        let mut spans = Vec::new();
        let cs: Vec<char> = src.chars().collect();
        let byte_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let at_line_start = i == 0 || cs[i - 1] == '\n';
            if at_line_start {
                let rest: String = cs[i..(i + 8).min(cs.len())].iter().collect();
                let (is_fn, kw_len) = if rest.starts_with("pub fn ") {
                    (true, 7)
                } else if rest.starts_with("fn ") {
                    (true, 3)
                } else {
                    (false, 0)
                };
                if is_fn {
                    let name_start = i + kw_len;
                    let mut k = name_start;
                    while k < cs.len() && (cs[k].is_alphanumeric() || cs[k] == '_') {
                        k += 1;
                    }
                    let name: String = cs[name_start..k].iter().collect();
                    // No free function's signature here holds a `{`, so the first one after the name opens the body.
                    let mut j = k;
                    let mut paren_depth = 0i32;
                    while j < cs.len() {
                        match cs[j] {
                            '(' => paren_depth += 1,
                            ')' => paren_depth -= 1,
                            '{' if paren_depth == 0 => break,
                            ';' if paren_depth == 0 => break, // a trait decl with no body
                            _ => {}
                        }
                        j += 1;
                    }
                    if j < cs.len() && cs[j] == '{' {
                        let mut depth = 0i32;
                        let mut m = j;
                        let body_start_char = j;
                        loop {
                            if m >= cs.len() {
                                break;
                            }
                            match cs[m] {
                                '{' => depth += 1,
                                '}' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        let start_b = byte_offsets[body_start_char];
                                        let end_b = if m + 1 < byte_offsets.len() {
                                            byte_offsets[m + 1]
                                        } else {
                                            src.len()
                                        };
                                        spans.push((name.clone(), start_b, end_b));
                                        break;
                                    }
                                }
                                _ => {}
                            }
                            m += 1;
                        }
                    }
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
        spans
    }

    fn top_level_mod_declarations(src: &str) -> Vec<String> {
        let cs: Vec<char> = src.chars().collect();
        let byte_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let at_line_start = i == 0 || cs[i - 1] == '\n';
            if at_line_start {
                let lookahead: String = cs[i..(i + 15).min(cs.len())].iter().collect();
                let is_mod_decl = lookahead.starts_with("mod ")
                    || lookahead.starts_with("pub mod ")
                    || lookahead.starts_with("pub(crate) mod ");
                if is_mod_decl {
                    let mut j = i;
                    while j < cs.len() && cs[j] != '\n' {
                        j += 1;
                    }
                    let b0 = byte_offsets[i];
                    let b1 = if j < byte_offsets.len() { byte_offsets[j] } else { src.len() };
                    out.push(src[b0..b1].trim().to_string());
                }
            }
            i += 1;
        }
        out
    }

    fn find_dispatch_unmanaged_calls(src: &str) -> Vec<usize> {
        const NAME: &str = "dispatch_unmanaged";
        let cs: Vec<char> = src.chars().collect();
        let byte_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
        let name_chars: Vec<char> = NAME.chars().collect();
        let mut hits = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let end = i + name_chars.len();
            let name_matches = end <= cs.len() && cs[i..end] == name_chars[..];
            if name_matches {
                let before_ok = i == 0 || !(cs[i - 1].is_alphanumeric() || cs[i - 1] == '_');
                let after_ok = cs.get(end).map(|c| !(c.is_alphanumeric() || *c == '_')).unwrap_or(true);
                if before_ok && after_ok {
                    let mut j = end;
                    while j < cs.len() && matches!(cs[j], ' ' | '\t' | '\r' | '\n') {
                        j += 1;
                    }
                    let is_call = cs.get(j) == Some(&'(');
                    let prefix: String = cs[i.saturating_sub(4)..i].iter().collect();
                    let is_declaration = prefix.ends_with("fn ");
                    if is_call && !is_declaration {
                        hits.push(byte_offsets[i]);
                    }
                }
            }
            i += 1;
        }
        hits
    }

    fn find_if_blocks(body: &str) -> Vec<(usize, usize, usize)> {
        let cs: Vec<char> = body.chars().collect();
        let byte_offsets: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let before_ok = i == 0 || !(cs[i - 1].is_alphanumeric() || cs[i - 1] == '_');
            let lookahead: String = cs[i..(i + 3).min(cs.len())].iter().collect();
            let is_if = before_ok && (lookahead.starts_with("if ") || lookahead.starts_with("if("));
            if is_if {
                let cond_start = i;
                let mut j = i + 2;
                let mut paren_depth = 0i32;
                loop {
                    if j >= cs.len() {
                        break;
                    }
                    if let Some(skip_to) = skip_non_code_span(&cs, j) {
                        j = skip_to;
                        continue;
                    }
                    match cs[j] {
                        '(' => paren_depth += 1,
                        ')' => paren_depth -= 1,
                        '{' if paren_depth <= 0 => break,
                        ';' if paren_depth <= 0 => break,
                        _ => {}
                    }
                    j += 1;
                }
                if j < cs.len() && cs[j] == '{' {
                    let block_start_char = j;
                    let mut depth = 0i32;
                    let mut m = j;
                    loop {
                        if m >= cs.len() {
                            break;
                        }
                        if let Some(skip_to) = skip_non_code_span(&cs, m) {
                            m = skip_to;
                            continue;
                        }
                        match cs[m] {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    let cond_start_b = byte_offsets[cond_start];
                                    let block_start_b = byte_offsets[block_start_char];
                                    let block_end_b =
                                        if m + 1 < byte_offsets.len() { byte_offsets[m + 1] } else { body.len() };
                                    out.push((cond_start_b, block_start_b, block_end_b));
                                    break;
                                }
                            }
                            _ => {}
                        }
                        m += 1;
                    }
                }
                i = j;
                continue;
            }
            i += 1;
        }
        out
    }

    const RESUME_FROM_GUARD_ANCHOR: &str = "not supported on the unmanaged-endpoint single-shot dispatch path";

    /// (#2614) The one helper the scan chases the anchor into: the single home of the refusal text.
    const RESUME_FROM_GUARD_ALLOWED_HELPER: &str = "resume_from_bare_hosted_refusal";

    /// (#2614) The marker must occur exactly once: a same-named nested `fn` earlier in the file would otherwise
    /// shadow the real helper.
    fn named_fn_body<'a>(src: &'a str, name: &str) -> Option<&'a str> {
        let marker = format!("fn {name}(");
        let occurrences = src.matches(&marker).count();
        assert!(
            occurrences <= 1,
            "found {occurrences} definitions of `{marker}` in the scanned source — expected at \
             most one. A second definition of this name (anywhere in the file, nested or \
             top-level) can shadow the real one this scan means to vouch for; see \
             `named_fn_body`'s own doc for the #2614 review finding this pins."
        );
        let decl_at = src.find(&marker)?;
        let cs: Vec<char> = src[decl_at..].chars().collect();
        let byte_offsets: Vec<usize> = src[decl_at..].char_indices().map(|(b, _)| b).collect();
        let mut j = 0usize;
        let mut paren_depth = 0i32;
        while j < cs.len() {
            match cs[j] {
                '(' => paren_depth += 1,
                ')' => paren_depth -= 1,
                '{' if paren_depth == 0 => break,
                _ => {}
            }
            j += 1;
        }
        if j >= cs.len() || cs[j] != '{' {
            return None;
        }
        let mut depth = 0i32;
        let mut m = j;
        loop {
            if m >= cs.len() {
                return None;
            }
            match cs[m] {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let start_b = decl_at + byte_offsets[j];
                        let end_b = if m + 1 < byte_offsets.len() {
                            decl_at + byte_offsets[m + 1]
                        } else {
                            src.len()
                        };
                        return Some(&src[start_b..end_b]);
                    }
                }
                _ => {}
            }
            m += 1;
        }
    }

    fn resume_from_guard_precedes(body: &str, call_at_in_body: usize, src: &str) -> bool {
        for (cond_start, block_start, block_end) in find_if_blocks(body) {
            if block_end > call_at_in_body {
                continue;
            }
            let cond_text = &body[cond_start..block_start];
            if !cond_text.contains("resume_from") {
                continue;
            }
            let block_text = collapse_str_continuations(&body[block_start..block_end]);
            let diverges =
                block_text.contains("bail!") || block_text.contains("return Err") || block_text.contains("panic!");
            if !diverges {
                continue;
            }
            if block_text.contains(RESUME_FROM_GUARD_ANCHOR) {
                return true;
            }
            let calls_allowed_helper =
                block_text.contains(&format!("{RESUME_FROM_GUARD_ALLOWED_HELPER}("));
            if calls_allowed_helper {
                let helper_carries_anchor = named_fn_body(src, RESUME_FROM_GUARD_ALLOWED_HELPER)
                    .map(collapse_str_continuations)
                    .is_some_and(|helper_body| helper_body.contains(RESUME_FROM_GUARD_ANCHOR));
                if helper_carries_anchor {
                    return true;
                }
            }
        }
        false
    }


    #[test]
    fn split_gitdir_warning_names_the_worktree_remedy() {
        let (_tmp, worktree) = real_worktree_for_test();
        let found = darkmux_types::workdir::find_split_gitdirs(&worktree);
        let msg = split_gitdir_warning(&worktree, &found, darkmux_sandbox::BackendKind::Docker);
        assert!(msg.contains("git WORKTREE"), "{msg}");
        assert!(msg.contains("plain clone or the main checkout"), "{msg}");
        assert!(
            msg.contains("git is unavailable in /workspace"),
            "the operator is told the model was told, and where: {msg}"
        );
    }

    #[test]
    fn split_gitdir_warning_names_the_superproject_for_a_submodule() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("super-repo").join("vendor").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../../.git/modules/vendor/sub\n").unwrap();
        let found = darkmux_types::workdir::find_split_gitdirs(&sub);
        let msg = split_gitdir_warning(&sub, &found, darkmux_sandbox::BackendKind::Docker);
        assert!(msg.contains("git SUBMODULE"), "{msg}");
        assert!(
            msg.contains(&tmp.path().join("super-repo").display().to_string()),
            "the remedy must NAME the superproject root: {msg}"
        );
        assert!(
            !msg.contains("plain clone or the main checkout"),
            "the worktree remedy must not be offered for a submodule: {msg}"
        );
    }

    #[test]
    fn split_gitdir_warning_stays_neutral_for_a_separate_git_dir() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("the-repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join(".git"), "gitdir: /elsewhere/the-repo.git\n").unwrap();
        let found = darkmux_types::workdir::find_split_gitdirs(&repo);
        let msg = split_gitdir_warning(&repo, &found, darkmux_sandbox::BackendKind::Docker);
        assert!(msg.contains("--separate-git-dir"), "{msg}");
        assert!(
            msg.contains("no main checkout or superproject to fall back to"),
            "the message must say plainly that neither other remedy exists here: {msg}"
        );
        for offered in [
            "point the workdir at a plain clone or the main checkout",
            "Point the workdir at the SUPERPROJECT ROOT",
            "Point the workdir at the superproject root",
        ] {
            assert!(
                !msg.contains(offered),
                "neither of the other two remedies may be OFFERED here: {msg}"
            );
        }
    }

    #[test]
    fn split_gitdir_warning_names_the_nested_checkout_and_its_container_path() {
        let tmp = TempDir::new().unwrap();
        let tree_root = tmp.path().join("tree");
        let source = tree_root.join("the-source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join(".git"), "gitdir: /elsewhere/.git/worktrees/the-source\n").unwrap();
        let found = darkmux_types::workdir::find_split_gitdirs(&tree_root);
        let msg = split_gitdir_warning(&tree_root, &found, darkmux_sandbox::BackendKind::Docker);
        assert!(msg.contains("contains, at"), "{msg}");
        assert!(msg.contains(&source.display().to_string()), "{msg}");
        assert!(
            msg.contains("git is unavailable in /workspace/the-source"),
            "the container path must be the nested one: {msg}"
        );
    }

    #[test]
    fn split_gitdir_warning_describes_every_sibling_checkout() {
        let tmp = TempDir::new().unwrap();
        let tree_root = tmp.path().join("tree");
        for source in ["alpha", "zeta"] {
            let dir = tree_root.join(source);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(".git"),
                format!("gitdir: /mirrors/{source}.git/worktrees/{source}\n"),
            )
            .unwrap();
        }
        let found = darkmux_types::workdir::find_split_gitdirs(&tree_root);
        assert_eq!(found.len(), 2, "{found:?}");
        let msg = split_gitdir_warning(&tree_root, &found, darkmux_sandbox::BackendKind::Docker);
        assert!(msg.contains("contains 2 checkouts"), "{msg}");
        for source in ["alpha", "zeta"] {
            assert!(
                msg.contains(&tree_root.join(source).display().to_string()),
                "every checkout must be named: {msg}"
            );
            assert!(msg.contains(&format!("/workspace/{source}")), "{msg}");
        }
    }


    #[test]
    fn with_workspace_notes_appends_the_no_git_block_only_when_the_detector_fires() {
        let (_tmp, worktree) = real_worktree_for_test();
        let found = darkmux_types::workdir::find_split_gitdirs(&worktree);

        let plain = with_workspace_notes("ROLE PROMPT".to_string(), None, &[], darkmux_sandbox::BackendKind::Docker);
        assert_eq!(plain, "ROLE PROMPT", "no workdir ⇒ the prompt is untouched");
        let none_found = with_workspace_notes("ROLE PROMPT".to_string(), Some(&worktree), &[], darkmux_sandbox::BackendKind::Docker);
        assert_eq!(none_found, "ROLE PROMPT", "no hit ⇒ the prompt is untouched");

        let noted = with_workspace_notes("ROLE PROMPT".to_string(), Some(&worktree), &found, darkmux_sandbox::BackendKind::Docker);
        assert!(noted.starts_with("ROLE PROMPT\n\n"), "{noted}");
        assert!(noted.contains("Git is not available in /workspace."), "{noted}");
        assert!(noted.contains("Do not run git"), "{noted}");
        // Model-facing text: AI-convention vocabulary only (`templates/builtin/CLAUDE.md`).
        for jargon in ["operator", "workdir", "dispatch", "darkmux", "gitdir"] {
            assert!(
                !noted[("ROLE PROMPT".len())..].to_lowercase().contains(jargon),
                "model-facing note must not use `{jargon}`: {noted}"
            );
        }
    }

    #[test]
    fn no_git_note_names_the_nested_container_path() {
        let note = no_git_system_prompt_note(&["/workspace/the-source".to_string()]);
        assert!(note.contains("Git is not available in /workspace/the-source."), "{note}");
    }

    #[test]
    fn the_no_git_note_scopes_every_imperative_to_the_named_paths() {
        let note = no_git_system_prompt_note(&["/workspace/broken".to_string()]);
        for unscoped in [
            "Do not run git, do not retry it with different arguments",
            "Read and search the files directly with your tools",
        ] {
            assert!(
                !note.contains(unscoped),
                "this imperative applies to the whole workspace: {note}"
            );
        }
        assert!(note.contains("Do not run git in that directory"), "{note}");
        assert!(note.contains("Read and search the files in that directory"), "{note}");
        assert!(
            note.contains("git may work normally in any other directory"),
            "the note must say plainly that other directories may differ: {note}"
        );
    }

    #[test]
    fn the_no_git_note_names_every_affected_path() {
        let note = no_git_system_prompt_note(&[
            "/workspace/alpha".to_string(),
            "/workspace/zeta".to_string(),
        ]);
        assert!(
            note.contains("Git is not available in these directories: /workspace/alpha, /workspace/zeta."),
            "{note}"
        );
        assert!(note.contains("Do not run git in those directories"), "{note}");
        assert!(
            note.contains("git may work normally in any other directory"),
            "{note}"
        );
    }


    #[test]
    fn resolve_host_out_none_falls_back_to_a_fresh_tempdir_named_from_role_and_micros() {
        let dir = resolve_host_out(None, "crawler", 424242).unwrap();
        assert!(dir.is_dir(), "the fresh tempdir must exist");
        assert!(
            dir.file_name().unwrap().to_str().unwrap().starts_with("darkmux-out-crawler-424242"),
            "unchanged naming convention: darkmux-out-<role>-<unix_micros>, got {}",
            dir.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_host_out_some_creates_the_named_dir() {
        let parent = TempDir::new().unwrap();
        let named = parent.path().join("units").join("u-0002").join("out");
        // `resolve_host_out` uses `create_dir`, so the parent must already exist.
        std::fs::create_dir_all(named.parent().unwrap()).unwrap();
        assert!(!named.exists(), "sanity: the dir itself must not exist yet");

        let dir = resolve_host_out(Some(&named), "crawler", 1).unwrap();
        assert_eq!(dir, named, "the caller-named dir is returned verbatim");
        assert!(dir.is_dir(), "the caller-named dir must be created");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_host_out_some_locks_the_dir_to_0700() {
        use std::os::unix::fs::PermissionsExt;
        let parent = TempDir::new().unwrap();
        let named = parent.path().join("out");

        let dir = resolve_host_out(Some(&named), "crawler", 1).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "caller-provided out-dir must be locked to 0700");
    }

    #[test]
    fn resolve_host_out_some_refuses_a_pre_existing_dir_rather_than_reusing_it() {
        let parent = TempDir::new().unwrap();
        let named = parent.path().join("out");
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(named.join("sentinel.txt"), b"pre-existing").unwrap();

        let err = resolve_host_out(Some(&named), "crawler", 1).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "expected a named 'already exists' refusal, got: {err:#}"
        );
        assert!(named.join("sentinel.txt").exists(), "the pre-existing dir must be left untouched");
    }


    #[test]
    fn create_dir_exclusive_0700_refuses_a_preplanted_symlink_rather_than_following_it() {
        let tmp = TempDir::new().unwrap();
        let evil_target = tmp.path().join("evil-target");
        std::fs::create_dir_all(&evil_target).unwrap();
        let planted = tmp.path().join("out");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&evil_target, &planted).unwrap();

        let err = create_dir_exclusive_0700(&planted).unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("exist"),
            "expected a named refusal citing the pre-existing entry, got: {err:#}"
        );
        assert_eq!(
            std::fs::read_dir(&evil_target).unwrap().count(),
            0,
            "the symlink's redirect target must be untouched — nothing was ever written through it"
        );
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(&planted).unwrap().file_type().is_symlink(),
            "the planted symlink itself must be left exactly as it was, never replaced or followed"
        );
    }

    #[test]
    fn create_dir_exclusive_0700_refuses_a_preexisting_plain_directory_too() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("out");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("sentinel.txt"), b"pre-existing").unwrap();

        let err = create_dir_exclusive_0700(&target).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("exist"));
        assert!(target.join("sentinel.txt").exists(), "pre-existing dir must be left untouched");
    }

    #[cfg(unix)]
    #[test]
    fn create_dir_exclusive_0700_creates_a_fresh_dir_locked_to_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("fresh-out");
        create_dir_exclusive_0700(&target).unwrap();
        assert!(target.is_dir(), "the ordinary path: a fresh dir must actually get created");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "freshly-created dir must be locked to 0700");
    }

    #[test]
    fn create_dir_exclusive_unique_0700_steps_to_the_next_name_instead_of_reusing_a_leftover() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("darkmux-out-coder-424242");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("sentinel.txt"), b"prior run").unwrap();

        let created = create_dir_exclusive_unique_0700(&base).unwrap();
        assert_ne!(created, base, "must not hand back the occupied path");
        assert_eq!(created.file_name().unwrap(), "darkmux-out-coder-424242-1");
        assert!(created.is_dir());
        assert_eq!(
            std::fs::read_dir(&created).unwrap().count(),
            0,
            "the new dir is genuinely fresh, not the leftover"
        );
        assert!(
            base.join("sentinel.txt").exists(),
            "the leftover must be left exactly as it was — never reused, never written into"
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_dir_exclusive_unique_0700_never_follows_a_planted_symlink_while_stepping() {
        let tmp = TempDir::new().unwrap();
        let evil_target = tmp.path().join("evil-target");
        std::fs::create_dir(&evil_target).unwrap();
        let base = tmp.path().join("darkmux-out-coder-9");
        std::os::unix::fs::symlink(&evil_target, &base).unwrap();

        let created = create_dir_exclusive_unique_0700(&base).unwrap();
        assert_ne!(created, base);
        assert_eq!(
            std::fs::read_dir(&evil_target).unwrap().count(),
            0,
            "nothing was ever written through the planted symlink"
        );
        assert!(
            std::fs::symlink_metadata(&base).unwrap().file_type().is_symlink(),
            "the planted symlink is left untouched"
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&created).unwrap().permissions().mode() & 0o777,
            0o700,
            "the stepped-to dir is still locked to 0700"
        );
    }

    #[test]
    fn create_dir_exclusive_unique_0700_refuses_loudly_when_every_candidate_is_taken() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("darkmux-out-coder-1");
        std::fs::create_dir(&base).unwrap();
        for n in 1..crate::exclusive_fs::EXCLUSIVE_DIR_ATTEMPTS {
            std::fs::create_dir(tmp.path().join(format!("darkmux-out-coder-1-{n}"))).unwrap();
        }
        let err = create_dir_exclusive_unique_0700(&base).unwrap_err();
        assert!(
            err.to_string().contains("already taken"),
            "expected a named exhaustion refusal, got: {err:#}"
        );
    }

    #[test]
    fn runtime_injection_mounts_the_binary_read_only_at_the_entrypoint() {
        use darkmux_sandbox::{Access, Mount};
        let mount = runtime_injection_mount(Path::new("/home/op/.darkmux/runtime/darkmux-runtime"));
        assert_eq!(
            (mount, RUNTIME_INJECTION_PATH),
            (Mount { host: PathBuf::from("/home/op/.darkmux/runtime/darkmux-runtime"), at: "/darkmux-runtime".to_string(), access: Access::ReadOnly }, "/darkmux-runtime"),
            "binary bound read-only at /darkmux-runtime; entrypoint overridden to it"
        );
    }

    #[test]
    fn cache_mount_binds_the_cache_and_points_package_managers_at_it() {
        use darkmux_sandbox::{Access, Mount};
        let kv = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(
            cache_mount(Path::new("/home/op/.darkmux/cache")),
            (
                Mount { host: PathBuf::from("/home/op/.darkmux/cache"), at: "/darkmux-cache".to_string(), access: Access::ReadWrite },
                vec![
                    kv("CARGO_HOME", "/darkmux-cache/cargo"),
                    kv("npm_config_cache", "/darkmux-cache/npm"),
                    kv("PIP_CACHE_DIR", "/darkmux-cache/pip"),
                ]
            ),
            "cache bound at /darkmux-cache; cargo/npm/pip caches redirected into it"
        );
    }


    #[test]
    #[serial]
    fn build_docker_run_argv_asserts_complete_vector() {
        let config = DockerRunConfig {
            host_identity: None,
            output_schema: None,
            container_name: "darkmux-dispatch-test-123".to_string(),
            workspace: PathBuf::from("/host/workspace"),
            host_out: PathBuf::from("/host/out"),
            mod_attachment_mounts: Vec::new(),
            inject: true,
            runtime_binary: Some(PathBuf::from(
                "/home/op/.darkmux/runtime/darkmux-runtime",
            )),
            runtime_leading_args: Vec::new(),
            image: "rust:slim".to_string(),
            role_id: "test-role".to_string(),
            execution: darkmux_types::execution_id::ExecutionId::parse("exec-test").unwrap(),
            model: "llama3-8b".to_string(),
            system_prompt: "You are a coding assistant.".to_string(),
            message: "Fix the bug in main.rs".to_string(),
            json: true,
            allowed_tools: Some(vec!["exec".to_string(), "edit".to_string()]),
            compaction: crate::dispatch::CompactionDispatchArgs {
                compactor_context_window: Some(16_000),
                threshold_tokens: Some(4096),
                compactor_model: Some("util-model".to_string()),
                threshold_ratio: Some(0.75),
                context_window: Some(32000),
                strategy: Some(darkmux_types::CompactionStrategy::StructuredSlot),
                bail_after_compactions: Some(10u32),
                custom_instructions: Some("Be terse.".to_string()),
                compactor_chat_url: None,
                compactor_dialect: None,
            },
            feedback_templates: serde_json::json!({
                "error": "An error occurred."
            }),
            cache_dir: Some(PathBuf::from("/home/op/.darkmux/cache")),
            feedback_injection: true,
            turn_delay_ms: 3000,
            detection_policy: darkmux_types::config::DetectionPolicy::Conclude,
            inactivity_timeout_seconds: 900,
            inactivity_timeout_seconds_source: crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::Config,
            ),
            max_pause_ms_env: None,
            remote_chat_url: None,
            remote_needs_auth: false,
            compactor_needs_auth: false,
            dialect: None,
            assistant_prefill: None,
            base_url_override: None,
            workspace_read_only: false,
            workdir_git_read_only: None,
            resume_checkpoint: false,
            container_host_access: darkmux_platform::ContainerHostAccess::Builtin,
            container_user: darkmux_platform::ContainerUser::Image,
            toolchain: Default::default(),
        };

        let argv = build_docker_run_argv(&config);

        assert!(
            argv.contains(&format!("--cap-drop={}", DOCKER_CAP_DROP)),
            "must include --cap-drop ALL"
        );
        assert!(
            argv.contains(&format!("--security-opt={}", DOCKER_SECURITY_OPT)),
            "must include --security-opt no-new-privileges"
        );
        assert!(
            argv.contains(&format!("--pids-limit={}", DOCKER_PIDS_LIMIT)),
            "must include --pids-limit 512"
        );
        assert!(
            argv.contains(&format!("--memory={}", darkmux_types::config_access::SANDBOX_MEMORY_DEFAULT)),
            "must include --memory 4g"
        );
        assert!(
            argv.contains(&"--init".to_string()),
            "must include --init (#2481) — without it, PID 1 in the container is \
             darkmux-runtime itself, which never reaps orphans #2215's bash-tool fix \
             can leave behind, and they zombie for the container's whole lifetime"
        );

        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            argv[..36],
            strings(&[
                "docker", "run", "--rm", "--init", "--name", "darkmux-dispatch-test-123",
                "--cap-drop=ALL", "--security-opt=no-new-privileges", "--pids-limit=512", "--memory=4g",
                "-v", "/host/workspace:/workspace",
                "-v", "/host/out:/darkmux-out",
                "-v", "/home/op/.darkmux/cache:/darkmux-cache",
                "-v", "/home/op/.darkmux/runtime/darkmux-runtime:/darkmux-runtime:ro",
                "-e", "CARGO_HOME=/darkmux-cache/cargo",
                "-e", "npm_config_cache=/darkmux-cache/npm",
                "-e", "PIP_CACHE_DIR=/darkmux-cache/pip",
                "-e", "DARKMUX_FEEDBACK_INJECTION=true",
                "-e", "DARKMUX_TURN_DELAY_MS=3000",
                "-e", "DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY=conclude",
                "-e", "DARKMUX_INACTIVITY_TIMEOUT_SECONDS=900",
                "-e", "DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE=config",
                "--entrypoint", "/darkmux-runtime",
            ])
        );
        {
            let observe = DockerRunConfig {
                detection_policy: darkmux_types::config::DetectionPolicy::Record,
                ..config.clone()
            };
            let argv2 = build_docker_run_argv(&observe);
            assert!(
                argv2.contains(&"DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY=record".to_string()),
                "the forwarded value must track the RESOLVED policy, not a literal"
            );
        }

        assert_eq!(argv[36], "--");
        assert_eq!(argv[37], "rust:slim"); // image
        assert_eq!(argv[38], "run"); // runtime subcommand
        assert_eq!(argv[39], "--model");
        assert_eq!(argv[40], "llama3-8b");
        assert_eq!(argv[41], "--role-id");
        assert_eq!(argv[42], "test-role");
        assert_eq!(argv[43], "--execution-id");
        assert_eq!(argv[44], "exec-test");
        assert_eq!(argv[45], "--system");
        assert_eq!(argv[46], "You are a coding assistant.");
        assert_eq!(argv[47], "--prompt-file");
        assert_eq!(argv[48], "/darkmux-out/.prompt.txt");
        assert!(
            !argv.iter().any(|a| a == "Fix the bug in main.rs"),
            "the message must NOT appear anywhere in the docker argv (#386): {argv:?}"
        );

        assert_eq!(argv[49], "--json");

        assert_eq!(argv[50], "--allowed-tools");
        assert_eq!(argv[51], "exec,edit");

        // Flag names must match the runtime's accepted set verbatim: an unknown flag exits the container with 2.
        assert_eq!(argv[52], "--compact-threshold-tokens");
        assert_eq!(argv[53], "4096");
        assert_eq!(argv[54], "--compactor-model");
        assert_eq!(argv[55], "util-model");
        assert_eq!(argv[56], "--compact-threshold-ratio");
        assert_eq!(argv[57], "0.75");
        assert_eq!(argv[58], "--context-window");
        assert_eq!(argv[59], "32000");
        assert_eq!(argv[60], "--compactor-context-window");
        assert_eq!(argv[61], "16000");
        assert_eq!(argv[62], "--compact-strategy");
        assert_eq!(argv[63], "structured-slot");
        assert_eq!(argv[64], "--bail-after-compactions");
        assert_eq!(argv[65], "10");
        assert_eq!(argv[66], "--compactor-custom-instructions");
        assert_eq!(argv[67], "Be terse.");

        assert_eq!(argv[68], "--feedback-templates-json");
        assert!(argv[69].contains("error"));
        assert!(argv[69].contains("An error occurred"));

        assert_eq!(argv.len(), 70);
    }


    fn argv_config_with_base_url(base_url: Option<String>) -> DockerRunConfig {
        DockerRunConfig {
            host_identity: None,
            output_schema: None,
            container_name: "darkmux-dispatch-2904".to_string(),
            workspace: PathBuf::from("/tmp/ws"),
            host_out: PathBuf::from("/tmp/out"),
            mod_attachment_mounts: Vec::new(),
            inject: false,
            runtime_binary: None,
            runtime_leading_args: Vec::new(),
            image: "darkmux-runtime:latest".to_string(),
            role_id: "test-role".to_string(),
            execution: darkmux_types::execution_id::ExecutionId::parse("exec-test").unwrap(),
            model: "default-model".to_string(),
            system_prompt: "Basic role.".to_string(),
            message: "Hello world".to_string(),
            json: false,
            allowed_tools: None,
            compaction: crate::dispatch::CompactionDispatchArgs::default(),
            feedback_templates: serde_json::Value::Null,
            cache_dir: Some(PathBuf::from("/tmp/cache")),
            feedback_injection: false,
            turn_delay_ms: 0,
            detection_policy: darkmux_types::config::DetectionPolicy::Conclude,
            inactivity_timeout_seconds: 600,
            inactivity_timeout_seconds_source: crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::BuiltIn,
            ),
            max_pause_ms_env: None,
            remote_chat_url: None,
            remote_needs_auth: false,
            compactor_needs_auth: false,
            dialect: None,
            assistant_prefill: None,
            base_url_override: base_url,
            workspace_read_only: false,
            workdir_git_read_only: None,
            resume_checkpoint: false,
            container_host_access: darkmux_platform::ContainerHostAccess::Builtin,
            container_user: darkmux_platform::ContainerUser::Image,
            toolchain: Default::default(),
        }
    }

    #[test]
    fn a_backend_that_cannot_place_mounts_gets_host_paths_everywhere() {
        use darkmux_sandbox::{DockerBackend, SeatbeltBackend};
        let root = tempfile::TempDir::new().unwrap();
        let real = root.path().canonicalize().unwrap();
        for d in ["ws", "out", "cache"] {
            std::fs::create_dir(root.path().join(d)).unwrap();
        }
        std::fs::write(root.path().join("darkmux-runtime"), "").unwrap();
        let mut cfg = argv_config_with_base_url(None);
        cfg.workspace = root.path().join("ws");
        cfg.host_out = root.path().join("out");
        cfg.cache_dir = Some(root.path().join("cache"));
        cfg.inject = true;
        cfg.runtime_binary = Some(root.path().join("darkmux-runtime"));
        let env = |p: &darkmux_sandbox::SandboxPolicy, k: &str| p.env.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        let prompt = |p: &darkmux_sandbox::SandboxPolicy| {
            p.command.iter().skip_while(|a| *a != "--prompt-file").nth(1).cloned()
        };
        let at = |sub: &str| real.join(sub).display().to_string();

        let seatbelt = dispatch_policy_for(&cfg, &SeatbeltBackend);
        assert_eq!(env(&seatbelt, "DARKMUX_RUNTIME_WORKSPACE"), Some(at("ws")));
        assert_eq!(env(&seatbelt, "DARKMUX_RUNTIME_OUT_DIR"), Some(at("out")));
        assert_eq!(env(&seatbelt, "CARGO_HOME"), Some(at("cache/cargo")));
        assert_eq!(seatbelt.entrypoint, Some(at("darkmux-runtime")));
        assert_eq!(prompt(&seatbelt), Some(at("out/.prompt.txt")));

        let docker = dispatch_policy_for(&cfg, &DockerBackend);
        assert_eq!(env(&docker, "DARKMUX_RUNTIME_WORKSPACE"), None);
        assert_eq!(env(&docker, "DARKMUX_RUNTIME_OUT_DIR"), None);
        assert_eq!(env(&docker, "CARGO_HOME"), Some("/darkmux-cache/cargo".to_string()));
        assert_eq!(docker.entrypoint.as_deref(), Some("/darkmux-runtime"));
        assert_eq!(prompt(&docker).as_deref(), Some("/darkmux-out/.prompt.txt"));
    }

    #[test]
    fn a_host_sandbox_is_told_where_the_mod_store_is_and_a_container_is_not() {
        use darkmux_sandbox::{DockerBackend, SeatbeltBackend};
        let root = tempfile::TempDir::new().unwrap();
        let attachments = root.path().join("mods/mod-1/attachments");
        for d in ["ws", "out"] {
            std::fs::create_dir(root.path().join(d)).unwrap();
        }
        std::fs::create_dir_all(&attachments).unwrap();
        let mut cfg = argv_config_with_base_url(None);
        cfg.workspace = root.path().join("ws");
        cfg.host_out = root.path().join("out");
        cfg.mod_attachment_mounts = vec![(attachments.canonicalize().unwrap(), crate::mods::attachments_container_dir("mod-1"))];
        let env = |p: &darkmux_sandbox::SandboxPolicy| p.env.iter().find(|(k, _)| k == crate::mods::MODS_ENV).map(|(_, v)| v.clone());
        let store = root.path().join("mods").canonicalize().unwrap().display().to_string();
        assert_eq!(env(&dispatch_policy_for(&cfg, &SeatbeltBackend)), Some(store));
        assert_eq!(env(&dispatch_policy_for(&cfg, &DockerBackend)), None);
        cfg.mod_attachment_mounts.clear();
        assert_eq!(env(&dispatch_policy_for(&cfg, &SeatbeltBackend)), None, "no attachments, no variable");
    }

    #[test]
    #[serial]
    fn the_sandbox_memory_setting_reaches_both_backends() {
        use darkmux_sandbox::{DockerBackend, SandboxBackend, SeatbeltBackend};
        let k = darkmux_types::config_access::SANDBOX_MEMORY_ENV;
        let prev = std::env::var_os(k);
        unsafe { std::env::remove_var(k) };
        let cfg = argv_config_with_base_url(None);
        let default = dispatch_policy_for(&cfg, &DockerBackend);
        unsafe { std::env::set_var(k, "16g") };
        let docker = dispatch_policy_for(&cfg, &DockerBackend);
        let seatbelt = dispatch_policy_for(&cfg, &SeatbeltBackend);
        let docker_argv: Vec<String> = DockerBackend.run(&docker).0.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let seatbelt_argv: Vec<String> = SeatbeltBackend.run(&seatbelt).0.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert_eq!(default.limits.memory.as_deref(), Some("4g"));
        assert_eq!(docker.limits.memory.as_deref(), Some("16g"));
        assert_eq!(seatbelt.limits.memory.as_deref(), Some("16g"));
        assert!(docker_argv.contains(&"--memory=16g".to_string()), "{docker_argv:?}");
        assert!(seatbelt_argv.contains(&(16u64 << 30).to_string()) && seatbelt_argv.contains(&"16 GiB".to_string()), "{seatbelt_argv:?}");
    }

    #[test]
    fn a_dispatch_is_given_the_ports_of_the_endpoints_its_runtime_dials_here() {
        use darkmux_sandbox::SeatbeltBackend;
        let ports = |cfg: &DockerRunConfig| dispatch_policy_for(cfg, &SeatbeltBackend).host_services;
        let mut cfg = argv_config_with_base_url(Some("http://localhost:1234/v1".to_string()));
        assert_eq!(ports(&cfg), [1234], "a local brain dials LM Studio");
        cfg.base_url_override = Some("http://127.0.0.1:41999/v1".to_string());
        cfg.remote_chat_url = Some("https://api.example.com/v1/chat/completions".to_string());
        assert_eq!(ports(&cfg), [] as [u16; 0], "a hosted brain with no compactor opens no port here");
        cfg.compaction.compactor_model = Some("utility".to_string());
        assert_eq!(ports(&cfg), [41999], "its LM Studio compactor dials the model server");
        cfg.compaction.compactor_chat_url = Some("http://[::1]:8088/v1/chat/completions".to_string());
        assert_eq!(ports(&cfg), [8088], "an unmanaged compactor dials its own endpoint, not LM Studio");
        cfg.compaction.compactor_model = None;
        assert_eq!(ports(&cfg), [] as [u16; 0], "a compactor with no model never runs");
        cfg.compaction.compactor_chat_url = None;
        cfg.remote_chat_url = Some("http://127.0.0.1:8090/v1/chat/completions".to_string());
        assert_eq!(ports(&cfg), [8090], "a Flint or Tensorfold brain here opens its own port, never LM Studio's");
        cfg.remote_chat_url = Some("http://192.0.2.7/v1/chat/completions".to_string());
        cfg.compaction.compactor_model = Some("utility".to_string());
        cfg.compaction.compactor_chat_url = Some("http://[::ffff:127.0.0.1]:8090/v1".to_string());
        assert_eq!(ports(&cfg), [8090], "another host's address opens no :80");
        cfg.base_url_override = None;
        cfg.compaction.compactor_model = None;
        cfg.compaction.compactor_chat_url = None;
        assert_eq!(ports(&cfg), [] as [u16; 0], "the runtime's default is not opened for a brain that never dials it");
        cfg.remote_chat_url = None;
        assert_eq!(ports(&cfg), [1234], "the runtime's own default");
        assert!(dispatch_policy_for(&cfg, &SeatbeltBackend).ports.is_empty(), "a dispatch binds any port");
        let refused = dispatch_policy_for(&cfg, &SeatbeltBackend).refused_ports;
        assert_eq!(refused, darkmux_types::config_enum::darkmux_service_ports(), "darkmux's own services, refused before they listen");
        assert!(refused.contains(&darkmux_types::config_access::serve_port()), "{refused:?}");
    }

    #[test]
    fn an_endpoint_is_on_this_machine_only_when_its_host_names_it() {
        let own = |ip: std::net::IpAddr| {
            // What a bind test says: multicast and the limited broadcast bind too.
            ["192.168.1.5", "2001:db8::5", "224.0.0.1", "239.1.2.3", "ff02::1", "ff0e::1", "255.255.255.255"]
                .iter()
                .any(|a| ip == a.parse::<std::net::IpAddr>().unwrap())
        };
        let here = |url: &str| host_is_this_machine(url, Some("Mac-Studio.local"), own);
        for yes in [
            "http://localhost:1234/v1",
            "http://LOCALHOST:1",
            "http://localhost.:1234/v1",
            "http://127.0.0.1:1234",
            "http://127.0.0.1.:1",
            "http://127.9.9.9:1",
            "http://127.1:1",
            "http://127.0.1:1",
            "http://0x7f000001:1",
            "http://0X7F.1:1",
            "http://2130706433:1",
            "http://0177.0.0.1:1",
            "http://0x7f.0.0.0x1:1",
            "http://0:1",
            "http://0.0.0.0:1",
            "http://[::1]:1",
            "http://[::]:1",
            "http://[::ffff:127.0.0.1]:1",
            "http://[::ffff:7f00:1]:1",
            "http://192.168.1.5:1234",
            "http://3232235781:1",
            "http://[::ffff:192.168.1.5]:1",
            "http://[2001:db8::5]:1",
            "http://mac-studio.local:1234",
            "http://Mac-Studio.:1234",
            "http://Mac-Studio:1234",
        ] {
            assert!(here(yes), "{yes}");
        }
        for no in [
            "https://api.example.com/v1",
            "http://192.0.2.7/v1",
            "http://[2001:db8::9]:1",
            "http://mac-studio.example.com:1",
            "http://studio:1",
            "not a url",
            "http://224.0.0.1:6379",
            "http://239.1.2.3:1",
            "http://[ff02::1]:1",
            "http://[ff0e::1]:1",
            "http://[::ffff:224.0.0.1]:1",
            "http://255.255.255.255:1",
            "http://0xffffffff:1",
            "http://4294967296:1",
            "http://256.0.0.1:1",
            "http://126.256.0.1:1",
            "http://127.0.0.256:1",
            "http://127.0.0.1.1.1:1",
            "http://127..0.1:1",
            "http://0x7g.0.0.1:1",
            "http://08.0.0.1:1",
            "http://evil.example\\@127.0.0.1:1",
            "http://localhost..:1",
            // Percent-encoded: the runtime decodes it, this check does not (fails closed).
            "http://%6Cocalhost:1",
        ] {
            assert!(!here(no), "{no}");
        }
        assert!(!host_is_this_machine("http://mac-studio:1", None, own), "no name of its own, no name matches");
    }

    #[test]
    fn a_urls_host_reads_as_the_runtime_reads_it() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let ip = |a: IpAddr| Some(RuntimeHost::Ip(a));
        assert_eq!(runtime_host("http://[::1]:1/v1"), ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert_eq!(bracketed_host("::1"), None, "no closing bracket");
        assert_eq!(bracketed_host("fe80::1%25lo0]:1"), None, "a zone");
        assert_eq!(bracketed_host("not-an-address]"), None);
        assert_eq!(runtime_host("http://Studio.Local.:1"), Some(RuntimeHost::Name("studio.local".into())));
        assert_eq!(runtime_host("http://0x7f.1:1"), ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert_eq!(runtime_host("http://256.0.0.1:1"), None, "an IPv4 address WHATWG refuses");
        assert_eq!(plain_host(":1"), None, "an empty host");
        assert_eq!(plain_host("Host"), Some(RuntimeHost::Name("host".into())), "no port");
        for refused in ["http://a\\b@127.0.0.1:1", "http://local host:1", "http://h\tx:1", "127.0.0.1:1"] {
            assert_eq!(runtime_host(refused), None, "{refused}");
        }
    }

    #[test]
    fn this_hosts_own_addresses_are_its_interfaces_unicast_ones() {
        use std::net::{IpAddr, Ipv4Addr};
        assert!(is_own_address(IpAddr::from(Ipv4Addr::LOCALHOST)));
        for not in ["224.0.0.1", "239.1.2.3", "255.255.255.255", "ff02::1", "ff0e::1", "192.0.2.7"] {
            assert!(!is_own_address(not.parse().unwrap()), "{not}");
        }
        let v4: Vec<Ipv4Addr> = own_addresses().into_iter().filter_map(|a| match a {
            IpAddr::V4(a) if !a.is_loopback() => Some(a),
            _ => None,
        }).collect();
        for a in &v4 {
            assert!(is_own_address(IpAddr::V4(*a)), "{a}");
            let [x, y, z, _] = a.octets();
            let edge = Ipv4Addr::new(x, y, z, 255);
            if !v4.contains(&edge) {
                assert!(!is_own_address(IpAddr::V4(edge)), "{edge}, the broadcast of a /24 this host is on");
            }
        }
    }

    #[test]
    fn the_recorded_system_hash_is_of_the_system_prompt_the_runtime_is_passed() {
        use darkmux_sandbox::{BackendKind, SeatbeltBackend};
        let root = tempfile::TempDir::new().unwrap();
        for d in ["ws", "out"] {
            std::fs::create_dir(root.path().join(d)).unwrap();
        }
        let role = "Work in /workspace and read /workspace/a.rs.".to_string();
        let mut cfg = argv_config_with_base_url(None);
        cfg.workspace = root.path().join("ws");
        cfg.host_out = root.path().join("out");
        cfg.system_prompt = system_prompt_as_sent(role.clone(), Some(BackendKind::Seatbelt), &cfg.workspace);
        assert_eq!(cfg.system_prompt, "Work in . and read ./a.rs.");
        let policy = dispatch_policy_for(&cfg, &SeatbeltBackend);
        let passed = policy.command.iter().skip_while(|a| *a != "--system").nth(1).unwrap();
        assert!(!passed.contains(&cfg.workspace.canonicalize().unwrap().display().to_string()), "{passed}");
        let mut payload = DispatchStartPayload::default();
        crate::role_inputs::stamp_prompt_inputs(&mut payload, &cfg.system_prompt, &Default::default());
        assert_eq!(payload.system_sha256, Some(darkmux_flow::sha256_hex(passed.as_bytes())));
        let src = include_str!("dispatch_internal.rs");
        assert!(
            src.contains("let system_prompt = run_system_prompt(system_prompt, &image, &workspace);"),
            "prepare_container_run must name the prompt before ContainerRun holds it"
        );
    }

    #[test]
    #[serial]
    fn the_prompt_names_the_workspace_for_the_backend_that_runs() {
        use darkmux_sandbox::BackendKind;
        let ws = TempDir::new().unwrap();
        let image = |kind| RuntimeImage {
            inject: false,
            darkmux_image: crate::runtime_image::ResolvedImage { reference: "r".into(), id: "r".into() },
            image: "i".into(),
            run_image: "i".into(),
            host_runtime: None,
            kind,
        };
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        let mut seen = Vec::new();
        for (selected, resolved) in [("seatbelt", BackendKind::Docker), ("docker", BackendKind::Seatbelt)] {
            unsafe { std::env::set_var("DARKMUX_SANDBOX", selected) };
            let img = image(resolved);
            seen.push((run_system_prompt("in /workspace".into(), &img, ws.path()), run_backend(&img).kind()));
        }
        unsafe {
            match prev { Some(v) => std::env::set_var("DARKMUX_SANDBOX", v), None => std::env::remove_var("DARKMUX_SANDBOX") }
        }
        assert_eq!(seen, [("in /workspace".to_string(), BackendKind::Docker), ("in .".to_string(), BackendKind::Seatbelt)]);
        let src = include_str!("dispatch_internal.rs");
        assert!(src.contains("let system_prompt = run_system_prompt(system_prompt, &image, &workspace);"));
        assert!(src.contains("spawn_container(&argv_config, run_backend(&run.image), opts.max_turns_override)?"));
    }

    #[test]
    fn a_dispatch_on_the_host_gets_its_managed_node_on_path_and_read_only() {
        use darkmux_sandbox::{Access, DockerBackend, SeatbeltBackend};
        let root = tempfile::TempDir::new().unwrap();
        let node = root.path().join("toolchains/node-v26.13.1-darwin-arm64");
        std::fs::create_dir_all(node.join("bin")).unwrap();
        let mut cfg = argv_config_with_base_url(None);
        let docker = dispatch_policy_for(&cfg, &DockerBackend);
        assert!(!docker.env.iter().any(|(k, _)| k == "PATH"), "{:?}", docker.env);
        cfg.toolchain = darkmux_sandbox::toolchain::with_managed(
            &[darkmux_sandbox::toolchain::Managed {
                root: node.clone(),
                bin: node.join("bin"),
                env: vec![("NODE_OPTIONS".into(), "--require \"/n/preload.cjs\"".into())],
                local_server: false,
            }],
            "/usr/bin:/bin",
        );
        let seatbelt = dispatch_policy_for(&cfg, &SeatbeltBackend);
        assert!(!seatbelt.local_server, "Node runs no server of its own");
        let path = seatbelt.env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone());
        assert_eq!(path, Some(format!("{}:/usr/bin:/bin", node.join("bin").display())));
        let granted: Vec<_> = seatbelt.mounts.iter().filter(|m| m.host == node).collect();
        assert_eq!(granted.len(), 1, "{:?}", seatbelt.mounts);
        assert_eq!(granted[0].access, Access::ReadOnly);
        let node_options: Vec<_> = seatbelt.env.iter().filter(|(k, _)| k == "NODE_OPTIONS").collect();
        assert_eq!(node_options, [&("NODE_OPTIONS".to_string(), "--require \"/n/preload.cjs\"".to_string())], "the listen preload");
        assert!(!docker.env.iter().any(|(k, _)| k == "NODE_OPTIONS"), "a container gets no preload");
        cfg.toolchain.local_server = true;
        assert!(dispatch_policy_for(&cfg, &SeatbeltBackend).local_server);
    }

    #[test]
    #[serial_test::serial]
    fn a_dispatch_toolchain_is_the_workspaces_managed_node_on_the_host_only() {
        use darkmux_sandbox::BackendKind;
        let home = tempfile::TempDir::new().unwrap();
        let home_path = home.path().canonicalize().unwrap();
        let ws = home_path.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join(".node-version"), "24\n").unwrap();
        let prev = std::env::var_os("DARKMUX_HOME");
        unsafe { std::env::set_var("DARKMUX_HOME", &home_path) };
        let session = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::standalone("n3561").unwrap(), "coder", "1");
        let none = crate::managed_toolchain::NONE_DECLARED.clone();
        let docker = dispatch_toolchain(BackendKind::Docker, &ws, &none, &session);
        let seatbelt = dispatch_toolchain(BackendKind::Seatbelt, &ws, &none, &session);
        unsafe {
            match prev { Some(v) => std::env::set_var("DARKMUX_HOME", v), None => std::env::remove_var("DARKMUX_HOME") }
        }
        assert_eq!(docker.unwrap(), Default::default(), "a container's image supplies its own");
        let (got, supplied) = seatbelt.unwrap();
        assert_eq!(supplied, [("node".to_string(), "24.22.3".to_string())].into(), "#3861: the build it picked, undeclared");
        let platform = darkmux_platform::current().node_release_platform().unwrap();
        let node = darkmux_types::config_access::toolchains_dir().join(format!("node-24.22.3-{platform}"));
        assert_eq!(got.read_only, vec![node.clone()]);
        assert_eq!(got.env, vec![("NODE_OPTIONS".to_string(), format!("--require \"{}\"", node.join("darkmux/listen-loopback.cjs").display()))]);
        let want = format!("{}:{}", node.join("bin").display(), darkmux_sandbox::SandboxBackend::default_path(&darkmux_sandbox::SeatbeltBackend).unwrap());
        assert_eq!(got.path.as_deref(), Some(want.as_str()));
    }

    /// Why: #3861.
    #[test]
    fn a_dispatch_whose_sandbox_never_started_used_no_build() {
        let node: crate::managed_toolchain::Supplied = [("node".to_string(), "24.22.3".to_string())].into();
        let silent = darkmux_trajectory::TrajectoryFold::default();
        let mut began = darkmux_trajectory::TrajectoryFold::default();
        began.events = 1;
        for never in [125, 71, -1] {
            assert!(used_builds(&node, never, &silent).is_empty(), "exit {never} with nothing from the runtime");
        }
        for (exit_code, trajectory) in [(0, &silent), (0, &began), (1, &began), (137, &began), (-1, &began)] {
            assert_eq!(used_builds(&node, exit_code, trajectory), node, "exit {exit_code}: the runtime ran");
        }
        let src = include_str!("dispatch_internal.rs");
        assert!(src.contains("runtimes: used_builds(&run.runtimes, exit_code, &trajectory_summary.fold),"));
    }

    #[test]
    #[serial_test::serial]
    fn a_dispatch_toolchain_is_the_lab_workloads_declared_runtimes() {
        use darkmux_sandbox::BackendKind;
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        if !crate::managed_toolchain::PYTHON.pins.iter().any(|p| p.platform == platform) {
            return;
        }
        let ws = tempfile::TempDir::new().unwrap();
        std::fs::write(ws.path().join(".node-version"), "24\n").unwrap();
        let session = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::standalone("n3831").unwrap(), "coder", "1");
        let declared: crate::managed_toolchain::Declarations =
            [("node", "22"), ("python", "3.13")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(dispatch_toolchain(BackendKind::Docker, ws.path(), &declared, &session).unwrap(), Default::default());
        let (got, supplied) = dispatch_toolchain(BackendKind::Seatbelt, ws.path(), &declared, &session).unwrap();
        assert_eq!(supplied.get("node").map(String::as_str), Some("22.23.5"), "{supplied:?}");
        assert_eq!(supplied.get("python").map(String::as_str), Some("3.13.18"), "{supplied:?}");
        let toolchains = darkmux_types::config_access::toolchains_dir();
        let (node, python) = (toolchains.join(format!("node-22.23.5-{platform}")), toolchains.join(format!("python-3.13.18-{platform}")));
        assert_eq!(got.read_only, vec![node.clone(), python.clone()]);
        let path = got.path.unwrap_or_default();
        assert!(path.starts_with(&format!("{}:{}:", node.join("bin").display(), python.join("bin").display())), "{path}");
    }

    #[test]
    #[serial_test::serial]
    fn a_dispatch_sandbox_runs_the_node_its_opts_declare() {
        use darkmux_sandbox::{BackendKind, SandboxBackend, SeatbeltBackend};
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        if !SeatbeltBackend::available() {
            return;
        }
        let root = tempfile::TempDir::new().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let (ws, out) = (root_path.join("ws"), root_path.join("out"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(ws.join(".nvmrc"), "22\n").unwrap();
        let mut opts = dispatch_preflight_probe_opts();
        opts.declared_runtimes = [("node".to_string(), "24".to_string())].into();
        let execution = darkmux_types::execution_id::ExecutionId::mint();
        let mut sink = |_: darkmux_flow::FlowRecord| {};
        let mut bookend = DispatchBookendGuard::new(&mut sink, opts.role_id.clone(), opts.session.clone(), execution.clone(), "m".into(), None, None);
        let ask = ToolchainFor { kind: Ok(BackendKind::Seatbelt), workspace: &ws, model: "m", endpoint: None };
        let (toolchain, _) = container_toolchain(&opts, &execution, ask, &mut bookend, std::time::Instant::now()).unwrap();
        drop(bookend);
        let mut cfg = base_argv_config();
        cfg.workspace = ws.clone();
        cfg.host_out = out;
        cfg.cache_dir = None;
        cfg.inject = false;
        cfg.toolchain = toolchain;
        let mut policy = dispatch_policy_for(&cfg, &SeatbeltBackend);
        policy.name = format!("n3831-dispatch-{}", std::process::id());
        policy.stdin = false;
        policy.entrypoint = Some("/bin/sh".into());
        policy.command = vec!["-c".into(), "node; command -v node".into()];
        policy.workdir = Some(ws.display().to_string());
        let state = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(darkmux_sandbox::seatbelt::STATE_DIR_ENV);
        unsafe { std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path()) };
        let (cmd, _) = SeatbeltBackend.run(&policy);
        let ran = crate::bounded_command::run_bounded(cmd, std::time::Duration::from_secs(60));
        unsafe {
            match prev { Some(v) => std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, v), None => std::env::remove_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV) }
        }
        let crate::bounded_command::Bounded::Finished { stdout, stderr, .. } = ran else { panic!("{ran:?}") };
        let out = String::from_utf8_lossy(&stdout).into_owned();
        let node = darkmux_types::config_access::toolchains_dir().join(format!("node-24.22.3-{platform}/bin/node"));
        assert_eq!(out.lines().next(), Some("v24.22.3"), "{out}{}", String::from_utf8_lossy(&stderr));
        assert_eq!(out.lines().last(), node.to_str(), "{out}");
    }

    #[test]
    #[serial_test::serial]
    fn a_refused_toolchain_ends_the_dispatch_with_its_own_reason() {
        let home = tempfile::TempDir::new().unwrap();
        let ws = home.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join(".nvmrc"), "latest\n").unwrap();
        let prev = std::env::var_os("DARKMUX_HOME");
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let opts = dispatch_preflight_probe_opts();
        let mut terminals = Vec::new();
        for kind in [Err("no sandbox runs here: n3561".to_string()), Ok(darkmux_sandbox::BackendKind::Seatbelt)] {
            let execution = darkmux_types::execution_id::ExecutionId::mint();
            let mut closed: Vec<darkmux_flow::FlowRecord> = Vec::new();
            let err = {
                let mut sink = |r: darkmux_flow::FlowRecord| closed.push(r);
                let mut bookend = DispatchBookendGuard::new(&mut sink, opts.role_id.clone(), opts.session.clone(), execution.clone(), "m".into(), None, None);
                bookend.open(crate::dispatch::build_dispatch_record(
                    darkmux_flow::Level::Info,
                    &opts.role_id,
                    &opts.session,
                    &execution,
                    Some("m"),
                    None,
                    darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()),
                ));
                let ask = ToolchainFor { kind, workspace: &ws, model: "m", endpoint: None };
                container_toolchain(&opts, &execution, ask, &mut bookend, std::time::Instant::now()).unwrap_err()
            };
            let records: Vec<serde_json::Value> = closed.iter().map(|r| serde_json::to_value(r).unwrap()).collect();
            let actions: Vec<&str> = records.iter().filter_map(|r| r["action"].as_str()).collect();
            assert_eq!(actions, ["dispatch.start", "dispatch.error"], "{records:?}");
            assert_eq!(records[1]["payload"]["error"], format!("{err:#}"), "the terminal names the real reason: {}", records[1]);
            terminals.push(format!("{err:#}"));
        }
        unsafe {
            match prev { Some(v) => std::env::set_var("DARKMUX_HOME", v), None => std::env::remove_var("DARKMUX_HOME") }
        }
        assert!(terminals[0].contains("no sandbox runs here: n3561"), "{terminals:?}");
        assert!(terminals[1].contains("cannot read"), "{terminals:?}");
    }

    fn an_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_seatbelt_dispatch_runs_this_executables_runtime_subcommand_by_its_real_path() {
        let root = tempfile::TempDir::new().unwrap();
        let cellar = root.path().join("Cellar/darkmux/9.9.9/bin/darkmux");
        an_executable(&cellar, "old");
        let link = root.path().join("bin/darkmux");
        std::fs::create_dir(root.path().join("bin")).unwrap();
        std::os::unix::fs::symlink(&cellar, &link).unwrap();
        let at_start = executable_at_start(Ok(link.clone()));
        let real = cellar.canonicalize().unwrap();

        for named in [None, Some(std::ffi::OsString::new())] {
            let got = host_runtime(named, &at_start).unwrap();
            assert_eq!((got.program, got.leading_args), (real.clone(), vec!["runtime".to_string()]));
            assert!(got.started_as.is_some(), "this executable is checked again where the command is built");
        }
        let unknown = executable_at_start(Err(std::io::Error::other("no exe")));
        let err = host_runtime(None, &unknown).unwrap_err();
        assert!(format!("{err:#}").contains("finding this darkmux executable"), "{err:#}");
    }

    #[test]
    fn a_relinked_install_keeps_running_the_runtime_this_process_started_from() {
        let root = tempfile::TempDir::new().unwrap();
        let old = root.path().join("Cellar/darkmux/1.0.0/bin/darkmux");
        let new = root.path().join("Cellar/darkmux/2.0.0/bin/darkmux");
        an_executable(&old, "old");
        an_executable(&new, "new build");
        std::fs::create_dir(root.path().join("bin")).unwrap();
        let link = root.path().join("bin/darkmux");
        std::os::unix::fs::symlink(&old, &link).unwrap();
        let at_start = executable_at_start(Ok(link.clone()));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&new, &link).unwrap();

        let got = host_runtime(None, &at_start).unwrap();
        assert_eq!(got.program, old.canonicalize().unwrap(), "the file this process started from, not the new link target");
    }

    #[test]
    fn a_seatbelt_refusal_names_the_setting_and_the_way_back() {
        let root = tempfile::TempDir::new().unwrap();
        let exe = root.path().join("bin/darkmux");
        an_executable(&exe, "darkmux");
        let at_start = executable_at_start(Ok(exe.clone()));
        let way_back = "darkmux config set runtime.sandbox docker";
        for kind in [darkmux_sandbox::BackendKind::Seatbelt, darkmux_sandbox::BackendKind::Landlock] {
            let refusals = [
                host_runtime_for(kind, Some("rust:latest"), None, &at_start, darkmux_sandbox::way_back_to_docker_given(darkmux_sandbox::setting_value(kind), darkmux_types::config_access::Source::Config)).unwrap_err(),
                host_runtime_for(kind, None, None, &executable_at_start(Err(std::io::Error::other("gone"))), darkmux_sandbox::way_back_to_docker_given(darkmux_sandbox::setting_value(kind), darkmux_types::config_access::Source::Config)).unwrap_err(),
                host_runtime_for(kind, None, Some(root.path().join("nope").into_os_string()), &at_start, darkmux_sandbox::way_back_to_docker_given(darkmux_sandbox::setting_value(kind), darkmux_types::config_access::Source::Config)).unwrap_err(),
            ];
            let named = format!("`runtime.sandbox` is `{}`", darkmux_sandbox::setting_value(kind));
            for err in refusals.iter().map(|e| format!("{e:#}")) {
                assert!(err.contains(&named) && err.contains(way_back), "{err}");
                assert!(!err.contains("DARKMUX_SANDBOX=") && !err.contains("cargo build"), "{err}");
            }
            assert!(format!("{:#}", refusals[0]).contains("--image rust:latest"));
            assert_eq!(host_runtime_for(kind, None, None, &at_start, darkmux_sandbox::way_back_to_docker_given(darkmux_sandbox::setting_value(kind), darkmux_types::config_access::Source::Config)).unwrap().program, exe.canonicalize().unwrap());
        }
    }

    #[test]
    fn a_replaced_or_removed_executable_is_refused_with_restart_as_the_remedy() {
        let root = tempfile::TempDir::new().unwrap();
        let exe = root.path().join("bin/darkmux");
        an_executable(&exe, "old");
        let at_start = executable_at_start(Ok(exe.clone()));

        // Replaced by rename: same path, another file of the same size.
        let staged = root.path().join("bin/.darkmux.new");
        an_executable(&staged, "new");
        std::fs::rename(&staged, &exe).unwrap();
        let err = format!("{:#}", host_runtime(None, &at_start).unwrap_err());
        assert!(err.contains("was replaced since this process started") && err.contains("Restart this darkmux process"), "{err}");

        std::fs::remove_file(&exe).unwrap();
        let err = format!("{:#}", host_runtime(None, &at_start).unwrap_err());
        assert!(err.contains("was replaced since this process started") && err.contains("Restart this darkmux process"), "{err}");
    }

    fn ino_len_mtime(path: &Path) -> (u64, u64, std::time::SystemTime) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).unwrap();
        (m.ino(), m.len(), m.modified().unwrap())
    }

    fn set_mtime(path: &Path, when: std::time::SystemTime) {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
    }

    fn assert_replaced(err: anyhow::Error) {
        let err = format!("{err:#}");
        assert!(err.contains("was replaced since this process started") && err.contains("Restart this darkmux process"), "{err}");
    }

    /// (#3112) A Homebrew bottle's files keep the bottle's build time, so a reinstall can differ only in inode.
    #[test]
    fn a_replacement_differing_only_in_inode_is_refused() {
        let root = tempfile::TempDir::new().unwrap();
        let exe = root.path().join("bin/darkmux");
        an_executable(&exe, "old");
        let at_start = executable_at_start(Ok(exe.clone()));
        let (ino, len, mtime) = ino_len_mtime(&exe);
        let staged = root.path().join("bin/.darkmux.new");
        an_executable(&staged, "new");
        set_mtime(&staged, mtime);
        std::fs::rename(&staged, &exe).unwrap();
        let (ino2, len2, mtime2) = ino_len_mtime(&exe);
        assert!(ino2 != ino && len2 == len && mtime2 == mtime, "the fixture differs in the inode alone");
        assert_replaced(host_runtime(None, &at_start).unwrap_err());
    }

    /// (#3112) macOS `cp new dst` keeps the destination's inode.
    #[test]
    fn an_in_place_rewrite_differing_only_in_size_is_refused() {
        let root = tempfile::TempDir::new().unwrap();
        let exe = root.path().join("bin/darkmux");
        an_executable(&exe, "old");
        let at_start = executable_at_start(Ok(exe.clone()));
        let (ino, len, mtime) = ino_len_mtime(&exe);
        std::fs::write(&exe, "a longer build").unwrap();
        set_mtime(&exe, mtime);
        let (ino2, len2, mtime2) = ino_len_mtime(&exe);
        assert!(ino2 == ino && len2 != len && mtime2 == mtime, "the fixture differs in the size alone");
        assert_replaced(host_runtime(None, &at_start).unwrap_err());
    }

    #[test]
    fn an_in_place_rewrite_differing_only_in_mtime_is_refused() {
        let root = tempfile::TempDir::new().unwrap();
        let exe = root.path().join("bin/darkmux");
        an_executable(&exe, "old");
        let at_start = executable_at_start(Ok(exe.clone()));
        let (ino, len, mtime) = ino_len_mtime(&exe);
        std::fs::write(&exe, "new").unwrap();
        set_mtime(&exe, mtime + std::time::Duration::from_secs(5));
        let (ino2, len2, mtime2) = ino_len_mtime(&exe);
        assert!(ino2 == ino && len2 == len && mtime2 != mtime, "the fixture differs in the mtime alone");
        assert_replaced(host_runtime(None, &at_start).unwrap_err());
    }

    #[test]
    fn a_replacement_after_the_early_check_is_refused_where_the_command_is_built() {
        let root = tempfile::TempDir::new().unwrap();
        let exe = root.path().join("bin/darkmux");
        an_executable(&exe, "old");
        let at_start = executable_at_start(Ok(exe.clone()));
        let host = host_runtime(None, &at_start).expect("the early check passes");
        let image = RuntimeImage {
            inject: true,
            darkmux_image: crate::runtime_image::ResolvedImage { reference: "r".into(), id: "r".into() },
            image: "i".into(),
            run_image: "host".into(),
            host_runtime: Some(host),
            kind: darkmux_sandbox::BackendKind::Seatbelt,
        };
        assert!(runtime_program(&image).is_ok(), "unchanged, the command is built");
        let staged = root.path().join("bin/.darkmux.new");
        an_executable(&staged, "new");
        std::fs::rename(&staged, &exe).unwrap();
        assert_replaced(runtime_program(&image).unwrap_err());
    }

    #[test]
    fn the_sandbox_runtime_override_runs_a_standalone_runtime_or_is_refused() {
        let root = tempfile::TempDir::new().unwrap();
        let standalone = root.path().join("rt/darkmux-runtime");
        an_executable(&standalone, "");
        let at_start = executable_at_start(Ok(root.path().join("darkmux")));
        let relative = standalone.strip_prefix(std::env::current_dir().unwrap()).map(Path::to_path_buf).unwrap_or_else(|_| {
            pathdiff_to(&std::env::current_dir().unwrap(), &standalone)
        });
        assert!(relative.is_relative(), "{}", relative.display());
        let got = host_runtime(Some(relative.into_os_string()), &at_start).unwrap();
        assert_eq!(got, HostRuntime { program: standalone.canonicalize().unwrap(), leading_args: Vec::new(), started_as: None });

        let plain = root.path().join("not-executable");
        std::fs::write(&plain, "").unwrap();
        for refused in [root.path().join("nope"), root.path().join("rt"), plain] {
            let err = format!("{:#}", host_runtime(Some(refused.clone().into_os_string()), &at_start).unwrap_err());
            assert!(err.contains("DARKMUX_SANDBOX_RUNTIME=") && err.contains("not an executable file"), "{}: {err}", refused.display());
        }
    }

    fn pathdiff_to(from: &Path, to: &Path) -> PathBuf {
        let from: Vec<_> = from.components().collect();
        let to: Vec<_> = to.components().collect();
        let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
        let mut rel = PathBuf::new();
        for _ in common..from.len() {
            rel.push("..");
        }
        for c in &to[common..] {
            rel.push(c);
        }
        rel
    }

    #[test]
    fn a_host_runtime_reaches_the_config_with_its_leading_arguments() {
        let image = |host_runtime: Option<HostRuntime>| RuntimeImage {
            inject: host_runtime.is_some(),
            darkmux_image: crate::runtime_image::ResolvedImage { reference: "r".into(), id: "r".into() },
            image: "i".into(),
            run_image: "i".into(),
            kind: if host_runtime.is_some() { darkmux_sandbox::BackendKind::Seatbelt } else { darkmux_sandbox::BackendKind::Docker },
            host_runtime,
        };
        let host = HostRuntime { program: PathBuf::from("/real/darkmux"), leading_args: vec!["runtime".to_string()], started_as: None };
        assert_eq!(
            runtime_program(&image(Some(host))).unwrap(),
            (Some(PathBuf::from("/real/darkmux")), vec!["runtime".to_string()])
        );
        assert_eq!(runtime_program(&image(None)).unwrap(), (None, Vec::new()));
    }

    #[test]
    fn the_seatbelt_policy_runs_the_runtime_subcommand_then_the_runtimes_own_arguments() {
        use darkmux_sandbox::SeatbeltBackend;
        let root = tempfile::TempDir::new().unwrap();
        for d in ["ws", "out"] {
            std::fs::create_dir(root.path().join(d)).unwrap();
        }
        std::fs::write(root.path().join("darkmux"), "").unwrap();
        let mut cfg = argv_config_with_base_url(None);
        cfg.workspace = root.path().join("ws");
        cfg.host_out = root.path().join("out");
        cfg.inject = true;
        cfg.runtime_binary = Some(root.path().join("darkmux"));
        let standalone = dispatch_policy_for(&cfg, &SeatbeltBackend);
        assert_eq!(standalone.command.first().map(String::as_str), Some("run"));

        cfg.runtime_leading_args = vec!["runtime".to_string()];
        let linked = dispatch_policy_for(&cfg, &SeatbeltBackend);
        let exe = root.path().join("darkmux").canonicalize().unwrap().display().to_string();
        assert_eq!(linked.entrypoint, Some(exe));
        assert_eq!(linked.command[0], "runtime");
        assert_eq!(linked.command[1..], standalone.command[..], "after the subcommand, the standalone runtime's arguments");
    }

    #[test]
    fn the_dispatch_spawns_the_backends_own_command() {
        let root = tempfile::TempDir::new().unwrap();
        for d in ["ws", "out"] {
            std::fs::create_dir(root.path().join(d)).unwrap();
        }
        let mut cfg = argv_config_with_base_url(None);
        cfg.workspace = root.path().join("ws");
        cfg.host_out = root.path().join("out");
        let (cmd, _) = container_command(&cfg, &darkmux_sandbox::SeatbeltBackend);
        let envs = darkmux_sandbox::SeatbeltBackend::program_environment(&cmd);
        let ws = root.path().join("ws").canonicalize().unwrap().display().to_string();
        assert!(envs.contains(&("DARKMUX_RUNTIME_WORKSPACE".to_string(), ws)), "{envs:?}");
        assert!(!envs.iter().any(|(k, _)| k == "CARGO_PKG_NAME"), "the host's environment rode along: {envs:?}");
    }

    #[test]
    fn only_a_sandbox_with_its_own_loopback_rewrites_this_machine() {
        use darkmux_sandbox::BackendKind;
        let url = "http://127.0.0.1:1234/v1";
        assert_eq!(url_for(url, BackendKind::Seatbelt), url);
        assert_eq!(url_for(url, BackendKind::Landlock), url);
        assert_eq!(url_for(url, BackendKind::Docker), "http://host.docker.internal:1234/v1");
    }

    #[test]
    #[serial]
    fn sandbox_urls_follow_the_resolved_backend_not_the_setting() {
        use darkmux_sandbox::BackendKind;
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let keys = [darkmux_sandbox::SANDBOX_ENV, "DARKMUX_LMSTUDIO_URL"];
        let saved: Vec<(&str, Option<std::ffi::OsString>)> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        // SAFETY: #[serial]; restored below.
        unsafe {
            std::env::set_var(darkmux_sandbox::SANDBOX_ENV, "docker");
            std::env::set_var("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:1234");
        }
        let base = container_lmstudio_base_url(None, BackendKind::Seatbelt).ok();
        let pm = darkmux_types::ProfileModel::hosted_for_test("m", None, serde_json::json!({ "url": "http://127.0.0.1:8080/v1" }));
        let brain = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let (chat_url, _) = agentic_brain_flags(Some(&brain), BackendKind::Seatbelt);
        let mut reg: darkmux_types::ProfileRegistry = serde_json::from_str(
            r#"{"profiles":{},"endpoints":{"mlx":{"url":"http://127.0.0.1:8081/v1"}},
                "internal":{"utility":{"id":"mlx-util","n_ctx":16384,"endpoint":"mlx"}}}"#,
        )
        .unwrap();
        reg.materialize_endpoints();
        let utility = crate::target::utility_target_in(&reg).unwrap().unwrap();
        let mut compaction = crate::dispatch::CompactionDispatchArgs { compactor_model: Some("mlx-util".into()), ..Default::default() };
        prepare_unmanaged_compactor(&mut compaction, &utility, BackendKind::Seatbelt).unwrap();
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(base.as_deref(), Some("http://127.0.0.1:1234/v1"));
        assert_eq!(chat_url.as_deref(), Some("http://127.0.0.1:8080/v1/chat/completions"));
        assert_eq!(compaction.compactor_chat_url.as_deref(), Some("http://127.0.0.1:8081/v1/chat/completions"));
    }

    #[test]
    #[serial]
    fn a_callers_refused_read_is_the_dispatchs_refusal_not_a_second_read() {
        let mut opts = dispatch_preflight_probe_opts();
        opts.sandbox = Some(Err("the caller's read: `runtime.sandbox` is `podman`".into()));
        let prev = std::env::var_os(darkmux_sandbox::SANDBOX_ENV);
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var(darkmux_sandbox::SANDBOX_ENV, "docker") };
        let refused = dispatch_sandbox(&opts).map(|s| s.kind);
        opts.sandbox = Some(Ok(darkmux_sandbox::Selection { kind: darkmux_sandbox::BackendKind::Seatbelt, source: darkmux_types::config_access::Source::Config }));
        let carried = dispatch_sandbox(&opts).map(|s| s.kind);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(darkmux_sandbox::SANDBOX_ENV, v),
                None => std::env::remove_var(darkmux_sandbox::SANDBOX_ENV),
            }
        }
        assert!(refused.unwrap_err().to_string().contains("the caller's read"));
        assert_eq!(carried.unwrap(), darkmux_sandbox::BackendKind::Seatbelt);
    }

    #[test]
    fn a_container_dispatch_launches_in_the_backend_it_resolved() {
        let dispatch = include_str!("dispatch_internal.rs");
        assert!(dispatch.contains("spawn_container(&argv_config, run_backend(&run.image), opts.max_turns_override)?"));
    }

    #[test]
    fn a_remote_origin_dispatch_mounts_no_shared_cache() {
        assert!(crate::dispatch_internal::shared_cache_dir_for(Some("laptop")).is_none());
        assert!(crate::dispatch_internal::shared_cache_dir_for(None).is_some());
        let mut cfg = argv_config_with_base_url(None);
        let local = build_docker_run_argv(&cfg).join(" ");
        assert!(local.contains(":/darkmux-cache") && local.contains("CARGO_HOME=/darkmux-cache/cargo"), "{local}");
        cfg.cache_dir = crate::dispatch_internal::shared_cache_dir_for(Some("laptop"));
        let remote = build_docker_run_argv(&cfg).join(" ");
        assert!(!remote.contains("darkmux-cache"), "{remote}");
    }

    /// (#3275) Docker Engine on Linux does not define `host.docker.internal` (Docker Desktop does).
    #[test]
    fn host_gateway_mapping_follows_the_platforms_answer() {
        use darkmux_platform::{ContainerHostAccess, ContainerUser, FakePlatform, Platform};
        let fake = |access| FakePlatform { container_host_access: access, container_user: ContainerUser::Image, ..FakePlatform::default() };
        let flag = "--add-host=host.docker.internal:host-gateway".to_string();
        let mut cfg = argv_config_with_base_url(None);

        cfg.container_host_access = fake(ContainerHostAccess::Builtin).container_host_access();
        assert!(!build_docker_run_argv(&cfg).contains(&flag), "Builtin adds nothing");

        cfg.container_host_access = fake(ContainerHostAccess::HostGateway).container_host_access();
        let argv = build_docker_run_argv(&cfg);
        let at = argv.iter().position(|a| *a == flag).expect("HostGateway adds the mapping");
        let fence = argv.iter().position(|a| a == "--").expect("-- fence");
        assert!(at < fence, "must be a docker-run option, not a runtime arg: {argv:?}");
    }

    /// (#3275) The image's home belongs to its own uid, so a host user gets a HOME it can write.
    #[test]
    fn container_user_follows_the_resolved_answer() {
        use darkmux_platform::ContainerUser;
        let mut cfg = argv_config_with_base_url(None);
        let image = build_docker_run_argv(&cfg);
        assert!(!image.iter().any(|a| a.starts_with("--user")), "Image adds no --user: {image:?}");
        assert!(!image.iter().any(|a| a == "HOME=/tmp"), "Image keeps the image's HOME");

        cfg.container_user = ContainerUser::Host { uid: 1001, gid: Some(1002) };
        let argv = build_docker_run_argv(&cfg);
        let fence = argv.iter().position(|a| a == "--").expect("-- fence");
        let user = argv.iter().position(|a| a == "--user=1001:1002").expect("--user for a host user");
        let home = argv.iter().position(|a| a == "HOME=/tmp").expect("a writable HOME");
        assert_eq!(argv[home - 1], "-e");
        assert!(user < fence && home < fence, "docker-run options, not runtime args: {argv:?}");
    }

    #[test]
    fn an_override_wins_over_the_platform_and_a_bad_one_refuses() {
        use crate::dispatch_internal::resolve_container_user;
        use darkmux_platform::{ContainerHostAccess, ContainerUser, FakePlatform};
        let linux_like = FakePlatform {
            container_host_access: ContainerHostAccess::HostGateway,
            container_user: ContainerUser::Host { uid: 1001, gid: Some(1001) },
            ..FakePlatform::default()
        };
        assert_eq!(resolve_container_user(None, &linux_like).unwrap(), ContainerUser::Host { uid: 1001, gid: Some(1001) });
        assert_eq!(resolve_container_user(Some("image"), &linux_like).unwrap(), ContainerUser::Image);
        assert_eq!(resolve_container_user(Some("1000"), &linux_like).unwrap(), ContainerUser::Host { uid: 1000, gid: None });
        let err = resolve_container_user(Some("root"), &linux_like).unwrap_err().to_string();
        assert!(err.contains("runtime.container_user") && err.contains("DARKMUX_CONTAINER_USER"), "{err}");
    }

    fn base_url_flag(argv: &[String]) -> Option<String> {
        argv.iter()
            .position(|a| a == "--base-url")
            .and_then(|i| argv.get(i + 1).cloned())
    }

    fn container_argv_base_url_for_env(configured: &str, override_url: Option<&str>) -> Option<String> {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let prev = std::env::var_os("DARKMUX_LMSTUDIO_URL");
        // SAFETY: caller holds #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", configured) };
        let resolved = container_lmstudio_base_url(override_url, darkmux_sandbox::BackendKind::Docker).ok();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
        base_url_flag(&build_docker_run_argv(&argv_config_with_base_url(resolved)))
    }

    #[test]
    #[serial]
    fn container_argv_carries_the_configured_lmstudio_port_translated_for_docker() {
        assert_eq!(
            container_argv_base_url_for_env("http://localhost:4321", None).as_deref(),
            Some("http://host.docker.internal:4321/v1"),
            "a non-default lmstudio_url must reach the container's --base-url (#2904)"
        );
    }

    #[test]
    #[serial]
    fn container_base_url_reads_the_config_json_tier_too() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let prev = std::env::var_os("DARKMUX_LMSTUDIO_URL");
        unsafe { std::env::remove_var("DARKMUX_LMSTUDIO_URL") };
        let cfg = darkmux_types::config::DarkmuxConfig {
            lmstudio_url: Some("http://127.0.0.1:5555/".to_string()),
            ..Default::default()
        };
        let resolved = {
            let _guard = darkmux_types::config_access::set_config_for_test(cfg);
            container_lmstudio_base_url(None, darkmux_sandbox::BackendKind::Docker).ok()
        };
        if let Some(v) = prev {
            unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", v) };
        }
        assert_eq!(resolved.as_deref(), Some("http://host.docker.internal:5555/v1"));
    }

    #[test]
    #[serial]
    fn container_base_url_is_the_same_with_or_without_a_v1_suffix() {
        for configured in [
            "http://localhost:4321",
            "http://localhost:4321/",
            "http://localhost:4321/v1",
            "http://localhost:4321/v1/",
        ] {
            assert_eq!(
                container_argv_base_url_for_env(configured, None).as_deref(),
                Some("http://host.docker.internal:4321/v1"),
                "configured {configured:?}"
            );
        }
    }

    #[test]
    #[serial]
    fn container_base_url_translates_every_loopback_spelling() {
        for (configured, want) in [
            ("http://localhost:1234", "http://host.docker.internal:1234/v1"),
            ("http://127.0.0.1:1234", "http://host.docker.internal:1234/v1"),
            ("http://[::1]:1234", "http://host.docker.internal:1234/v1"),
            ("http://LOCALHOST", "http://host.docker.internal/v1"),
            ("http://0.0.0.0:1234", "http://host.docker.internal:1234/v1"),
            ("http://127.0.0.2:1234", "http://host.docker.internal:1234/v1"),
            ("http://127.255.0.9:4321/v1", "http://host.docker.internal:4321/v1"),
            ("http://[0:0:0:0:0:0:0:1]:1234", "http://host.docker.internal:1234/v1"),
            ("http://[::]:1234", "http://host.docker.internal:1234/v1"),
            ("https://Localhost:8443", "https://host.docker.internal:8443/v1"),
        ] {
            assert_eq!(
                container_argv_base_url_for_env(configured, None).as_deref(),
                Some(want),
                "configured {configured:?}"
            );
        }
    }

    #[test]
    #[serial]
    fn container_base_url_keeps_userinfo_while_rewriting_a_loopback_host() {
        for (configured, want) in [
            ("http://user@localhost:4321", "http://user@host.docker.internal:4321/v1"),
            ("http://user:pw@127.0.0.1:4321", "http://user:pw@host.docker.internal:4321/v1"),
            ("http://user@192.168.1.5:4321", "http://user@192.168.1.5:4321/v1"),
            // A userinfo that merely looks like a loopback host is not the host.
            ("http://localhost@192.168.1.5:4321", "http://localhost@192.168.1.5:4321/v1"),
        ] {
            assert_eq!(
                container_argv_base_url_for_env(configured, None).as_deref(),
                Some(want),
                "configured {configured:?}"
            );
        }
    }

    #[test]
    #[serial]
    fn container_base_url_without_a_scheme_refuses_the_dispatch_naming_the_form() {
        use darkmux_sandbox::BackendKind;
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let prev = std::env::var_os("DARKMUX_LMSTUDIO_URL");
        let mut refusals = Vec::new();
        for configured in ["localhost:4321", "192.168.1.5:4321/v1"] {
            // SAFETY: #[serial]; restored below.
            unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", configured) };
            for kind in [BackendKind::Docker, BackendKind::Seatbelt, BackendKind::Landlock] {
                refusals.push((configured, kind, container_lmstudio_base_url(None, kind)));
            }
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
        for (configured, kind, got) in refusals {
            let err = got.expect_err(&format!("{configured:?} under {kind:?} is refused")).to_string();
            assert!(err.contains("DARKMUX_LMSTUDIO_URL") && err.contains("`http://localhost:1234`"), "{err}");
            assert!(!err.contains("container"), "{err}");
        }
    }

    #[test]
    #[serial]
    fn container_base_url_passes_a_non_loopback_host_through() {
        for (configured, want) in [
            ("http://192.168.1.5:4321", "http://192.168.1.5:4321/v1"),
            ("https://models.example.com:8443/v1", "https://models.example.com:8443/v1"),
            // A host that merely contains a loopback spelling is not loopback.
            ("http://localhost.example.com:1234", "http://localhost.example.com:1234/v1"),
        ] {
            assert_eq!(
                container_argv_base_url_for_env(configured, None).as_deref(),
                Some(want),
                "configured {configured:?}"
            );
        }
    }

    #[test]
    #[serial]
    fn container_base_url_mock_override_wins_verbatim() {
        assert_eq!(
            container_argv_base_url_for_env("http://localhost:4321", Some("http://127.0.0.1:1/v1")).as_deref(),
            Some("http://127.0.0.1:1/v1"),
            "the mock-model harness override must beat the configured URL, untranslated"
        );
    }

    #[test]
    fn build_docker_run_argv_minimal_dispatch_no_injection() {
        let config = DockerRunConfig {
            host_identity: None,
            output_schema: None,
            container_name: "darkmux-dispatch-min".to_string(),
            workspace: PathBuf::from("/tmp/ws"),
            host_out: PathBuf::from("/tmp/out"),
            mod_attachment_mounts: Vec::new(),
            inject: false,
            runtime_binary: None,
            runtime_leading_args: Vec::new(),
            image: "darkmux-runtime:latest".to_string(),
            role_id: "test-role".to_string(),
            execution: darkmux_types::execution_id::ExecutionId::parse("exec-test").unwrap(),
            model: "default-model".to_string(),
            system_prompt: "Basic role.".to_string(),
            message: "Hello world".to_string(),
            json: false,
            allowed_tools: None,
            compaction: crate::dispatch::CompactionDispatchArgs::default(),
            feedback_templates: serde_json::Value::Null,
            cache_dir: Some(PathBuf::from("/tmp/cache")),
            // (#1548) The runtime reads only `0`, `off`, `false` and `no` as off, so the off form is the fragile one.
            feedback_injection: false,
            turn_delay_ms: 0,
            detection_policy: darkmux_types::config::DetectionPolicy::Conclude,
            inactivity_timeout_seconds: 600,
            inactivity_timeout_seconds_source: crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::BuiltIn,
            ),
            max_pause_ms_env: None,
            remote_chat_url: None,
            remote_needs_auth: false,
            compactor_needs_auth: false,
            dialect: None,
            assistant_prefill: None,
            base_url_override: None,
            workspace_read_only: false,
            workdir_git_read_only: None,
            resume_checkpoint: false,
            container_host_access: darkmux_platform::ContainerHostAccess::Builtin,
            container_user: darkmux_platform::ContainerUser::Image,
            toolchain: Default::default(),
        };

        let argv = build_docker_run_argv(&config);

        assert!(
            argv.contains(&"DARKMUX_FEEDBACK_INJECTION=false".to_string()),
            "the OFF state must be forwarded verbatim: the runtime only honors \
             `0|off|false|no`, so any other rendering silently re-enables it: {argv:?}"
        );

        assert!(
            argv.contains(&"DARKMUX_TURN_DELAY_MS=0".to_string()),
            "the unconfigured (0) turn-delay must still be forwarded verbatim: {argv:?}"
        );

        assert!(
            argv.contains(&"DARKMUX_INACTIVITY_TIMEOUT_SECONDS=600".to_string()),
            "the resolved inactivity timeout must be forwarded verbatim: {argv:?}"
        );

        assert!(
            !argv.contains(&"--json".to_string()),
            "minimal dispatch should NOT have --json"
        );
        assert!(
            !argv.iter().any(|a| a.starts_with("--allowed-tools")),
            "minimal dispatch should NOT have --allowed-tools"
        );
        assert!(
            !argv.iter().any(|a| a.starts_with("--compact")),
            "minimal dispatch should NOT have --compact-* flags"
        );
        assert!(
            !argv.iter().any(|a| a.starts_with("--compactor-model")),
            "minimal dispatch should NOT have --compactor-model"
        );
        assert!(
            !argv.iter().any(|a| a.starts_with("--context-window")),
            "minimal dispatch should NOT have --context-window"
        );

        assert!(argv.contains(&format!("--cap-drop={}", DOCKER_CAP_DROP)));
        assert!(argv.contains(&format!("--security-opt={}", DOCKER_SECURITY_OPT)));
        assert!(argv.contains(&format!("--pids-limit={}", DOCKER_PIDS_LIMIT)));
        assert!(argv.contains(&format!("--memory={}", darkmux_types::config_access::SANDBOX_MEMORY_DEFAULT)));
        assert!(argv.contains(&"--init".to_string()));

        assert!(
            !argv.iter().any(|a| a.contains("/darkmux-runtime:ro")),
            "minimal dispatch should NOT have runtime binary mount"
        );

        let dash_idx = argv.iter().position(|a| *a == "--").unwrap();
        assert_eq!(argv[dash_idx + 1], "darkmux-runtime:latest");
        assert_eq!(argv[dash_idx + 2], "run");

        assert!(
            !argv.iter().any(|a| a == "--response-schema"),
            "absent output_schema must NOT emit --response-schema"
        );
    }

    #[test]
    fn build_docker_run_argv_output_schema_emits_response_schema_flag() {
        let schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "verdict": { "type": "string" } },
            "required": ["verdict"]
        });
        let config = DockerRunConfig {
            host_identity: None,
            output_schema: Some(schema.clone()),
            container_name: "darkmux-dispatch-schema".to_string(),
            workspace: PathBuf::from("/tmp/ws"),
            host_out: PathBuf::from("/tmp/out"),
            mod_attachment_mounts: Vec::new(),
            inject: false,
            runtime_binary: None,
            runtime_leading_args: Vec::new(),
            image: "darkmux-runtime:latest".to_string(),
            role_id: "test-role".to_string(),
            execution: darkmux_types::execution_id::ExecutionId::parse("exec-test").unwrap(),
            model: "default-model".to_string(),
            system_prompt: "Tool-less reviewer.".to_string(),
            message: "Review this.".to_string(),
            json: true,
            allowed_tools: None,
            compaction: crate::dispatch::CompactionDispatchArgs::default(),
            feedback_templates: serde_json::Value::Null,
            cache_dir: Some(PathBuf::from("/tmp/cache")),
            feedback_injection: true,
            turn_delay_ms: 0,
            detection_policy: darkmux_types::config::DetectionPolicy::Conclude,
            inactivity_timeout_seconds: 600,
            inactivity_timeout_seconds_source: crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::BuiltIn,
            ),
            max_pause_ms_env: None,
            remote_chat_url: None,
            remote_needs_auth: false,
            compactor_needs_auth: false,
            dialect: None,
            assistant_prefill: None,
            base_url_override: None,
            workspace_read_only: false,
            workdir_git_read_only: None,
            resume_checkpoint: false,
            container_host_access: darkmux_platform::ContainerHostAccess::Builtin,
            container_user: darkmux_platform::ContainerUser::Image,
            toolchain: Default::default(),
        };

        let argv = build_docker_run_argv(&config);

        let idx = argv
            .iter()
            .position(|a| a == "--response-schema")
            .expect("Some(output_schema) must emit --response-schema");
        let value = &argv[idx + 1];
        let parsed: serde_json::Value =
            serde_json::from_str(value).expect("--response-schema value must be valid JSON");
        assert_eq!(parsed, schema, "schema must round-trip through argv intact");
    }


    /// (#3112) Options as a sorted set (their order is Docker's business); `-v` mounts and `-e` environment
    /// stay in order, since a later one wins.
    fn as_docker_reads_it(argv: &[String]) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
        assert_eq!(argv[..2], ["docker", "run"]);
        let image_at = argv.iter().position(|a| a == &base_argv_config().image).expect("the image");
        let (mut options, mut mounts, mut env) = (Vec::new(), Vec::new(), Vec::new());
        let mut it = argv[2..image_at].iter().filter(|a| *a != "--");
        while let Some(a) = it.next() {
            match a.as_str() {
                "-v" => mounts.push(it.next().unwrap().clone()),
                "-e" => env.push(it.next().unwrap().clone()),
                "--name" | "--label" | "--entrypoint" | "-w" => options.push(format!("{a} {}", it.next().unwrap())),
                _ => options.push(a.clone()),
            }
        }
        options.sort();
        (options, mounts, env, argv[image_at..].to_vec())
    }

    fn every_option_argv_config() -> DockerRunConfig {
        DockerRunConfig {
            host_identity: Some(crate::orphan_reaper::HostIdentity {
                pid: 42,
                start: 4200,
                machine: "MACHINE-A".into(),
                pid_ns: "pid:9".into(),
            }),
            mod_attachment_mounts: vec![(PathBuf::from("/tmp/mods/m1"), "/darkmux-mods/m1".to_string())],
            inject: true,
            runtime_binary: Some(PathBuf::from("/tmp/rt/darkmux-runtime")),
            runtime_leading_args: Vec::new(),
            cache_dir: Some(PathBuf::from("/tmp/cache")),
            max_pause_ms_env: Some(250),
            remote_needs_auth: true,
            workspace_read_only: true,
            workdir_git_read_only: Some(PathBuf::from("/tmp/ws/.git")),
            container_host_access: darkmux_platform::ContainerHostAccess::HostGateway,
            container_user: darkmux_platform::ContainerUser::Host { uid: 501, gid: Some(20) },
            ..base_argv_config()
        }
    }

    #[test]
    fn a_dispatch_container_is_run_with_exactly_these_options() {
        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let env = |extra: &[&str]| {
            let mut e = strings(&[
                "CARGO_HOME=/darkmux-cache/cargo",
                "npm_config_cache=/darkmux-cache/npm",
                "PIP_CACHE_DIR=/darkmux-cache/pip",
                "DARKMUX_FEEDBACK_INJECTION=true",
                "DARKMUX_TURN_DELAY_MS=0",
                "DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY=conclude",
                "DARKMUX_INACTIVITY_TIMEOUT_SECONDS=600",
                "DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE=built-in",
            ]);
            e.extend(strings(extra));
            e
        };
        let tail = strings(&[
            "darkmux-runtime:latest", "run", "--model", "m", "--role-id", "test-role", "--execution-id", "exec-test",
            "--system", "role", "--prompt-file", "/darkmux-out/.prompt.txt",
        ]);
        let hardening = ["--cap-drop=ALL", "--init", "--memory=4g", "--name darkmux-edge", "--pids-limit=512", "--rm",
            "--security-opt=no-new-privileges"];

        let bare = build_docker_run_argv(&base_argv_config());
        assert_eq!(
            as_docker_reads_it(&bare),
            (
                strings(&hardening),
                strings(&["/tmp/ws:/workspace", "/tmp/out:/darkmux-out", "/tmp/cache:/darkmux-cache"]),
                env(&[]),
                tail.clone()
            )
        );

        let every = build_docker_run_argv(&every_option_argv_config());
        let mut options = strings(&hardening);
        options.extend(strings(&[
            "--add-host=host.docker.internal:host-gateway",
            "--entrypoint /darkmux-runtime",
            "--label darkmux.dispatch.host-machine=MACHINE-A",
            "--label darkmux.dispatch.host-pid-ns=pid:9",
            "--label darkmux.dispatch.host-pid=42",
            "--label darkmux.dispatch.host-start=4200",
            "--user=501:20",
            "-i",
        ]));
        options.sort();
        assert_eq!(
            as_docker_reads_it(&every),
            (
                options,
                strings(&[
                    "/tmp/ws:/workspace:ro",
                    "/tmp/out:/darkmux-out",
                    "/tmp/ws/.git:/workspace/.git:ro",
                    "/tmp/mods/m1:/darkmux-mods/m1:ro",
                    "/tmp/cache:/darkmux-cache",
                    "/tmp/rt/darkmux-runtime:/darkmux-runtime:ro",
                ]),
                env(&["DARKMUX_MAX_PAUSE_MS=250", "HOME=/tmp"]),
                tail
            )
        );
        for argv in [&bare, &every] {
            let image_at = argv.iter().position(|a| a == "darkmux-runtime:latest").unwrap();
            assert_eq!(argv[image_at - 1], "--", "the image is fenced from the options (#907)");
            assert_eq!(argv.iter().filter(|a| *a == "--").count(), 1);
        }
    }

    fn base_argv_config() -> DockerRunConfig {
        DockerRunConfig {
            host_identity: None,
            output_schema: None,
            container_name: "darkmux-edge".to_string(),
            workspace: PathBuf::from("/tmp/ws"),
            host_out: PathBuf::from("/tmp/out"),
            mod_attachment_mounts: Vec::new(),
            inject: false,
            runtime_binary: None,
            runtime_leading_args: Vec::new(),
            image: "darkmux-runtime:latest".to_string(),
            role_id: "test-role".to_string(),
            execution: darkmux_types::execution_id::ExecutionId::parse("exec-test").unwrap(),
            model: "m".to_string(),
            system_prompt: "role".to_string(),
            message: "msg".to_string(),
            json: false,
            allowed_tools: None,
            compaction: crate::dispatch::CompactionDispatchArgs::default(),
            feedback_templates: serde_json::Value::Null,
            cache_dir: Some(PathBuf::from("/tmp/cache")),
            feedback_injection: true,
            turn_delay_ms: 0,
            detection_policy: darkmux_types::config::DetectionPolicy::Conclude,
            inactivity_timeout_seconds: 600,
            inactivity_timeout_seconds_source: crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::BuiltIn,
            ),
            max_pause_ms_env: None,
            remote_chat_url: None,
            remote_needs_auth: false,
            compactor_needs_auth: false,
            dialect: None,
            assistant_prefill: None,
            base_url_override: None,
            workspace_read_only: false,
            workdir_git_read_only: None,
            resume_checkpoint: false,
            container_host_access: darkmux_platform::ContainerHostAccess::Builtin,
            container_user: darkmux_platform::ContainerUser::Image,
            toolchain: Default::default(),
        }
    }

    #[test]
    fn build_docker_run_argv_labels_the_container_with_its_host() {
        let mut config = base_argv_config();
        config.host_identity =
            Some(crate::orphan_reaper::HostIdentity { pid: 42, start: 4200, machine: "MACHINE-A".into(), pid_ns: "pid:9".into() });
        let argv = build_docker_run_argv(&config);
        let fence = argv.iter().position(|a| a == "--").expect("image fence");
        for label in ["darkmux.dispatch.host-pid=42", "darkmux.dispatch.host-start=4200", "darkmux.dispatch.host-machine=MACHINE-A", "darkmux.dispatch.host-pid-ns=pid:9"] {
            let at = argv.iter().position(|a| a == label).unwrap_or_else(|| panic!("{label} missing: {argv:?}"));
            assert_eq!(argv[at - 1], "--label");
            assert!(at < fence, "{label} must be a docker option, not a runtime arg");
        }
        assert!(!build_docker_run_argv(&base_argv_config()).iter().any(|a| a == "--label"), "no host, no labels");
    }

    /// `cli` is the exact token `runtime/src/bounds.rs`'s `BoundSource::from_cli_str` parses. Why: #2480.
    #[test]
    fn build_docker_run_argv_forwards_the_cli_tier_for_a_timeout_override() {
        let mut config = base_argv_config();
        config.inactivity_timeout_seconds = 45;
        config.inactivity_timeout_seconds_source =
            crate::dispatch_internal::InactivityBudgetSource::Cli;
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "-e" && w[1] == "DARKMUX_INACTIVITY_TIMEOUT_SECONDS=45"),
            "expected the overridden budget on the wire: {argv:?}"
        );
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "-e" && w[1] == "DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE=cli"),
            "expected the `cli` tier on the wire, not a borrowed `env`: {argv:?}"
        );
    }

    #[test]
    fn build_docker_run_argv_appends_ro_to_workspace_mount_when_read_only() {
        let mut config = base_argv_config();
        config.workspace_read_only = true;
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.windows(2).any(|w| w[0] == "-v" && w[1] == "/tmp/ws:/workspace:ro"),
            "expected -v /tmp/ws:/workspace:ro in argv: {argv:?}"
        );
    }

    /// (#2481) Anchored on the `--` position, not the index chain, which a renumber after a misplaced push
    /// would also satisfy.
    #[test]
    fn build_docker_run_argv_puts_init_before_the_separator_not_after() {
        let argv = build_docker_run_argv(&base_argv_config());
        let sep = argv
            .iter()
            .position(|a| a == "--")
            .unwrap_or_else(|| panic!("argv must carry the `--` image separator: {argv:?}"));
        let init = argv
            .iter()
            .position(|a| a == "--init")
            .unwrap_or_else(|| panic!("argv must carry --init (#2481): {argv:?}"));
        assert!(
            init < sep,
            "--init must be a docker-run OPTION (index {init}) before the `--` separator \
             (index {sep}); after it, docker hands the flag to the container and the \
             runtime exits 2 on an unknown flag: {argv:?}"
        );
    }


    #[test]
    fn build_docker_run_argv_omits_resume_flag_by_default() {
        let argv = build_docker_run_argv(&base_argv_config());
        assert!(!argv.contains(&"--resume".to_string()), "expected no --resume in argv: {argv:?}");
    }

    #[test]
    fn build_docker_run_argv_appends_resume_flag_pointing_at_the_out_dir_checkpoint() {
        let mut config = base_argv_config();
        config.resume_checkpoint = true;
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.windows(2).any(|w| w[0] == "--resume" && w[1] == "/darkmux-out/checkpoint.json"),
            "expected --resume /darkmux-out/checkpoint.json in argv: {argv:?}"
        );
    }


    /// Not a real `RunCheckpoint`: this crate cannot see that type, and the runtime owns full validation.
    fn sample_checkpoint_json() -> String {
        sample_checkpoint_json_for_role("coder")
    }

    fn sample_checkpoint_json_for_role(role_id: &str) -> String {
        serde_json::json!({
            "schema_version": 3,
            "role_id": role_id,
            "messages": [],
            "turns": 1,
            "total_prompt_tokens": 0,
            "total_completion_tokens": 0,
            "compactions": 0,
            "rest_ms": 0,
            "rests": 0,
            "pending_hand_back": null,
            "pending_tool_calls": null,
            "pending_tool_calls_seq_base": 0,
            "written_at_unix_ms": 0,
        })
        .to_string()
    }

    /// Origin and resuming dispatch share this path and mode, so the workspace gate is a no-op for most tests.
    const FIXTURE_WORKSPACE: &str = "/tmp/darkmux-test-ws";

    fn write_origin(dir: &std::path::Path, workspace: &str, read_only: bool) {
        write_resume_origin_meta(dir, std::path::Path::new(workspace), read_only, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
    }

    /// (#2162) Test-only: validate, then stage, as one call; `dispatch()` runs the two apart.
    fn stage_resume_checkpoint(
        resume_from: &std::path::Path,
        new_host_out: &std::path::Path,
        expected_role_id: &str,
        expected_workspace: &std::path::Path,
        expected_workspace_read_only: bool,
    ) -> anyhow::Result<()> {
        let contents = validate_resume_checkpoint(
            resume_from,
            expected_role_id,
            expected_workspace,
            expected_workspace_read_only,
        )?;
        write_staged_resume_checkpoint(&contents, new_host_out)
    }

    #[test]
    fn stage_resume_checkpoint_copies_a_valid_checkpoint_into_the_new_out_dir() {
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        write_origin(prior.path(), FIXTURE_WORKSPACE, false);
        let new_out = TempDir::new().unwrap();

        stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap();

        let staged = std::fs::read_to_string(new_out.path().join(CHECKPOINT_FILENAME)).unwrap();
        assert_eq!(staged, sample_checkpoint_json(), "staged checkpoint must be a byte-identical copy");
        assert!(prior.path().join(CHECKPOINT_FILENAME).is_file());
    }

    #[test]
    fn stage_resume_checkpoint_missing_file_errors_and_copies_nothing() {
        let prior = TempDir::new().unwrap(); // no checkpoint.json written
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME CHECKPOINT NOT FOUND"),
            "expected a named RESUME CHECKPOINT NOT FOUND error, got: {err:#}"
        );
        assert!(
            !new_out.path().join(CHECKPOINT_FILENAME).exists(),
            "no container should ever see a checkpoint that was never validated"
        );
    }


    /// Deliberately tiny: it understands only the quoting `shell_quote` emits.
    fn parse_hint_args(hint: &str) -> Vec<String> {
        let cmd = hint.split(" (once conditions").next().unwrap();
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_quote = false;
        let mut started = false;
        for ch in cmd.chars() {
            match ch {
                '\'' => {
                    in_quote = !in_quote;
                    started = true;
                }
                ' ' if !in_quote => {
                    if started || !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                        started = false;
                    }
                }
                c => cur.push(c),
            }
        }
        if started || !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str)
    }

    #[test]
    fn a_resumed_dispatch_continues_its_checkpoints_execution() {
        let ws = TempDir::new().unwrap();
        let first = TempDir::new().unwrap();
        let recorded = ExecutionId::mint();
        write_resume_origin_meta(first.path(), ws.path(), false, None, &recorded, Some(darkmux_sandbox::BackendKind::Docker));
        assert_eq!(execution_for(Some(first.path())), recorded, "the resume continues the recorded execution");

        let second = TempDir::new().unwrap();
        write_resume_origin_meta(second.path(), ws.path(), false, None, &execution_for(Some(first.path())), Some(darkmux_sandbox::BackendKind::Docker));
        assert_eq!(execution_for(Some(second.path())), recorded, "a resume of a resume continues it too");

        assert_ne!(execution_for(None), recorded, "a fresh dispatch is a new execution");
        assert_ne!(execution_for(None), execution_for(None), "each is its own");

        let pre_4_0 = TempDir::new().unwrap();
        std::fs::write(resume_origin_path(pre_4_0.path()), r#"{"workspace":"/w","workspace_read_only":false}"#).unwrap();
        let fresh = execution_for(Some(pre_4_0.path()));
        assert!(fresh != recorded, "no recorded id: a new execution");
        let no_origin = TempDir::new().unwrap();
        assert_ne!(execution_for(Some(no_origin.path())), recorded);
    }

    #[test]
    fn the_resume_origin_carries_its_schema_version_and_a_newer_one_is_refused() {
        let dir = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_resume_origin_meta(dir.path(), ws.path(), false, None, &ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        let raw = std::fs::read_to_string(resume_origin_path(dir.path())).unwrap();
        let mut origin: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(origin["schema_version"], RESUME_ORIGIN_SCHEMA_VERSION);
        origin["schema_version"] = serde_json::json!("999.0");
        std::fs::write(resume_origin_path(dir.path()), origin.to_string()).unwrap();
        std::fs::write(dir.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        let err = validate_resume_checkpoint(dir.path(), "coder", ws.path(), false).unwrap_err().to_string();
        assert!(err.contains("RESUME ORIGIN NEWER") && err.contains("Upgrade darkmux."), "{err}");
    }

    #[test]
    fn a_planted_execution_id_in_the_resume_origin_is_not_believed() {
        for planted in ["legacy:sess-1:m1", "exec-1-2-3\u{1b}[31m", "exec-1/../../x", "exec-zz-1-2", "someone-elses"] {
            let dir = TempDir::new().unwrap();
            let origin = serde_json::json!({"workspace": "/w", "workspace_read_only": false, "execution_id": planted});
            std::fs::write(resume_origin_path(dir.path()), origin.to_string()).unwrap();
            let got = execution_for(Some(dir.path()));
            assert_ne!(got.as_str(), planted, "planted id {planted:?} must not be kept");
            assert!(ExecutionId::parse_minted(got.as_str()).is_ok(), "a fresh minted id replaces {planted:?}");
        }
        let dir = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let minted = ExecutionId::mint();
        write_resume_origin_meta(dir.path(), ws.path(), false, None, &minted, Some(darkmux_sandbox::BackendKind::Docker));
        assert_eq!(execution_for(Some(dir.path())), minted, "a valid minted id is kept");
    }

    #[test]
    fn the_tier4_resume_hint_is_accepted_by_the_real_resume_gate() {
        let workspace = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        write_resume_origin_meta(prior.path(), workspace.path(), false, Some("rust:latest"), &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));

        let hint = resume_hint_from_origin(prior.path(), "coder");
        let args = parse_hint_args(&hint);

        assert_eq!(args.first().map(String::as_str), Some("darkmux"));
        assert_eq!(args.get(1).map(String::as_str), Some("dispatch"));
        assert_eq!(args.get(2).map(String::as_str), Some("coder"));
        assert!(
            !args.iter().any(|a| a == "--image"),
            "a resume with no --image runs on the origin's image, so the hint omits it: {hint}"
        );
        assert!(!hint.contains("--phase-id"), "the flag was removed (#2954): {hint}");

        let resume_from = flag_value(&args, "--resume-from").expect("hint names --resume-from");
        let workdir = flag_value(&args, "--workdir").expect("hint names --workdir");
        let read_only = args.iter().any(|a| a == "--workspace-read-only");
        assert!(!read_only, "a read-write origin must not ask for a read-only resume");

        validate_resume_checkpoint(
            std::path::Path::new(resume_from),
            "coder",
            std::path::Path::new(workdir),
            read_only,
        )
        .expect("the hint darkmux prints must be a command darkmux accepts");
    }

    #[test]
    fn a_resume_keeps_its_origins_image() {
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        let minted = darkmux_types::execution_id::ExecutionId::mint();
        write_resume_origin_meta(prior.path(), ws.path(), false, Some("rust:latest"), &minted, Some(darkmux_sandbox::BackendKind::Docker));

        assert_eq!(
            resume_effective_image(prior.path(), None).unwrap().as_deref(),
            Some("rust:latest"),
            "no --image: the resume runs on the origin's image"
        );
        assert_eq!(
            resume_effective_image(prior.path(), Some("rust:latest")).unwrap().as_deref(),
            Some("rust:latest"),
            "the same --image passes"
        );
        let err = resume_effective_image(prior.path(), Some("python:3.12")).unwrap_err();
        assert!(err.is::<ResumeRefusal>(), "a refusal, not a plain error: {err:#}");
        let msg = err.to_string();
        assert!(
            msg.contains("RESUME IMAGE MISMATCH") && msg.contains("rust:latest") && msg.contains("python:3.12"),
            "{msg}"
        );
    }

    #[test]
    fn the_prompt_file_names_the_actual_workspace_for_the_placeholder() {
        use darkmux_sandbox::BackendKind;
        let ws = TempDir::new().unwrap();
        let msg = "look in `${WORKSPACE_ROOT}/src`";
        assert_eq!(prompt_file_text(msg, ws.path(), BackendKind::Docker), "look in `/workspace/src`");
        assert_eq!(prompt_file_text("no placeholder", ws.path(), BackendKind::Seatbelt), "no placeholder");
        let src = include_str!("dispatch_internal.rs");
        assert!(src.contains("fs::write(host_out.join(PROMPT_FILE_NAME), prompt_file_text(&opts.message, workspace, kind))"));
        assert_eq!(prompt_file_text(msg, ws.path(), BackendKind::Seatbelt), "look in `./src`");
    }

    #[test]
    fn a_split_gitdir_checkout_is_named_where_the_sandbox_sees_it() {
        use darkmux_sandbox::BackendKind;
        let root = TempDir::new().unwrap();
        let child = root.path().join("src-a");
        std::fs::create_dir_all(&child).unwrap();
        assert_eq!(seen_path_for(Some(BackendKind::Docker), root.path(), &child), "/workspace/src-a");
        assert_eq!(seen_path_for(Some(BackendKind::Docker), root.path(), root.path()), "/workspace");
        let real = root.path().canonicalize().unwrap();
        assert_eq!(seen_path_for(Some(BackendKind::Seatbelt), root.path(), &child), real.join("src-a").display().to_string());
        assert_eq!(seen_path_for(Some(BackendKind::Seatbelt), root.path(), root.path()), real.display().to_string());
    }

    #[test]
    fn the_no_git_note_names_a_checkout_as_its_model_sees_it() {
        use darkmux_sandbox::BackendKind;
        let root = TempDir::new().unwrap();
        let child = root.path().join("src-a");
        std::fs::create_dir_all(&child).unwrap();
        let found = |checkout: &Path| darkmux_types::workdir::SplitGitdir {
            checkout: checkout.to_path_buf(),
            target: PathBuf::from("/elsewhere/.git/worktrees/x"),
            kind: darkmux_types::workdir::GitdirPointerKind::Worktree,
            superproject: None,
        };
        let note = |kind, at: &Path| with_workspace_notes("ROLE".into(), Some(root.path()), &[found(at)], kind);
        assert!(note(BackendKind::Docker, &child).contains("Git is not available in /workspace/src-a."));
        assert!(note(BackendKind::Docker, root.path()).contains("Git is not available in /workspace."));
        let real = root.path().canonicalize().unwrap().display().to_string();
        for kind in [BackendKind::Seatbelt, BackendKind::Landlock] {
            let (child_note, root_note) = (note(kind, &child), note(kind, root.path()));
            assert!(child_note.contains("Git is not available in ./src-a."), "{child_note}");
            assert!(root_note.contains("Git is not available in ."), "{root_note}");
            for n in [&child_note, &root_note] {
                assert!(!n.contains(&real) && !n.contains(&root.path().display().to_string()), "{n}");
            }
        }
    }

    #[test]
    fn a_resume_keeps_its_origins_sandbox() {
        use darkmux_sandbox::BackendKind;
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        write_resume_origin_meta(prior.path(), ws.path(), false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        let origin: serde_json::Value = serde_json::from_str(&read_resume_origin(prior.path()).unwrap()).unwrap();
        assert_eq!(origin["sandbox"], "docker", "a test build runs in Docker: {origin}");
        assert_eq!(origin["schema_version"], "1.1");
        resume_sandbox_matches(prior.path(), Some(BackendKind::Docker)).unwrap();
        let err = resume_sandbox_matches(prior.path(), Some(BackendKind::Seatbelt)).unwrap_err();
        assert!(err.is::<ResumeRefusal>(), "a refusal: {err:#}");
        let msg = err.to_string();
        for part in ["RESUME SANDBOX MISMATCH", "`docker`", "`seatbelt`", "darkmux config set runtime.sandbox docker"] {
            assert!(msg.contains(part), "missing `{part}` in: {msg}");
        }
        let mut old = origin.clone();
        old.as_object_mut().unwrap().remove("sandbox");
        std::fs::write(resume_origin_path(prior.path()), serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(resume_sandbox_matches(prior.path(), Some(BackendKind::Seatbelt)).unwrap_err().to_string().contains("`docker`"));
        resume_sandbox_matches(prior.path(), None).unwrap();
    }

    #[test]
    #[serial]
    fn the_resume_check_origin_stamp_and_prompt_follow_the_resolved_sandbox() {
        use darkmux_sandbox::BackendKind;
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        let fresh = TempDir::new().unwrap();
        let prev = std::env::var_os(darkmux_sandbox::SANDBOX_ENV);
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var(darkmux_sandbox::SANDBOX_ENV, "docker") };
        write_resume_origin_meta(prior.path(), ws.path(), false, None, &ExecutionId::mint(), Some(BackendKind::Seatbelt));
        let resumed = resume_preflight(Some(prior.path()), None, BackendKind::Seatbelt).map(|_| ());
        let refused = resume_preflight(Some(prior.path()), None, BackendKind::Docker).map(|_| ());
        let mut lock = ExecutionLock { _guards: Vec::new() };
        stamp_own_execution(&mut lock, fresh.path(), (ws.path(), false, None), &ExecutionId::mint(), BackendKind::Seatbelt).unwrap();
        let prompt = prompt_file_text("look in `${WORKSPACE_ROOT}/src`", ws.path(), BackendKind::Seatbelt);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(darkmux_sandbox::SANDBOX_ENV, v),
                None => std::env::remove_var(darkmux_sandbox::SANDBOX_ENV),
            }
        }
        resumed.expect("the origin ran in the backend this resume runs in");
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(refused.contains("RESUME SANDBOX MISMATCH"), "{refused}");
        let origin: serde_json::Value = serde_json::from_str(&read_resume_origin(fresh.path()).unwrap()).unwrap();
        assert_eq!(origin["sandbox"], "seatbelt", "{origin}");
        assert!(!prompt.contains("/workspace/src"), "named for a container: {prompt}");
    }

    #[test]
    fn a_resume_of_a_default_image_run_refuses_an_explicit_image() {
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        write_resume_origin_meta(prior.path(), ws.path(), false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));

        assert_eq!(resume_effective_image(prior.path(), None).unwrap(), None);
        let msg = resume_effective_image(prior.path(), Some("rust:latest")).unwrap_err().to_string();
        assert!(msg.contains("RESUME IMAGE MISMATCH") && msg.contains("default runtime image"), "{msg}");
    }

    #[test]
    fn a_resume_without_an_origin_record_defers_the_image_decision() {
        let prior = TempDir::new().unwrap();
        assert_eq!(resume_effective_image(prior.path(), Some("rust:latest")).unwrap().as_deref(), Some("rust:latest"));
        assert_eq!(resume_effective_image(prior.path(), None).unwrap(), None);
    }

    fn origin_dir() -> (TempDir, TempDir, ExecutionId) {
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        let minted = ExecutionId::mint();
        write_resume_origin_meta(prior.path(), ws.path(), false, None, &minted, Some(darkmux_sandbox::BackendKind::Docker));
        (ws, prior, minted)
    }

    #[test]
    fn a_resume_is_refused_while_its_origin_is_live() {
        let (_ws, prior, minted) = origin_dir();
        let mut original = ExecutionLock { _guards: Vec::new() };
        hold_own_execution_lock(&mut original, prior.path()).unwrap();
        let err = claim_resume_origin(prior.path()).err().expect("refused while the original runs");
        assert!(err.is::<ResumeRefusal>(), "{err:#}");
        let msg = err.to_string();
        assert!(msg.contains("RESUME REFUSED") && msg.contains("still running") && msg.contains(minted.as_str()), "{msg}");
        drop(original);

        let first = claim_resume_origin(prior.path()).expect("free once the original ended");
        assert!(claim_resume_origin(prior.path()).is_err(), "a second concurrent resume is refused");
        drop(first);
        claim_resume_origin(prior.path()).expect("sequential resumes stay allowed after the first ends");
    }

    #[test]
    fn a_resume_of_a_completed_execution_is_refused() {
        let (_ws, prior, minted) = origin_dir();
        drop(claim_resume_origin(prior.path()).expect("an interrupted run can be resumed"));
        drop(claim_resume_origin(prior.path()).expect("and resumed again"));

        mark_execution_completed(&[prior.path()]);
        let err = claim_resume_origin(prior.path()).err().expect("refused after success");
        assert!(err.is::<ResumeRefusal>(), "{err:#}");
        let msg = err.to_string();
        assert!(msg.contains("RESUME ALREADY COMPLETED") && msg.contains(minted.as_str()), "{msg}");
        let origin: serde_json::Value = serde_json::from_str(&read_resume_origin(prior.path()).unwrap()).unwrap();
        assert_eq!(origin["execution_id"].as_str(), Some(minted.as_str()));
        assert!(origin["workspace"].is_string());
    }

    #[test]
    fn only_a_clean_exit_completes_an_execution() {
        let (_ws, origin, _) = origin_dir();
        let (_ws2, own, _) = origin_dir();
        complete_execution_on_success(1, own.path(), Some(origin.path()));
        complete_execution_on_success(137, own.path(), Some(origin.path()));
        drop(claim_resume_origin(origin.path()).expect("a non-zero exit leaves the origin resumable"));
        drop(claim_resume_origin(own.path()).expect("and the dispatch's own out-dir"));

        complete_execution_on_success(0, own.path(), Some(origin.path()));
        assert!(claim_resume_origin(origin.path()).is_err(), "exit 0 completes the origin it resumed");
        assert!(claim_resume_origin(own.path()).is_err(), "and its own out-dir");
    }

    #[test]
    fn the_execution_lock_file_lives_beside_the_out_dir_not_in_it() {
        let (_ws, prior, _) = origin_dir();
        let _held = claim_resume_origin(prior.path()).unwrap();
        let lock = darkmux_types::paths::execution_lock_path(prior.path()).unwrap();
        assert!(lock.exists(), "{}", lock.display());
        assert_eq!(lock.parent(), prior.path().parent());
        assert_eq!(std::fs::read_dir(prior.path()).unwrap().count(), 0, "nothing written inside the out-dir");
    }

    #[test]
    #[serial]
    fn dispatch_refuses_a_live_origin_and_a_different_image_before_any_work() {
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let ws = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        write_resume_origin_meta(prior.path(), ws.path(), false, Some("rust:latest"), &ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        let run = |image: Option<&str>| {
            let mut opts = dispatch_preflight_probe_opts();
            opts.role_id = "coder".to_string();
            opts.resume_from = Some(prior.path().to_path_buf());
            opts.image = image.map(str::to_string);
            format!("{:#}", dispatch(opts).expect_err("both cases refuse"))
        };
        let different_image = run(Some("python:3.12"));
        let live = {
            let _original = claim_resume_origin(prior.path()).unwrap();
            run(None)
        };
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert!(different_image.contains("RESUME IMAGE MISMATCH"), "{different_image}");
        assert!(live.contains("RESUME REFUSED") && live.contains("still running"), "{live}");
    }

    /// (#2774) macOS `/var` is a symlink to `/private/var`: the raw auto-tempdir path never matched the
    /// canonical `--workdir`.
    #[test]
    fn the_tier4_hint_survives_an_auto_tempdir_workspace_through_validate_workdir() {
        let ws = std::env::temp_dir().join(format!(
            "darkmux-dispatch-coder-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&ws).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(ws.clone());

        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        write_resume_origin_meta(prior.path(), &ws, false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));

        let hint = resume_hint_from_origin(prior.path(), "coder");
        let args = parse_hint_args(&hint);
        let workdir = flag_value(&args, "--workdir").expect("hint names --workdir").to_string();

        let validated = darkmux_types::workdir::validate_workdir(std::path::Path::new(&workdir))
            .expect("the hint's workdir must validate");

        validate_resume_checkpoint(prior.path(), "coder", &validated, false).unwrap_or_else(|e| {
            panic!(
                "the hint darkmux prints must be accepted after the SAME canonicalization \
                 production applies to --workdir. hint workdir: {workdir}\n validated: {}\n \
                 error: {e:#}",
                validated.display()
            )
        });
    }

    #[test]
    fn resume_origin_records_the_canonical_workspace_path() {
        let ws = std::env::temp_dir().join(format!(
            "darkmux-origin-canon-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&ws).unwrap();
        let prior = TempDir::new().unwrap();
        write_resume_origin_meta(prior.path(), &ws, false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        let body: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(resume_origin_path(prior.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["workspace"],
            serde_json::json!(ws.canonicalize().unwrap().display().to_string()),
            "the recorded workspace must be the CANONICAL path — the gate's other side has \
             been through validate_workdir, which canonicalizes"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }


    #[test]
    fn the_tier4_resume_hint_says_to_stop_the_held_dispatch_first() {
        let workspace = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        write_resume_origin_meta(prior.path(), workspace.path(), false, None, &ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        let hint = resume_hint_from_origin(prior.path(), "coder");
        assert!(hint.contains("stop this dispatch with Ctrl-C"), "{hint}");
        assert!(hint.contains("holds the execution lock"), "{hint}");
        assert_eq!(parse_hint_args(&hint).first().map(String::as_str), Some("darkmux"), "{hint}");

        let mut held = ExecutionLock { _guards: Vec::new() };
        hold_own_execution_lock(&mut held, prior.path()).unwrap();
        assert!(claim_resume_origin(prior.path()).is_err(), "refused while the held dispatch runs");
        drop(held);
        claim_resume_origin(prior.path()).expect("accepted once it was stopped");
    }

    #[test]
    fn the_tier4_resume_hint_for_a_read_only_unit_is_accepted_too() {
        let workspace = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        write_resume_origin_meta(prior.path(), workspace.path(), true, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));

        let hint = resume_hint_from_origin(prior.path(), "coder");
        let args = parse_hint_args(&hint);
        assert!(
            args.iter().any(|a| a == "--workspace-read-only"),
            "a read-only origin's hint must carry the flag, or the gate refuses it: {hint}"
        );
        assert!(!args.iter().any(|a| a == "--image"), "no image recorded, no flag: {hint}");

        let resume_from = flag_value(&args, "--resume-from").unwrap();
        let workdir = flag_value(&args, "--workdir").unwrap();
        validate_resume_checkpoint(
            std::path::Path::new(resume_from),
            "coder",
            std::path::Path::new(workdir),
            true,
        )
        .expect("a read-only unit's hint must also be accepted");
    }

    #[test]
    fn dropping_the_read_only_flag_from_the_hint_is_refused_as_an_escalation() {
        let workspace = TempDir::new().unwrap();
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        write_resume_origin_meta(prior.path(), workspace.path(), true, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));

        // Canonicalized, as production's `validate_workdir` passes it.
        let expected = workspace.path().canonicalize().unwrap();
        let err = validate_resume_checkpoint(prior.path(), "coder", &expected, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME WORKSPACE MOUNT ESCALATION"),
            "got: {err:#}"
        );
    }

    #[test]
    fn a_workspace_path_with_a_space_is_quoted_and_still_accepted() {
        let parent = TempDir::new().unwrap();
        let workspace = parent.path().join("My Projects");
        std::fs::create_dir_all(&workspace).unwrap();
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), sample_checkpoint_json()).unwrap();
        write_resume_origin_meta(prior.path(), &workspace, false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));

        let hint = resume_hint_from_origin(prior.path(), "coder");
        assert!(hint.contains("'"), "a path with a space must be quoted: {hint}");
        let args = parse_hint_args(&hint);
        let workdir = flag_value(&args, "--workdir").unwrap();
        assert_eq!(workdir, workspace.canonicalize().unwrap().display().to_string());
        assert!(workdir.ends_with("My Projects"), "the space must survive: {workdir}");
        validate_resume_checkpoint(prior.path(), "coder", std::path::Path::new(workdir), false)
            .expect("a quoted path must still be the right path");
    }

    #[test]
    fn the_hint_says_so_plainly_when_no_resume_is_possible() {
        let prior = TempDir::new().unwrap(); // no host-only origin record
        let hint = resume_hint_from_origin(prior.path(), "coder");
        assert!(!hint.contains("darkmux dispatch"), "must not print an unusable command: {hint}");
        assert!(hint.contains("RESUME ORIGIN UNKNOWN"), "{hint}");
    }

    #[test]
    fn stage_resume_checkpoint_invalid_json_errors_and_copies_nothing() {
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), "not json at all {{{").unwrap();
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME CHECKPOINT INVALID"),
            "expected a named RESUME CHECKPOINT INVALID error, got: {err:#}"
        );
        assert!(!new_out.path().join(CHECKPOINT_FILENAME).exists());
    }

    #[test]
    fn stage_resume_checkpoint_wrong_shape_errors_and_copies_nothing() {
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), r#"{"hello": "world"}"#).unwrap();
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME CHECKPOINT INVALID"),
            "expected a named RESUME CHECKPOINT INVALID error, got: {err:#}"
        );
        assert!(!new_out.path().join(CHECKPOINT_FILENAME).exists());
    }

    /// Through `stage_resume_checkpoint`, since a live `dispatch()` needs Docker and LM Studio.
    #[test]
    fn stage_resume_checkpoint_is_the_only_gate_before_the_copy_lands() {
        let prior = TempDir::new().unwrap();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), "").unwrap();
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("RESUME CHECKPOINT INVALID"));
        assert!(!new_out.path().join(CHECKPOINT_FILENAME).exists());
    }


    #[test]
    fn stage_resume_checkpoint_refuses_a_checkpoint_written_for_a_different_role() {
        let prior = TempDir::new().unwrap();
        std::fs::write(
            prior.path().join(CHECKPOINT_FILENAME),
            sample_checkpoint_json_for_role("role-a"),
        )
        .unwrap();
        write_origin(prior.path(), FIXTURE_WORKSPACE, false);
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "role-b",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME CHECKPOINT ROLE MISMATCH"),
            "expected a named RESUME CHECKPOINT ROLE MISMATCH error, got: {err:#}"
        );
        assert!(
            !new_out.path().join(CHECKPOINT_FILENAME).exists(),
            "a role-mismatched checkpoint must never be staged for the container to see"
        );
    }

    #[test]
    fn stage_resume_checkpoint_refuses_a_checkpoint_with_no_role_id_at_all() {
        let prior = TempDir::new().unwrap();
        let body = serde_json::json!({
            "schema_version": 3,
            "messages": [],
            "turns": 0,
            "total_prompt_tokens": 0,
            "total_completion_tokens": 0,
            "compactions": 0,
            "rest_ms": 0,
            "rests": 0,
            "pending_hand_back": null,
            "pending_tool_calls": null,
            "pending_tool_calls_seq_base": 0,
            "written_at_unix_ms": 0,
        })
        .to_string();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), body).unwrap();
        write_origin(prior.path(), FIXTURE_WORKSPACE, false);
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("RESUME CHECKPOINT ROLE MISMATCH"));
        assert!(!new_out.path().join(CHECKPOINT_FILENAME).exists());
    }

    #[test]
    fn stage_resume_checkpoint_refuses_a_stale_pre_v3_checkpoint() {
        let prior = TempDir::new().unwrap();
        let body = serde_json::json!({
            "schema_version": 2,
            "messages": [],
            "turns": 0,
            "total_prompt_tokens": 0,
            "total_completion_tokens": 0,
            "compactions": 0,
            "rest_ms": 0,
            "rests": 0,
            "pending_hand_back": null,
            "pending_tool_calls": null,
            "pending_tool_calls_seq_base": 0,
            "written_at_unix_ms": 0,
        })
        .to_string();
        std::fs::write(prior.path().join(CHECKPOINT_FILENAME), body).unwrap();
        write_origin(prior.path(), FIXTURE_WORKSPACE, false);
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME CHECKPOINT STALE SCHEMA"),
            "expected a named STALE SCHEMA error, got: {err:#}"
        );
        assert!(
            !format!("{err:#}").contains("ROLE MISMATCH"),
            "a version gap must never read as a role mismatch: {err:#}"
        );
    }

    #[test]
    fn stage_resume_checkpoint_happy_path_same_role_resumes() {
        let prior = TempDir::new().unwrap();
        std::fs::write(
            prior.path().join(CHECKPOINT_FILENAME),
            sample_checkpoint_json_for_role("coder"),
        )
        .unwrap();
        write_origin(prior.path(), FIXTURE_WORKSPACE, false);
        let new_out = TempDir::new().unwrap();

        stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .expect("same-role resume must succeed");
        assert!(new_out.path().join(CHECKPOINT_FILENAME).is_file());
    }


    #[test]
    fn stage_resume_checkpoint_refuses_with_no_origin_record_at_all() {
        let prior = TempDir::new().unwrap();
        std::fs::write(
            prior.path().join(CHECKPOINT_FILENAME),
            sample_checkpoint_json_for_role("coder"),
        )
        .unwrap();
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME ORIGIN UNKNOWN"),
            "expected a named RESUME ORIGIN UNKNOWN error, got: {err:#}"
        );
        assert!(!new_out.path().join(CHECKPOINT_FILENAME).exists());
    }

    #[test]
    fn stage_resume_checkpoint_refuses_a_different_workspace_path() {
        let prior = TempDir::new().unwrap();
        std::fs::write(
            prior.path().join(CHECKPOINT_FILENAME),
            sample_checkpoint_json_for_role("coder"),
        )
        .unwrap();
        write_origin(prior.path(), "/tmp/original-tree", false);
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new("/tmp/a-different-tree"),
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME WORKSPACE MISMATCH"),
            "expected a named RESUME WORKSPACE MISMATCH error, got: {err:#}"
        );
        assert!(!new_out.path().join(CHECKPOINT_FILENAME).exists());
    }

    #[test]
    fn stage_resume_checkpoint_refuses_upgrading_a_read_only_origin_to_read_write() {
        let prior = TempDir::new().unwrap();
        std::fs::write(
            prior.path().join(CHECKPOINT_FILENAME),
            sample_checkpoint_json_for_role("crawler"),
        )
        .unwrap();
        write_origin(prior.path(), FIXTURE_WORKSPACE, true); // origin was read-only
        let new_out = TempDir::new().unwrap();

        let err = stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "crawler",
            std::path::Path::new(FIXTURE_WORKSPACE),
            false, // this dispatch would mount read-write
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME WORKSPACE MOUNT ESCALATION"),
            "expected a named RESUME WORKSPACE MOUNT ESCALATION error, got: {err:#}"
        );
        assert!(!new_out.path().join(CHECKPOINT_FILENAME).exists());
    }

    #[test]
    fn stage_resume_checkpoint_allows_downgrading_a_read_write_origin_to_read_only() {
        let prior = TempDir::new().unwrap();
        std::fs::write(
            prior.path().join(CHECKPOINT_FILENAME),
            sample_checkpoint_json_for_role("coder"),
        )
        .unwrap();
        write_origin(prior.path(), FIXTURE_WORKSPACE, false); // origin was read-write
        let new_out = TempDir::new().unwrap();

        stage_resume_checkpoint(
            prior.path(),
            new_out.path(),
            "coder",
            std::path::Path::new(FIXTURE_WORKSPACE),
            true, // this dispatch mounts read-only — strictly safer
        )
        .expect("downgrading to a stricter mount must be allowed");
        assert!(new_out.path().join(CHECKPOINT_FILENAME).is_file());
    }


    #[test]
    fn build_docker_run_argv_omits_max_pause_ms_by_default() {
        let argv = build_docker_run_argv(&base_argv_config());
        assert!(
            !argv.iter().any(|a| a.starts_with("DARKMUX_MAX_PAUSE_MS=")),
            "expected no DARKMUX_MAX_PAUSE_MS in argv when unset: {argv:?}"
        );
    }

    #[test]
    fn build_docker_run_argv_forwards_max_pause_ms_when_set() {
        let mut config = base_argv_config();
        config.max_pause_ms_env = Some(120_000);
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.windows(2).any(|w| w[0] == "-e" && w[1] == "DARKMUX_MAX_PAUSE_MS=120000"),
            "expected -e DARKMUX_MAX_PAUSE_MS=120000 in argv: {argv:?}"
        );
    }

    #[test]
    #[serial]
    fn build_docker_run_argv_never_forwards_the_live_cadence() {
        let k = "DARKMUX_LIVE_SAMPLE_MS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "100") };
        let argv = build_docker_run_argv(&base_argv_config());
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert!(!argv.iter().any(|a| a.contains("LIVE_SAMPLE")), "{argv:?}");
    }


    #[test]
    fn clear_stale_pace_file_removes_a_leftover_pace_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            crate::thermal_governor::pace_file_path(dir.path()),
            r#"{"pause": true, "reason": "thermal-critical"}"#,
        )
        .unwrap();
        assert!(crate::thermal_governor::pace_file_path(dir.path()).exists());

        clear_stale_pace_file(dir.path());

        assert!(
            !crate::thermal_governor::pace_file_path(dir.path()).exists(),
            "a leftover pace.json from a prior dispatch must not survive into a new one's first tick"
        );
    }

    #[test]
    fn clear_stale_pace_file_is_a_no_op_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        clear_stale_pace_file(dir.path()); // must not panic — the common case
        assert!(!crate::thermal_governor::pace_file_path(dir.path()).exists());
    }


    #[test]
    fn a_checkpoint_modified_after_the_trip_is_fresh() {
        let trip = std::time::SystemTime::now();
        let after = trip + std::time::Duration::from_millis(500);
        assert!(super::checkpoint_is_fresh_since(Some(after), trip));
    }

    #[test]
    fn a_checkpoint_modified_exactly_at_the_trip_counts_as_fresh() {
        let trip = std::time::SystemTime::now();
        assert!(super::checkpoint_is_fresh_since(Some(trip), trip));
    }

    #[test]
    fn a_checkpoint_modified_before_the_trip_is_not_fresh() {
        let trip = std::time::SystemTime::now();
        let before = trip - std::time::Duration::from_millis(500);
        assert!(!super::checkpoint_is_fresh_since(Some(before), trip));
    }

    #[test]
    fn no_checkpoint_at_all_is_not_fresh() {
        let trip = std::time::SystemTime::now();
        assert!(!super::checkpoint_is_fresh_since(None, trip));
    }


    #[test]
    fn build_docker_run_argv_omits_remote_flags_when_not_remote() {
        let argv = build_docker_run_argv(&base_argv_config());
        assert!(
            !argv
                .iter()
                .any(|a| a == "--chat-url" || a == "--auth-header-stdin" || a == "-i"),
            "a local dispatch must not emit any remote-brain flags: {argv:?}"
        );
    }

    /// (#2902) The runtime accepts exactly what `Dialect::as_str` spells (`runtime/src/lmstudio.rs`).
    #[test]
    fn build_docker_run_argv_emits_dialect_only_when_declared() {
        let base = build_docker_run_argv(&base_argv_config());
        assert!(!base.iter().any(|a| a == "--dialect"), "{base:?}");
        let mut config = base_argv_config();
        config.dialect = Some(darkmux_types::Dialect::ChatCompletionsMaxTokens);
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.windows(2).any(|w| w[0] == "--dialect" && w[1] == "chat-completions-max-tokens"),
            "{argv:?}"
        );
    }

    #[test]
    fn container_dialect_flag_is_set_only_for_a_declared_non_default_dialect() {
        let target = |ep: serde_json::Value| {
            let pm = darkmux_types::ProfileModel::hosted_for_test("m", None, ep);
            crate::target::target_for("p".into(), Default::default(), pm).unwrap()
        };
        assert_eq!(super::container_dialect_flag(&target(serde_json::json!({ "url": "https://h/v1" }))), None);
        assert_eq!(
            super::container_dialect_flag(&target(serde_json::json!({ "url": "https://h/v1", "dialect": "chat-completions" }))),
            None,
            "declaring the default changes nothing"
        );
        assert_eq!(
            super::container_dialect_flag(&target(
                serde_json::json!({ "url": "https://h/v1", "dialect": "chat-completions-max-tokens" })
            )),
            Some(darkmux_types::Dialect::ChatCompletionsMaxTokens)
        );
    }

    #[test]
    fn agentic_brain_flags_carry_the_hosted_targets_url_and_dialect() {
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "m",
            None,
            serde_json::json!({ "url": "https://h.example/v1", "dialect": "chat-completions-max-tokens" }),
        );
        let t = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let (url, dialect) = super::agentic_brain_flags(Some(&t), darkmux_sandbox::BackendKind::Docker);
        assert_eq!(url.as_deref(), Some("https://h.example/v1/chat/completions"));
        assert_eq!(dialect, Some(darkmux_types::Dialect::ChatCompletionsMaxTokens));
        assert_eq!(super::agentic_brain_flags(None, darkmux_sandbox::BackendKind::Docker), (None, None));
        let mut config = base_argv_config();
        (config.remote_chat_url, config.dialect) = super::agentic_brain_flags(Some(&t), darkmux_sandbox::BackendKind::Docker);
        let argv = build_docker_run_argv(&config);
        assert!(argv.windows(2).any(|w| w[0] == "--dialect" && w[1] == "chat-completions-max-tokens"), "{argv:?}");
    }

    /// (#3833) The runtime accepts exactly what `AssistantPrefill::as_str` spells (`runtime/src/cut_turn.rs`).
    #[test]
    fn build_docker_run_argv_emits_assistant_prefill_only_when_set() {
        let base = build_docker_run_argv(&base_argv_config());
        assert!(!base.iter().any(|a| a == "--assistant-prefill"), "{base:?}");
        let mut config = base_argv_config();
        config.assistant_prefill = Some(darkmux_types::AssistantPrefill::Restarts);
        let argv = build_docker_run_argv(&config);
        assert!(argv.windows(2).any(|w| w[0] == "--assistant-prefill" && w[1] == "restarts"), "{argv:?}");
    }

    #[test]
    fn container_assistant_prefill_flag_is_set_only_where_the_endpoint_restarts() {
        use darkmux_types::AssistantPrefill::Restarts;
        let flag = |ep: serde_json::Value| {
            let pm = darkmux_types::ProfileModel::hosted_for_test("m", Some(8192), ep);
            let t = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
            super::container_assistant_prefill_flag(Some(&t))
        };
        assert_eq!(super::container_assistant_prefill_flag(None), None);
        assert_eq!(flag(serde_json::json!({ "managed": "lmstudio" })), None);
        assert_eq!(flag(serde_json::json!({ "managed": "lmstudio", "assistant_prefill": "restarts" })), Some(Restarts));
        assert_eq!(flag(serde_json::json!({ "url": "http://127.0.0.1:8080/v1" })), Some(Restarts));
        assert_eq!(flag(serde_json::json!({ "managed": "tensorfold", "port": 8091 })), Some(Restarts));
        assert_eq!(flag(serde_json::json!({ "url": "http://lan:1234/v1", "assistant_prefill": "continues" })), None);
        assert_eq!(flag(serde_json::json!({ "url": "https://api.anthropic.com/v1" })), None);
    }

    #[test]
    fn a_target_with_an_unknown_assistant_prefill_is_refused() {
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "m",
            None,
            serde_json::json!({ "url": "https://h/v1", "assistant_prefill": "resumes" }),
        );
        let err = crate::target::target_for("p".into(), Default::default(), pm).unwrap_err().to_string();
        assert!(err.contains("resumes"), "{err}");
    }

    #[test]
    #[serial]
    fn the_lm_studio_poll_follows_the_dispatchs_own_registry() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, text).unwrap();
            p.to_string_lossy().into_owned()
        };
        let unmanaged = write(
            "default.json",
            r#"{"profiles": {"p": {"models": [{"id": "m", "endpoint": "mlx"}]}}, "endpoints": {"mlx": {"url": "http://127.0.0.1:9/v1"}}}"#,
        );
        let managed = write("explicit.json", r#"{"profiles": {"p": {"models": [{"id": "m", "n_ctx": 1}]}}}"#);
        unsafe { std::env::set_var("DARKMUX_PROFILES", &unmanaged) };
        let default_search = super::registry_polls_lmstudio(None);
        let explicit = super::registry_polls_lmstudio(Some(&managed));
        unsafe { std::env::remove_var("DARKMUX_PROFILES") };
        assert!(!default_search, "the default registry has nothing on LM Studio");
        assert!(explicit, "the dispatch's own registry does");
        assert!(super::registry_polls_lmstudio(Some("/nonexistent/profiles.json")), "an unloadable registry polls");
    }

    #[test]
    #[serial]
    fn only_the_default_engine_on_loopback_stays_on_this_machine() {
        // `hosted_for_test` names its endpoint `azure`.
        let leaves = |url: &str, default_engine: &str| {
            let pm = darkmux_types::ProfileModel::hosted_for_test("m", None, serde_json::json!({ "url": url }));
            let t = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
            unsafe { std::env::set_var("DARKMUX_DEFAULT_ENGINE", default_engine) };
            let out = super::brain_leaves_this_machine(&t);
            unsafe { std::env::remove_var("DARKMUX_DEFAULT_ENGINE") };
            out
        };
        assert!(!leaves("http://127.0.0.1:8080/v1", "azure"), "the default engine on loopback stays");
        assert!(!leaves("http://localhost:8080/v1", "azure"), "localhost too");
        assert!(leaves("http://studio.tailnet:8080/v1", "azure"), "the default engine on another host leaves");
        assert!(leaves("http://127.0.0.1:8080/v1", "lmstudio"), "a loopback endpoint that is not the default engine leaves");
        let managed = crate::target::target_for("p".into(), Default::default(), darkmux_types::ProfileModel::default()).unwrap();
        assert!(!super::brain_leaves_this_machine(&managed), "LM Studio stays");
    }

    #[test]
    #[serial]
    fn radio_and_fleet_see_the_loopback_default_engine_as_this_machine() {
        let dir = tempfile::tempdir().unwrap();
        let reg = |url: &str| {
            let p = dir.path().join("profiles.json");
            std::fs::write(
                &p,
                serde_json::json!({
                    "profiles": {"p": {"models": [{"id": "m", "n_ctx": 1}]}},
                    "endpoints": {"mlx": {"url": url}},
                    "default_profile": "p"
                })
                .to_string(),
            )
            .unwrap();
            p.to_string_lossy().into_owned()
        };
        unsafe { std::env::set_var("DARKMUX_DEFAULT_ENGINE", "mlx") };
        let loopback = super::dispatch_leaves_this_machine("coder", None, Some(&reg("http://127.0.0.1:8080/v1")));
        let remote = super::dispatch_leaves_this_machine("coder", None, Some(&reg("http://studio.tailnet:8080/v1")));
        unsafe { std::env::remove_var("DARKMUX_DEFAULT_ENGINE") };
        assert!(!loopback, "the loopback default engine is this machine");
        assert!(remote, "a default engine on another host is not");
    }

    #[test]
    fn a_dispatch_to_an_engine_that_loads_on_request_says_it_may_switch() {
        use darkmux_profiles::engine::Loading;
        assert_eq!(
            super::switch_notice_for("mlx", Loading::Unknown, None, "mlx-community/Qwen3-30B").as_deref(),
            Some(
                "darkmux dispatch: `mlx` loads the model a request names; this dispatch sends \
                 `mlx-community/Qwen3-30B`, which may replace the model it holds. (#316)"
            )
        );
        assert_eq!(super::switch_notice_for("lms", Loading::Explicit, None, "m"), None);
    }

    #[test]
    fn the_switch_notice_is_quiet_when_the_engine_can_hold_only_the_model_sent() {
        use darkmux_profiles::engine::Loading;
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let notice = |held: Option<Vec<String>>| super::switch_notice_for("mlx", Loading::Unknown, held.as_deref(), "m");
        assert_eq!(notice(Some(ids(&["m"]))), None, "it can hold only the model sent");
        assert_eq!(notice(Some(ids(&[]))), None, "it holds nothing, so nothing is replaced");
        assert!(notice(Some(ids(&["m", "other"]))).is_some(), "it could be holding `other`");
        assert!(notice(Some(ids(&["other"]))).is_some(), "it could be holding `other`");
        assert!(notice(None).is_some(), "it can't say what it holds");
    }

    /// Answers only residency and catalog; `None` fails that probe.
    struct HoldingEngine {
        residency: darkmux_profiles::engine::Residency,
        resident: Option<Vec<String>>,
        listed: Option<Vec<String>>,
    }

    impl darkmux_profiles::engine::Engine for HoldingEngine {
        fn capabilities(&self) -> darkmux_profiles::engine::Capabilities {
            let mut caps = darkmux_profiles::engine::OpenAiCompatible::new("x", "http://127.0.0.1:9/v1").capabilities();
            caps.residency = self.residency;
            caps
        }
        fn name(&self) -> String {
            "holding".into()
        }
        fn loaded(&self) -> anyhow::Result<Vec<darkmux_types::LoadedModel>> {
            unimplemented!()
        }
        fn catalog(&self) -> anyhow::Result<Vec<darkmux_profiles::engine::ModelMeta>> {
            let listed = self.listed.clone().ok_or_else(|| anyhow::anyhow!("unlisted"))?;
            let template = darkmux_profiles::engine::ModelMeta {
                publisher: String::new(),
                display_name: String::new(),
                model_key: String::new(),
                size_bytes: 0,
                params_string: None,
                architecture: None,
                max_context_length: None,
                trained_for_tool_use: false,
                model_type: "llm".into(),
                load_names: Vec::new(),
            };
            Ok(listed.into_iter().map(|model_key| darkmux_profiles::engine::ModelMeta { model_key, ..template.clone() }).collect())
        }
        fn unload(&self, _: &str) -> anyhow::Result<()> {
            unimplemented!()
        }
        fn host(&self) -> Option<Box<dyn darkmux_gestalt::ModelHost>> {
            None
        }
        fn resident_ids(&self) -> anyhow::Result<Vec<String>> {
            self.resident.clone().ok_or_else(|| anyhow::anyhow!("unreported"))
        }
        fn version(&self) -> Option<String> {
            None
        }
        fn ledger(&self) -> darkmux_profiles::model_ledger::ModelLedger {
            unimplemented!()
        }
        fn binary(&self) -> Option<(String, darkmux_types::config_access::Source)> {
            None
        }
    }

    #[test]
    fn what_an_engine_could_hold_is_its_residents_or_else_its_listing() {
        use darkmux_profiles::engine::Residency::{NotReported, Reported};
        let ids = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let could_hold = |residency, resident, listed| super::models_it_could_hold(&HoldingEngine { residency, resident, listed });
        assert_eq!(could_hold(Reported, ids(&["a"]), ids(&["a", "b"])), ids(&["a"]));
        assert_eq!(could_hold(NotReported, ids(&["a"]), ids(&["a", "b"])), ids(&["a", "b"]));
        assert_eq!(could_hold(Reported, None, ids(&["a"])), None);
        assert_eq!(could_hold(NotReported, ids(&["a"]), None), None);
    }

    fn models_listing_server(ids: &'static [&'static str], requests: usize) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let mut chunk = [0u8; 4096];
                let _ = stream.read(&mut chunk);
                let data: Vec<_> = ids.iter().map(|id| serde_json::json!({ "id": id })).collect();
                let body = serde_json::json!({ "object": "list", "data": data }).to_string();
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        format!("http://127.0.0.1:{port}/v1")
    }

    #[test]
    #[serial]
    fn the_switch_notice_reads_what_the_default_engine_lists() {
        let dir = tempfile::tempdir().unwrap();
        let notice_with = |ids: &'static [&'static str]| {
            let url = models_listing_server(ids, 1);
            let reg = dir.path().join("profiles.json");
            std::fs::write(&reg, serde_json::json!({ "profiles": {"p": {"models": [{"id": "m"}]}}, "endpoints": {"azure": {"url": url}} }).to_string()).unwrap();
            let model = darkmux_types::ProfileModel::hosted_for_test("m", None, serde_json::json!({ "url": url }));
            unsafe {
                std::env::set_var("DARKMUX_PROFILES", &reg);
                std::env::set_var("DARKMUX_DEFAULT_ENGINE", "azure");
            }
            let notice = super::engine_switch_notice(&model);
            unsafe {
                std::env::remove_var("DARKMUX_DEFAULT_ENGINE");
                std::env::remove_var("DARKMUX_PROFILES");
            }
            notice
        };
        assert_eq!(notice_with(&["m"]), None, "the server lists only the model sent");
        assert!(notice_with(&["m", "other"]).is_some(), "the server could be holding `other`");
    }

    #[test]
    #[serial]
    fn only_a_model_on_the_default_engine_gets_the_switch_notice() {
        // `hosted_for_test` names its endpoint `azure`.
        let model = darkmux_types::ProfileModel::hosted_for_test("m", None, serde_json::json!({ "url": "http://127.0.0.1:9/v1" }));
        let dir = tempfile::tempdir().unwrap();
        let reg = dir.path().join("profiles.json");
        std::fs::write(&reg, r#"{"profiles": {"p": {"models": [{"id": "m"}]}}, "endpoints": {"azure": {"url": "http://127.0.0.1:9/v1"}, "mlx": {"url": "http://127.0.0.1:8/v1"}}}"#).unwrap();
        unsafe {
            std::env::set_var("DARKMUX_PROFILES", &reg);
            std::env::set_var("DARKMUX_DEFAULT_ENGINE", "azure");
        }
        let on_default = super::engine_switch_notice(&model);
        unsafe { std::env::set_var("DARKMUX_DEFAULT_ENGINE", "mlx") };
        let elsewhere = super::engine_switch_notice(&model);
        unsafe {
            std::env::remove_var("DARKMUX_DEFAULT_ENGINE");
            std::env::remove_var("DARKMUX_PROFILES");
        }
        assert!(on_default.is_some_and(|n| n.contains("`azure` loads the model a request names")));
        assert_eq!(elsewhere, None, "a model on `azure` while the default engine is `mlx`");
        assert_eq!(super::engine_switch_notice(&darkmux_types::ProfileModel::default()), None);
    }

    #[test]
    fn a_loopback_endpoint_reaches_the_host_from_the_container() {
        let url_for = |endpoint: &str| {
            let pm = darkmux_types::ProfileModel::hosted_for_test("m", None, serde_json::json!({ "url": endpoint }));
            let t = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
            super::agentic_brain_flags(Some(&t), darkmux_sandbox::BackendKind::Docker).0.unwrap()
        };
        assert_eq!(url_for("http://127.0.0.1:8080/v1"), "http://host.docker.internal:8080/v1/chat/completions");
        assert_eq!(url_for("http://localhost:8080/v1"), "http://host.docker.internal:8080/v1/chat/completions");
        assert_eq!(url_for("https://h.example/v1"), "https://h.example/v1/chat/completions");
    }

    #[test]
    #[serial]
    fn the_context_window_with_a_role_is_the_selected_models() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let pf = state.join("profiles-2902-brief.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"mixed":{"default_model":"generalist","models":[
                    {"id":"generalist","n_ctx":32000,"capabilities":{"reasoning":1.0}},
                    {"id":"codestar","n_ctx":128000,"capabilities":{"code":1.0}}]}},
                "default_profile":"mixed"}"#,
        )
        .unwrap();
        assert_eq!(resolve_context_window_internal(Some("coder"), None, pf.to_str()).unwrap(), Some(128_000));
        assert_eq!(resolve_context_window_internal(None, None, pf.to_str()).unwrap(), Some(32_000));
    }

    #[test]
    fn build_docker_run_argv_emits_chat_url_without_stdin_flags_when_no_auth() {
        let mut config = base_argv_config();
        config.remote_chat_url = Some("https://api.openai.com/v1/chat/completions".to_string());
        config.remote_needs_auth = false;
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.windows(2).any(|w| w[0] == "--chat-url"
                && w[1] == "https://api.openai.com/v1/chat/completions"),
            "expected --chat-url with the exact URL: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a == "--auth-header-stdin" || a == "-i"),
            "no auth needed ⇒ no stdin-piping flags: {argv:?}"
        );
    }

    #[test]
    fn build_docker_run_argv_emits_stdin_flags_when_auth_needed() {
        let mut config = base_argv_config();
        config.remote_chat_url = Some(
            "https://x.cognitiveservices.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2025-01-01-preview"
                .to_string(),
        );
        config.remote_needs_auth = true;
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.iter().any(|a| a == "-i"),
            "expected -i (keep stdin open) so the container can receive the auth header: {argv:?}"
        );
        assert!(
            argv.iter().any(|a| a == "--auth-header-stdin"),
            "expected --auth-header-stdin (no value — never a file path): {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a.contains("api-key") || a.contains("Bearer") || a.contains(".auth-header")),
            "argv must never carry the auth header name/value or a file path: {argv:?}"
        );
    }


    #[test]
    fn role_wants_agentic_remote_true_for_nonempty_allow() {
        use crate::types::{EscalationContract, Role, ToolPalette};
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "code-reviewer".into(),
            description: "test".into(),
            skills: vec![],
            tool_palette: ToolPalette {
                allow: vec!["read".into(), "exec".into()],
                deny: vec![],
            },
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: None,
            feedback_templates: None,
        };
        assert!(role_wants_agentic_remote(&role));
    }

    #[test]
    fn role_wants_agentic_remote_false_for_empty_allow() {
        use crate::types::{EscalationContract, Role, ToolPalette};
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "pr-reviewer".into(),
            description: "test".into(),
            skills: vec![],
            tool_palette: ToolPalette::default(), // empty allow — the pr-reviewer shape
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: None,
            feedback_templates: None,
        };
        assert!(
            !role_wants_agentic_remote(&role),
            "a tool-less role must stay on the light single-shot remote path"
        );
    }


    #[test]
    fn write_remote_auth_header_stdin_sends_expected_json_over_the_pipe() {
        use std::io::Read;
        use std::process::{Command, Stdio};
        // `cat` echoes stdin: a stand-in for the container reading its stdin at startup.
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawning cat");
        let mut stdin = child.stdin.take().expect("stdin piped");
        let brain = ("api-key".to_string(), "super-secret-do-not-log".to_string());
        write_auth_headers_stdin(&mut stdin, Some(&brain), None).unwrap();
        drop(stdin); // EOF — cat exits once its input closes

        let mut out = String::new();
        child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
        child.wait().unwrap();

        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["header"], "api-key");
        assert_eq!(v["value"], "super-secret-do-not-log");
    }

    #[test]
    fn the_stdin_auth_blob_carries_the_compactor_header_beside_the_brains() {
        let brain = ("api-key".to_string(), "b".to_string());
        let compactor = ("Authorization".to_string(), "Bearer c".to_string());
        assert_eq!(
            auth_headers_stdin_body(Some(&brain), None),
            serde_json::json!({ "header": "api-key", "value": "b" }).to_string(),
            "a dispatch with no compactor auth writes exactly what it did before"
        );
        let both: serde_json::Value = serde_json::from_str(&auth_headers_stdin_body(Some(&brain), Some(&compactor))).unwrap();
        assert_eq!((both["header"].as_str(), both["value"].as_str()), (Some("api-key"), Some("b")));
        assert_eq!((both["compactor"]["header"].as_str(), both["compactor"]["value"].as_str()), (Some("Authorization"), Some("Bearer c")));
        let only: serde_json::Value = serde_json::from_str(&auth_headers_stdin_body(None, Some(&compactor))).unwrap();
        assert!(only.get("header").is_none(), "{only}");
        assert_eq!(only["compactor"]["value"], "Bearer c");
    }

    #[test]
    fn build_docker_run_argv_carries_an_unmanaged_compactor_endpoint() {
        let plain = build_docker_run_argv(&base_argv_config());
        for flag in ["--compactor-chat-url", "--compactor-dialect", "--compactor-auth-header-stdin", "-i"] {
            assert!(!plain.iter().any(|a| a == flag), "`{flag}` on a plain dispatch: {plain:?}");
        }
        let mut config = base_argv_config();
        config.compaction.compactor_chat_url = Some("http://host.docker.internal:8080/v1/chat/completions".into());
        config.compaction.compactor_dialect = Some(darkmux_types::Dialect::ChatCompletionsMaxTokens);
        config.compactor_needs_auth = true;
        let argv = build_docker_run_argv(&config);
        assert!(argv.windows(2).any(|w| w[0] == "--compactor-chat-url" && w[1] == "http://host.docker.internal:8080/v1/chat/completions"), "{argv:?}");
        assert!(argv.windows(2).any(|w| w[0] == "--compactor-dialect" && w[1] == "chat-completions-max-tokens"), "{argv:?}");
        assert!(argv.iter().any(|a| a == "--compactor-auth-header-stdin"), "{argv:?}");
        let fence = argv.iter().position(|a| a == "--").unwrap();
        assert!(argv[..fence].iter().any(|a| a == "-i"), "stdin is kept open for the compactor's header: {argv:?}");
        assert!(!argv.iter().any(|a| a == "--auth-header-stdin"), "the brain has no header here: {argv:?}");
    }

    #[test]
    fn apply_unmanaged_compactor_points_the_compactor_at_its_endpoint() {
        let reg = {
            let mut r: darkmux_types::ProfileRegistry = serde_json::from_str(
                r#"{"profiles":{},"endpoints":{"mlx":{"url":"http://127.0.0.1:8080/v1","dialect":"chat-completions-max-tokens"}},
                    "internal":{"utility":{"id":"mlx-util","n_ctx":16384,"endpoint":"mlx"}}}"#,
            )
            .unwrap();
            r.materialize_endpoints();
            r
        };
        let utility = crate::target::utility_target_in(&reg).unwrap().unwrap();
        let mut c = crate::dispatch::CompactionDispatchArgs { compactor_model: Some("mlx-util".into()), context_window: Some(32_000), ..Default::default() };
        assert_eq!(apply_unmanaged_compactor(&mut c, "mlx-util", &utility, "http://x/v1/chat/completions".into()), None);
        assert_eq!(c.compactor_model.as_deref(), Some("mlx-util"), "the bare id, never `darkmux:`");
        assert_eq!(c.compactor_chat_url.as_deref(), Some("http://x/v1/chat/completions"));
        assert_eq!(c.compactor_dialect, Some(darkmux_types::Dialect::ChatCompletionsMaxTokens));
        assert_eq!(c.compactor_context_window, Some(16_384), "the binding's own window");

        let mut undeclared = utility.clone();
        undeclared.n_ctx = None;
        let mut c = crate::dispatch::CompactionDispatchArgs { compactor_model: Some("mlx-util".into()), context_window: Some(32_000), ..Default::default() };
        assert_eq!(apply_unmanaged_compactor(&mut c, "mlx-util", &undeclared, "u".into()), None);
        assert_eq!(c.compactor_context_window, Some(32_000), "the primary's, as the named fallback");
        let mut c = crate::dispatch::CompactionDispatchArgs { compactor_model: Some("mlx-util".into()), ..Default::default() };
        let refusal = apply_unmanaged_compactor(&mut c, "mlx-util", &undeclared, "u".into()).expect("no window, no compaction");
        assert!(refusal.contains("refusing compaction"), "{refusal}");
        assert_eq!((c.compactor_model, c.compactor_chat_url), (None, None));

        let set = crate::dispatch::CompactionDispatchArgs { compactor_chat_url: Some("u".into()), ..Default::default() };
        let ce = compactor_endpoint_for(&set, Some(&utility), None);
        assert_eq!(ce.id.as_deref(), Some("mlx"));
        assert!(ce.label.contains("127.0.0.1") && ce.label.contains("mlx-util"), "{ce:?}");
        let lm = compactor_endpoint_for(&crate::dispatch::CompactionDispatchArgs::default(), Some(&utility), None);
        assert_eq!(lm, CompactorEndpoint { label: crate::usage::lmstudio_endpoint(None), id: None }, "no compactor URL, LM Studio as before");
    }

    #[test]
    fn build_docker_run_argv_compaction_strategy_narrative_is_kebab() {
        // The runtime rejects an unknown flag value, so the kebab string must be exact.
        let mut config = base_argv_config();
        config.compaction.strategy = Some(darkmux_types::CompactionStrategy::Narrative);
        let argv = build_docker_run_argv(&config);
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--compact-strategy" && w[1] == "narrative"),
            "Narrative must map to the kebab `narrative`, got: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a == "Narrative"),
            "must not emit the enum's Debug form: {argv:?}"
        );
    }

    #[test]
    fn build_docker_run_argv_empty_allowed_tools_is_block_all_not_omitted() {
        // `Some(vec![])` emits an empty `--allowed-tools` (block all); `None` omits the flag (full catalog).
        let mut empty = base_argv_config();
        empty.allowed_tools = Some(vec![]);
        let empty_argv = build_docker_run_argv(&empty);
        let pos = empty_argv
            .iter()
            .position(|a| a == "--allowed-tools")
            .expect("Some(empty) must still emit --allowed-tools");
        assert_eq!(
            empty_argv[pos + 1], "",
            "block-all is the empty CSV, got: {:?}",
            empty_argv[pos + 1]
        );

        let none_argv = build_docker_run_argv(&base_argv_config());
        assert!(
            !none_argv.iter().any(|a| a == "--allowed-tools"),
            "None must omit the flag entirely (allow-all): {none_argv:?}"
        );
    }

    #[test]
    fn build_docker_run_argv_empty_feedback_object_omits_flag() {
        let mut empty = base_argv_config();
        empty.feedback_templates = serde_json::json!({});
        assert!(
            !build_docker_run_argv(&empty)
                .iter()
                .any(|a| a == "--feedback-templates-json"),
            "empty feedback object must omit the flag"
        );

        let mut filled = base_argv_config();
        filled.feedback_templates = serde_json::json!({ "cycle": "regroup" });
        assert!(
            build_docker_run_argv(&filled)
                .iter()
                .any(|a| a == "--feedback-templates-json"),
            "non-empty feedback object must emit the flag"
        );
    }

    #[test]
    fn docker_command_from_argv_uses_argv0_as_program_not_an_arg() {
        let config = DockerRunConfig {
            host_identity: None,
            output_schema: None,
            container_name: "darkmux-dispatch-reg".to_string(),
            workspace: PathBuf::from("/tmp/ws"),
            host_out: PathBuf::from("/tmp/out"),
            mod_attachment_mounts: Vec::new(),
            inject: false,
            runtime_binary: None,
            runtime_leading_args: Vec::new(),
            image: "darkmux-runtime:latest".to_string(),
            role_id: "test-role".to_string(),
            execution: darkmux_types::execution_id::ExecutionId::parse("exec-test").unwrap(),
            model: "default-model".to_string(),
            system_prompt: "Basic role.".to_string(),
            message: "Hello world".to_string(),
            json: false,
            allowed_tools: None,
            compaction: crate::dispatch::CompactionDispatchArgs::default(),
            feedback_templates: serde_json::Value::Null,
            cache_dir: Some(PathBuf::from("/tmp/cache")),
            feedback_injection: true,
            turn_delay_ms: 0,
            detection_policy: darkmux_types::config::DetectionPolicy::Conclude,
            inactivity_timeout_seconds: 600,
            inactivity_timeout_seconds_source: crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::BuiltIn,
            ),
            max_pause_ms_env: None,
            remote_chat_url: None,
            remote_needs_auth: false,
            compactor_needs_auth: false,
            dialect: None,
            assistant_prefill: None,
            base_url_override: None,
            workspace_read_only: false,
            workdir_git_read_only: None,
            resume_checkpoint: false,
            container_host_access: darkmux_platform::ContainerHostAccess::Builtin,
            container_user: darkmux_platform::ContainerUser::Image,
            toolchain: Default::default(),
        };
        let argv = build_docker_run_argv(&config);
        let cmd = docker_command_from_argv(&argv);

        assert_eq!(cmd.get_program().to_str().unwrap(), "docker");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args.first().map(String::as_str),
            Some("run"),
            "args must start at `run`, not a second `docker`: {args:?}"
        );
        assert_eq!(args.get(1).map(String::as_str), Some("--rm"));
        assert!(
            !args.contains(&"docker".to_string()),
            "no spurious `docker` in the arguments (the #975 `docker docker run` bug): {args:?}"
        );
    }


    #[serial]
    #[test]
    fn strict_selection_enabled_reads_env_truthy_values() {
        let prev = std::env::var("DARKMUX_STRICT_SELECTION").ok();

        unsafe { std::env::remove_var("DARKMUX_STRICT_SELECTION"); }
        assert!(!strict_selection_enabled(), "unset ⇒ off (back-compat default)");

        for truthy in ["1", "true", "TRUE", "Yes", " on "] {
            unsafe { std::env::set_var("DARKMUX_STRICT_SELECTION", truthy); }
            assert!(strict_selection_enabled(), "`{truthy}` should enable strict mode");
        }
        for falsy in ["0", "false", "no", "off", ""] {
            unsafe { std::env::set_var("DARKMUX_STRICT_SELECTION", falsy); }
            assert!(!strict_selection_enabled(), "`{falsy}` should NOT enable strict mode");
        }

        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_STRICT_SELECTION", v) },
            None => unsafe { std::env::remove_var("DARKMUX_STRICT_SELECTION") },
        }
    }

    #[test]
    fn apply_compaction_flags_omits_when_all_none() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs::default();
        apply_compaction_flags(&mut args, &compaction);
        assert!(
            !args.iter().any(|a| a.starts_with("--compact") || a == "--context-window"),
            "default config should emit no compaction flags; got {args:?}"
        );
    }

    #[test]
    fn apply_compaction_flags_emits_threshold_when_set() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs {
                compactor_context_window: None,
            threshold_tokens: Some(35_000),
            ..Default::default()
        };
        apply_compaction_flags(&mut args, &compaction);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--compact-threshold-tokens" && w[1] == "35000"),
            "expected --compact-threshold-tokens 35000; got {args:?}"
        );
    }

    #[test]
    fn ensure_context_window_fills_when_none() {
        let mut c = crate::dispatch::CompactionDispatchArgs::default();
        assert_eq!(c.context_window, None);
        ensure_context_window(&mut c, Some(101_000));
        assert_eq!(c.context_window, Some(101_000));
    }

    #[test]
    fn ensure_context_window_preserves_existing() {
        let mut c = crate::dispatch::CompactionDispatchArgs {
            context_window: Some(50_000),
            ..Default::default()
        };
        ensure_context_window(&mut c, Some(101_000));
        assert_eq!(
            c.context_window,
            Some(50_000),
            "an already-set window must win over the fallback"
        );
    }

    #[test]
    fn ensure_context_window_stays_none_without_fallback() {
        let mut c = crate::dispatch::CompactionDispatchArgs::default();
        ensure_context_window(&mut c, None);
        assert_eq!(c.context_window, None);
    }

    #[test]
    fn ensure_context_window_then_apply_emits_flag() {
        let mut args: Vec<String> = Vec::new();
        let mut compaction = crate::dispatch::CompactionDispatchArgs::default();
        ensure_context_window(&mut compaction, Some(262_144));
        apply_compaction_flags(&mut args, &compaction);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--context-window" && w[1] == "262144"),
            "expected --context-window 262144 after the guard; got {args:?}"
        );
    }

    #[test]
    fn apply_compaction_flags_emits_all_when_set() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs {
            compactor_context_window: None,
            threshold_tokens: Some(45_000),
            compactor_model: Some("custom-compactor".to_string()),
            threshold_ratio: Some(0.35),
            context_window: Some(101_000),
            strategy: Some(darkmux_types::CompactionStrategy::StructuredSlot),
            bail_after_compactions: None,
            custom_instructions: None,
            compactor_chat_url: None,
            compactor_dialect: None,
        };
        apply_compaction_flags(&mut args, &compaction);
        assert!(args.iter().any(|a| a == "--compact-threshold-tokens"));
        assert!(args.iter().any(|a| a == "45000"));
        assert!(args.iter().any(|a| a == "--compactor-model"));
        assert!(args.iter().any(|a| a == "custom-compactor"));
        assert!(args.iter().any(|a| a == "--compact-threshold-ratio"));
        assert!(args.iter().any(|a| a == "--context-window"));
        assert!(args.iter().any(|a| a == "101000"));
        assert!(args.iter().any(|a| a == "--compact-strategy"));
        assert!(args.iter().any(|a| a == "structured-slot"));
    }

    #[test]
    fn apply_compaction_flags_emits_bail_when_set() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs {
            bail_after_compactions: Some(3),
            custom_instructions: None,
            ..Default::default()
        };
        apply_compaction_flags(&mut args, &compaction);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--bail-after-compactions" && w[1] == "3"),
            "expected --bail-after-compactions 3; got {args:?}"
        );
    }

    #[test]
    fn apply_compaction_flags_omits_bail_when_none() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs::default();
        apply_compaction_flags(&mut args, &compaction);
        assert!(
            !args.iter().any(|a| a == "--bail-after-compactions"),
            "no bail flag should appear when bail_after_compactions is None; got {args:?}"
        );
    }

    #[test]
    fn apply_compaction_flags_emits_custom_instructions_when_set() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs {
            custom_instructions: Some(
                "Preserve verbatim X / list active files with what was learned".into(),
            ),
            ..Default::default()
        };
        apply_compaction_flags(&mut args, &compaction);
        assert!(
            args.windows(2).any(|w| w[0] == "--compactor-custom-instructions"
                && w[1] == "Preserve verbatim X / list active files with what was learned"),
            "expected --compactor-custom-instructions with operator text; got {args:?}"
        );
    }

    #[test]
    fn apply_compaction_flags_omits_custom_instructions_when_none() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs::default();
        apply_compaction_flags(&mut args, &compaction);
        assert!(
            !args.iter().any(|a| a == "--compactor-custom-instructions"),
            "no custom-instructions flag should appear when None; got {args:?}"
        );
    }

    #[test]
    fn apply_compaction_flags_strategy_only_emits_just_strategy_flag() {
        let mut args: Vec<String> = Vec::new();
        let compaction = crate::dispatch::CompactionDispatchArgs {
            strategy: Some(darkmux_types::CompactionStrategy::StructuredSlot),
            ..Default::default()
        };
        apply_compaction_flags(&mut args, &compaction);
        assert!(args.windows(2).any(|w| w[0] == "--compact-strategy" && w[1] == "structured-slot"));
        assert!(!args.iter().any(|a| a == "--compact-threshold-tokens"));
        assert!(!args.iter().any(|a| a == "--context-window"));
    }

    #[test]
    fn from_profile_reads_typed_strategy_field() {
        use darkmux_types::{
            CompactionStrategy, Profile, ProfileModel, ProfileRuntime,
            RuntimeCompactionConfig,
        };
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary".into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: Some(CompactionStrategy::StructuredSlot),
                    threshold_tokens: None,
                    threshold_ratio: None,
                    tier1: None,
                    tier2: None,
                    reserve: None,
                    custom_instructions: None,
                    extras: Default::default(),
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert_eq!(args.strategy, Some(CompactionStrategy::StructuredSlot));
    }

    #[test]
    fn from_profile_derives_bail_after_compactions_from_reserve() {
        use darkmux_types::{
            Profile, ProfileModel, ProfileRuntime, ReserveConfig,
            RuntimeCompactionConfig,
        };
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: None,
                    threshold_tokens: None,
                    threshold_ratio: None,
                    tier1: None,
                    tier2: None,
                    reserve: Some(ReserveConfig {
                        bail_after_token_count: None,
                        bail_after_compactions: Some(3),
                    }),
                    custom_instructions: None,
                    extras: Default::default(),
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert_eq!(args.bail_after_compactions, Some(3));
    }

    #[test]
    fn from_profile_endpoint_default_model_without_n_ctx_yields_no_context_window() {
        use darkmux_types::{ModelEndpoint, Profile, ProfileModel};
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: Some(ModelEndpoint {
                    url: Some("https://example.azure.com/openai".into()),
                    ..Default::default()
                }),
                extras: Default::default(),
                id: "gpt-remote".into(),
                n_ctx: None,
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: None,
            use_when: None,
        };
        assert_eq!(crate::dispatch::profile_default_window(&profile), None, "no declared n_ctx ⇒ no window");
    }

    #[test]
    fn apply_role_override_overlays_role_bail_on_top_of_profile() {
        use crate::dispatch::CompactionDispatchArgs;
        use crate::types::{EscalationContract, Role, ToolPalette};
        let mut args = CompactionDispatchArgs {
            bail_after_compactions: Some(5), // profile default
            ..Default::default()
        };
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "coder".into(),
            description: "test".into(),
            skills: vec![],
            tool_palette: ToolPalette::default(),
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: Some(2), // role pin
            role_family: None,
            feedback_templates: None,
        };
        args.apply_role_override(&role);
        assert_eq!(args.bail_after_compactions, Some(2), "role pin wins");
    }

    #[test]
    fn apply_role_override_preserves_profile_default_when_role_unset() {
        use crate::dispatch::CompactionDispatchArgs;
        use crate::types::{EscalationContract, Role, ToolPalette};
        let mut args = CompactionDispatchArgs {
            bail_after_compactions: Some(5), // profile default
            ..Default::default()
        };
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "coder".into(),
            description: "test".into(),
            skills: vec![],
            tool_palette: ToolPalette::default(),
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None, // role didn't pin
            role_family: None,
            feedback_templates: None,
        };
        args.apply_role_override(&role);
        assert_eq!(
            args.bail_after_compactions,
            Some(5),
            "profile fallback survives when role doesn't pin"
        );
    }

    #[test]
    fn from_profile_bail_after_compactions_is_none_when_reserve_absent() {
        use darkmux_types::{
            Profile, ProfileModel, ProfileRuntime, RuntimeCompactionConfig,
        };
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: None,
                    threshold_tokens: None,
                    threshold_ratio: None,
                    tier1: None,
                    tier2: None,
                    reserve: None,
                    custom_instructions: None,
                    extras: Default::default(),
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert_eq!(args.bail_after_compactions, None);
    }

    #[test]
    fn from_profile_derives_typed_threshold() {
        use darkmux_types::{
            Profile, ProfileModel, ProfileRuntime, RuntimeCompactionConfig,
        };
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: None,
                    threshold_tokens: Some(40_000),
                    threshold_ratio: None,
                    tier1: None,
                    tier2: None,
                    reserve: None,
                    custom_instructions: None,
                    extras: Default::default(),
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert_eq!(args.threshold_tokens, Some(40_000));
        assert_eq!(args.context_window, None, "(#2902) the window is the selected model's, filled at dispatch");
        assert_eq!(crate::dispatch::profile_default_window(&profile), Some(100_000), "primary n_ctx");
    }

    #[test]
    fn from_profile_derives_typed_threshold_ratio() {
        use darkmux_types::{
            Profile, ProfileModel, ProfileRuntime, RuntimeCompactionConfig,
        };
        let mut extras = serde_json::Map::new();
        extras.insert(
            "model".into(),
            serde_json::json!("lmstudio/qwen3-4b-instruct-2507"),
        );
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(101_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: None,
                    threshold_tokens: None,
                    threshold_ratio: Some(0.35),
                    tier1: None,
                    tier2: None,
                    reserve: None,
                    custom_instructions: None,
                    extras,
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert_eq!(args.threshold_ratio, Some(0.35));
        assert!(
            args.compactor_model.is_none(),
            "clean break: openclaw extras `model` must NOT auto-populate compactor_model \
             (would pass `lmstudio/<id>` prefix to LMStudio's direct API → HTTP 400)"
        );
        assert_eq!(args.context_window, None);
        assert_eq!(crate::dispatch::profile_default_window(&profile), Some(101_000));
    }

    #[test]
    fn from_profile_ignores_openclaw_maxhistoryshare_extras() {
        use darkmux_types::{
            Profile, ProfileModel, ProfileRuntime, RuntimeCompactionConfig,
        };
        let mut extras = serde_json::Map::new();
        extras.insert("maxHistoryShare".into(), serde_json::json!(0.35));
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: None,
                    threshold_tokens: None,
                    threshold_ratio: None,
                    tier1: None,
                    tier2: None,
                    reserve: None,
                    custom_instructions: None,
                    extras,
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert!(
            args.threshold_ratio.is_none(),
            "clean break: openclaw extras must NOT auto-populate threshold_ratio"
        );
    }

    #[test]
    fn from_profile_reads_typed_custom_instructions() {
        use darkmux_types::{
            Profile, ProfileModel, ProfileRuntime, RuntimeCompactionConfig,
        };
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: None,
                    threshold_tokens: None,
                    threshold_ratio: None,
                    tier1: None,
                    tier2: None,
                    reserve: None,
                    custom_instructions: Some(
                        "Preserve verbatim X / list active files".into(),
                    ),
                    extras: Default::default(),
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert_eq!(
            args.custom_instructions.as_deref(),
            Some("Preserve verbatim X / list active files")
        );
    }

    #[test]
    fn from_profile_ignores_openclaw_custom_instructions_extras() {
        use darkmux_types::{
            Profile, ProfileModel, ProfileRuntime, RuntimeCompactionConfig,
        };
        let mut extras = serde_json::Map::new();
        extras.insert(
            "customInstructions".into(),
            serde_json::json!("openclaw-shape passthrough — must be ignored by internal runtime"),
        );
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: Some(ProfileRuntime {
                context_tokens: None,
                compaction: Some(RuntimeCompactionConfig {
                    strategy: None,
                    threshold_tokens: None,
                    threshold_ratio: None,
                    tier1: None,
                    tier2: None,
                    reserve: None,
                    custom_instructions: None,
                    extras,
                }),
            }),
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert!(
            args.custom_instructions.is_none(),
            "schema isolation: openclaw extras[customInstructions] must NOT auto-populate typed custom_instructions"
        );
    }

    #[test]
    fn from_profile_handles_missing_compaction_block() {
        use darkmux_types::{Profile, ProfileModel};
        let profile = Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: "primary-x".into(),
                n_ctx: Some(50_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            runtime: None,
            use_when: None,
        };
        let args = crate::dispatch::CompactionDispatchArgs::from_profile(&profile);
        assert!(args.threshold_tokens.is_none());
        assert!(args.compactor_model.is_none());
        assert!(args.threshold_ratio.is_none());
        assert_eq!(args.context_window, None);
        assert_eq!(crate::dispatch::profile_default_window(&profile), Some(50_000));
    }


    #[test]
    #[serial]
    fn inactivity_timeout_defaults_when_env_unset() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS") };
        assert_eq!(darkmux_types::config_access::inactivity_timeout_seconds(), 600); // the config_access default
        if let Some(v) = prev {
            unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v) };
        }
    }

    #[test]
    #[serial]
    fn inactivity_timeout_reads_env_override() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "30") };
        assert_eq!(darkmux_types::config_access::inactivity_timeout_seconds(), 30);
        unsafe { std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS") };
        if let Some(v) = prev {
            unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v) };
        }
    }

    #[test]
    #[serial]
    fn inactivity_timeout_falls_back_on_garbage_env() {
        let prev = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "not-a-number") };
        assert_eq!(darkmux_types::config_access::inactivity_timeout_seconds(), 600); // the config_access default
        unsafe { std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS") };
        if let Some(v) = prev {
            unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v) };
        }
    }

    #[test]
    fn lock_deadline_survives_a_poisoned_mutex() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let deadline = Arc::new(Mutex::new(Instant::now()));

        let poisoner = Arc::clone(&deadline);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the deadline mutex");
        })
        .join();
        assert!(
            deadline.lock().is_err(),
            "precondition: the mutex must be poisoned"
        );

        let want = Instant::now() + Duration::from_secs(60);
        *super::lock_deadline(&deadline) = want;
        assert_eq!(*super::lock_deadline(&deadline), want);
    }

    /// (#457) The watchdog's polling and kill need a real container and are not covered here.
    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); contaminates a #[serial] counting test's DARKMUX_FLOWS_DIR tempdir if run concurrently with it
    fn tailer_compaction_event_resets_inactivity_deadline() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let inactivity_secs = 600u64;
        let original_deadline =
            Instant::now() - Duration::from_secs(3600); // 1hr in the past
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"compaction","seq":1,"generation":1,"before_messages":40,"after_messages":7,"summary_chars":1500}}"#
        )
        .unwrap();
        drop(f);

        let before_reset = Instant::now();
        state.poll_and_emit();
        let after_reset = Instant::now();

        let new_deadline = *shared.lock().unwrap();

        // 1 s of slop, so a slow CI does not make it brittle.
        let expected_min =
            before_reset + Duration::from_secs(inactivity_secs) - Duration::from_millis(50);
        let expected_max =
            after_reset + Duration::from_secs(inactivity_secs) + Duration::from_secs(1);
        assert!(
            new_deadline >= expected_min,
            "deadline must advance by ~inactivity_secs after compaction event; \
             saw new_deadline at less than expected_min"
        );
        assert!(
            new_deadline <= expected_max,
            "deadline must not advance by more than ~inactivity_secs; \
             saw new_deadline at more than expected_max (off by a multiplier?)"
        );
        assert!(
            new_deadline > original_deadline,
            "reset must overwrite the prior stale deadline"
        );
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record(), same as its neighbors
    fn tailer_rest_event_extends_the_deadline_past_the_rest_it_starts() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let inactivity_secs = 10u64;
        let shared = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(3600)));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );
        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(f, r#"{{"type":"runtime.rest","seq":3,"ts":1,"ms":60000,"reason":"thermal-duty-cycle"}}"#).unwrap();
        drop(f);
        let before = Instant::now();
        state.poll_and_emit();
        let new_deadline = *shared.lock().unwrap();
        assert!(
            new_deadline >= before + Duration::from_secs(inactivity_secs + 60) - Duration::from_millis(50),
            "a 60s rest must not leave the watchdog only {inactivity_secs}s of margin"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); contaminates a #[serial] counting test's DARKMUX_FLOWS_DIR tempdir if run concurrently with it
    fn tailer_non_progress_events_do_not_reset_inactivity_deadline() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{{"completion_tokens":100}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"model.reasoning","seq":1,"reasoning_chars":500,"reasoning_text":"thinking..."}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"model.streaming.start","seq":1,"ts":1234567890}}"#
        )
        .unwrap();
        drop(f);

        state.poll_and_emit();

        let unchanged_deadline = *shared.lock().unwrap();
        assert_eq!(
            unchanged_deadline, original_deadline,
            "non-progress events (turn / reasoning / streaming) must not \
             reset the inactivity deadline; only proof-of-work signals \
             (compaction, tool.completed) qualify"
        );
    }

    /// (#363) An answered compactor call is progress; an announced one is not.
    #[test]
    #[serial]
    fn tailer_finished_compactor_call_resets_inactivity_deadline() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let passed = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(passed));
        let mut state = TailerState::new(
            path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let start = "{\"type\":\"compaction.start\",\"generation\":1}\n";
        std::fs::write(&path, start).unwrap();
        state.poll_and_emit();
        assert_eq!(*shared.lock().unwrap(), passed, "a call that has not ended may be hung");
        let before = Instant::now();
        std::fs::write(&path, format!("{start}{{\"type\":\"compaction.call\",\"generation\":1,\"usage\":null}}\n")).unwrap();
        state.poll_and_emit();
        assert!(*shared.lock().unwrap() >= before + Duration::from_secs(600), "a full budget from the call's end");
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); contaminates a #[serial] counting test's DARKMUX_FLOWS_DIR tempdir if run concurrently with it
    fn tailer_tool_completed_event_resets_inactivity_deadline() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let inactivity_secs = 600u64;
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"tool.completed","seq":3,"tool_seq":0,"tool_name":"bash","args_chars":50,"result_chars":1024,"ok":true}}"#
        )
        .unwrap();
        drop(f);

        let before_reset = Instant::now();
        state.poll_and_emit();
        let after_reset = Instant::now();

        let new_deadline = *shared.lock().unwrap();
        let expected_min =
            before_reset + Duration::from_secs(inactivity_secs) - Duration::from_millis(50);
        let expected_max =
            after_reset + Duration::from_secs(inactivity_secs) + Duration::from_secs(1);
        assert!(
            new_deadline >= expected_min,
            "successful tool.completed must reset deadline by ~inactivity_secs"
        );
        assert!(
            new_deadline <= expected_max,
            "deadline must not advance more than ~inactivity_secs"
        );
        assert!(
            new_deadline > original_deadline,
            "reset must overwrite stale deadline"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); contaminates a #[serial] counting test's DARKMUX_FLOWS_DIR tempdir if run concurrently with it
    fn tailer_failed_tool_completed_does_not_reset_inactivity_deadline() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let inactivity_secs = 600u64;
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"tool.completed","seq":3,"tool_seq":0,"tool_name":"bash","args_chars":50,"result_chars":80,"ok":false}}"#
        )
        .unwrap();
        drop(f);

        state.poll_and_emit();

        let unchanged_deadline = *shared.lock().unwrap();
        assert_eq!(
            unchanged_deadline, original_deadline,
            "a failed tool.completed (ok:false) must NOT reset the deadline (#469)"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn run_tailer_real_thread_deadline_expires_on_silence_and_still_resets_on_live_activity() {
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        std::fs::create_dir_all(traj_path.parent().unwrap()).unwrap();

        let inactivity_secs_equiv = Duration::from_millis(400);
        // `run_tailer` takes whole seconds; rounded up past the sub-second budget this test waits on.
        let inactivity_secs = 1u64;
        let deadline = Arc::new(Mutex::new(Instant::now() + inactivity_secs_equiv));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let tailer_deadline = Arc::clone(&deadline);
        let tailer_stop = Arc::clone(&stop_flag);
        let out_dir = tmp.path().to_path_buf();
        // (#2643) A named spawn, so the env audit attributes this thread's reads.
        let handle = crate::concurrent_dispatch::spawn_detached_named(move || {
            run_tailer(
                out_dir,
                crate::test_session("sess-real-watchdog"), darkmux_types::execution_id::ExecutionId::mint(),
                "coder".into(),
                "darkmux:qwen3.6".into(),
                None, // (#2265) profile
                None, // (#2265) finding_sites
                None,
                None,
                tailer_stop,
                tailer_deadline,
                inactivity_secs,
                None,
                None, // (#2794) compactor_model
                None,
                None, // (#2902) endpoint
                None, // (#2902 step 5) endpoint id
                None, // (#3035) dispatch cap
                None, // (#2902 step 1b) compactor endpoint
                None, // (#2928) live sender
                DispatchStop::new(docker_sandbox("test-container")),
            )
        });

        {
            let mut f = std::fs::File::create(&traj_path).unwrap();
            writeln!(
                f,
                r#"{{"type":"tool.completed","seq":1,"tool_seq":0,"tool_name":"bash","args_chars":10,"result_chars":10,"ok":true}}"#
            )
            .unwrap();
        }
        // Room for the 250 ms poll cadence plus read and parse; 300 ms flaked on a loaded machine.
        thread::sleep(Duration::from_millis(600));
        let primed_deadline = *lock_deadline(&deadline);
        assert!(
            primed_deadline > Instant::now(),
            "the real tailer thread must have picked up the tool.completed and pushed the \
             deadline into the future before the silence window starts"
        );

        thread::sleep(Duration::from_millis(1200));

        let expired_deadline = *lock_deadline(&deadline);
        assert!(
            Instant::now() >= expired_deadline,
            "after real silence past the inactivity budget, the shared deadline must be in \
             the past — this is the exact condition the production watchdog thread polls \
             for (`now >= deadline`) to decide whether to kill; if this is still in the \
             future, something reset it with no corresponding proof-of-work write, which \
             would explain #2215's watchdog never firing"
        );

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&traj_path).unwrap();
            writeln!(
                f,
                r#"{{"type":"tool.completed","seq":2,"tool_seq":1,"tool_name":"bash","args_chars":10,"result_chars":10,"ok":true}}"#
            )
            .unwrap();
        }
        thread::sleep(Duration::from_millis(600));
        let revived_deadline = *lock_deadline(&deadline);
        assert!(
            revived_deadline > Instant::now(),
            "a live tool.completed written after the silence window must still reach the \
             running tailer thread and push the deadline back into the future"
        );

        stop_flag.store(true, Ordering::SeqCst);
        let _ = handle.join();

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); contaminates a #[serial] counting test's DARKMUX_FLOWS_DIR tempdir if run concurrently with it
    fn tailer_tool_completed_without_ok_field_resets_deadline() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let inactivity_secs = 600u64;
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        // No `ok` field: the shape from before #469.
        writeln!(
            f,
            r#"{{"type":"tool.completed","seq":3,"tool_seq":0,"tool_name":"bash","args_chars":50,"result_chars":1024}}"#
        )
        .unwrap();
        drop(f);

        state.poll_and_emit();

        let new_deadline = *shared.lock().unwrap();
        assert!(
            new_deadline > original_deadline,
            "missing ok defaults to success → deadline resets (backward compat)"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); contaminates a #[serial] counting test's DARKMUX_FLOWS_DIR tempdir if run concurrently with it
    fn tailer_multiple_proof_of_work_events_advance_to_latest() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let inactivity_secs = 600u64;
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"compaction","seq":1,"generation":1,"before_messages":40,"after_messages":7,"summary_chars":1500}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"tool.completed","seq":2,"tool_seq":0,"tool_name":"edit","args_chars":500,"result_chars":100}}"#
        )
        .unwrap();
        drop(f);

        let before_reset = Instant::now();
        state.poll_and_emit();

        let new_deadline = *shared.lock().unwrap();
        let expected_min =
            before_reset + Duration::from_secs(inactivity_secs) - Duration::from_millis(50);
        assert!(
            new_deadline >= expected_min,
            "deadline must reflect the latest reset, not stale to an earlier event"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); contaminates a #[serial] counting test's DARKMUX_FLOWS_DIR tempdir if run concurrently with it
    fn tailer_model_partial_resets_the_inactivity_deadline() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let inactivity_secs = 600u64;
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"model.partial","seq":4,"partial_index":120,"cumulative_chars":40960}}"#
        )
        .unwrap();
        drop(f);

        let before_reset = Instant::now();
        state.poll_and_emit();

        let new_deadline = *shared.lock().unwrap();
        let expected_min =
            before_reset + Duration::from_secs(inactivity_secs) - Duration::from_millis(50);
        assert!(
            new_deadline >= expected_min,
            "a streamed chunk (model.partial) must reset the inactivity \
             deadline — an actively generating model is not a hung dispatch"
        );
    }


    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record()
    fn tailer_runtime_rest_event_resets_inactivity_deadline() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;

        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");

        let inactivity_secs = 600u64;
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));

        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            inactivity_secs,
        );

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(f, r#"{{"type":"runtime.rest","seq":2,"ts":1234567890,"ms":500}}"#).unwrap();
        drop(f);

        let before_reset = Instant::now();
        state.poll_and_emit();

        let new_deadline = *shared.lock().unwrap();
        let expected_min =
            before_reset + Duration::from_secs(inactivity_secs) - Duration::from_millis(50);
        assert!(
            new_deadline >= expected_min,
            "a runtime.rest event must reset the inactivity deadline — a \
             deliberate inter-turn rest is not a stalled dispatch"
        );
        assert!(
            new_deadline > original_deadline,
            "reset must overwrite the prior stale deadline"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn handle_event_runtime_rest_emits_dispatch_rest_with_cumulative_totals() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-rest"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(r#"{"type":"runtime.rest","seq":1,"ts":1,"ms":500}"#);
        state.handle_event(r#"{"type":"runtime.rest","seq":2,"ts":2,"ms":500}"#);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");

        let contents = std::fs::read_to_string(&day_file).unwrap();
        let records: Vec<serde_json::Value> = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["session_id"] == crate::test_session("sess-rest").wire() && v["action"] == "dispatch.rest")
            .collect();

        assert_eq!(records.len(), 2, "one dispatch.rest record per runtime.rest event");

        assert_eq!(records[0]["payload"]["ms"], 500);
        assert_eq!(records[0]["payload"]["turn"], 1);
        assert_eq!(records[0]["payload"]["rest_ms"], 500, "first rest: running total = 500");
        assert_eq!(records[0]["payload"]["rests"], 1);

        assert_eq!(records[1]["payload"]["ms"], 500);
        assert_eq!(records[1]["payload"]["turn"], 2);
        assert_eq!(records[1]["payload"]["rest_ms"], 1000, "second rest: running total = 1000");
        assert_eq!(records[1]["payload"]["rests"], 2);
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn a_warn_policy_turn_warns_once_however_many_findings_it_has() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_c = lines.clone();
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-warn-once"),
            "coder".into(),
            "darkmux:m".into(),
        );
        state.warning_sink = Arc::new(move |l: &str| lines_c.lock().unwrap().push(l.to_string()));
        let gate = |seq: u64, obs: u64| {
            format!(
                r#"{{"type":"dispatch.gate.observation","seq":{seq},"ts":{obs},"tail_ratio":0.01,"degenerate":true,"acted":false,"policy":"warn","observation":{obs},"slice_chars":4002,"interval_tokens":1000}}"#
            )
        };
        state.handle_event(&gate(1, 1));
        state.handle_event(&gate(1, 2));
        state.handle_event(r#"{"type":"dispatch.checkpoint","seq":1,"ts":3,"tail_ratio":0.01,"verdict":"continue","policy":"warn","would_conclude":true}"#);
        let after_turn_1 = (state.summary.degeneracy_warnings, lines.lock().unwrap().clone());
        state.handle_event(&gate(2, 1));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        assert_eq!(after_turn_1.0, 1, "one warning for turn 1, however many findings");
        assert_eq!(after_turn_1.1.len(), 1, "{:?}", after_turn_1.1);
        assert!(
            after_turn_1.1[0].contains("turn 1") && after_turn_1.1[0].contains("policy = warn"),
            "{}",
            after_turn_1.1[0]
        );
        assert_eq!(state.summary.degeneracy_warnings, 2, "turn 2 warns again");
        assert_eq!(lines.lock().unwrap().len(), 2);
        let mut records = Vec::new();
        for e in std::fs::read_dir(tmp.path()).unwrap().flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            {
                for l in std::fs::read_to_string(&p).unwrap().lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(l) {
                        if v["session_id"] == crate::test_session("sess-warn-once").wire() && v["action"] == "dispatch.degeneracy.warning" {
                            records.push(v);
                        }
                    }
                }
            }
        }
        assert_eq!(records.len(), 2, "one record per turn: {records:?}");
        assert_eq!(records[0]["payload"]["turn_seq"], 1);
        assert_eq!(records[1]["payload"]["turn_seq"], 2);
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn a_warn_policy_finding_emits_a_warning_record_and_counts_it() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-warn"),
            "coder".into(),
            "darkmux:m".into(),
        );
        state.handle_event(r#"{"type":"dispatch.checkpoint","seq":3,"ts":1,"tail_ratio":0.1,"verdict":"continue","policy":"warn","would_conclude":true}"#);
        state.handle_event(r#"{"type":"dispatch.gate.observation","seq":4,"ts":2,"tail_ratio":0.2,"degenerate":true,"acted":false,"policy":"warn","observation":1,"slice_chars":4000}"#);
        state.handle_event(r#"{"type":"dispatch.checkpoint","seq":5,"ts":3,"tail_ratio":0.1,"verdict":"continue","policy":"record","would_conclude":true}"#);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        assert_eq!(state.summary.degeneracy_warnings, 2);
        let mut records = Vec::new();
        for e in std::fs::read_dir(tmp.path()).unwrap().flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            {
                for l in std::fs::read_to_string(&p).unwrap().lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(l) {
                        if v["session_id"] == crate::test_session("sess-warn").wire() && v["action"] == "dispatch.degeneracy.warning" {
                            records.push(v);
                        }
                    }
                }
            }
        }
        assert_eq!(records.len(), 2, "{records:?}");
        assert!(records.iter().all(|r| r["level"] == "warn"), "{records:?}");
        assert_eq!(records[0]["payload"]["source"], "checkpoint");
        assert_eq!(records[1]["payload"]["source"], "stream_gate");
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn handle_event_runtime_rest_forwards_reason_and_state_and_tracks_paced_rest_ms() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-paced-rest"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        // An older runtime image sends no `reason`: it reads as `turn_delay`, not paced.
        state.handle_event(r#"{"type":"runtime.rest","seq":1,"ts":1,"ms":500}"#);
        state.handle_event(r#"{"type":"runtime.rest","seq":2,"ts":2,"ms":500,"reason":"turn_delay"}"#);
        state.handle_event(
            r#"{"type":"runtime.rest","seq":3,"ts":3,"ms":2000,"reason":"thermal","state":"critical"}"#,
        );
        // A hand-written `pace.json` carries no state.
        state.handle_event(r#"{"type":"runtime.rest","seq":4,"ts":4,"ms":2000,"reason":"paused"}"#);

        assert_eq!(
            state.summary.fold.paced_rest_ms(), 4000,
            "only events 3 and 4 (reason != turn_delay) count as paced"
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");

        let contents = std::fs::read_to_string(&day_file).unwrap();
        let records: Vec<serde_json::Value> = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["session_id"] == crate::test_session("sess-paced-rest").wire() && v["action"] == "dispatch.rest")
            .collect();
        assert_eq!(records.len(), 4);

        assert_eq!(records[0]["payload"]["reason"], "turn_delay", "legacy no-reason event defaults");
        assert!(records[0]["payload"].get("state").is_none(), "no state key when the event carries none");

        assert_eq!(records[1]["payload"]["reason"], "turn_delay");

        assert_eq!(records[2]["payload"]["reason"], "thermal");
        assert_eq!(records[2]["payload"]["state"], "critical");

        assert_eq!(records[3]["payload"]["reason"], "paused");
        assert!(records[3]["payload"].get("state").is_none(), "no state key on the event -> no state key on the payload");
    }


    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn record_context_merges_under_payload_context_on_a_tool_completed_record() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-context"),
            "crawler".into(),
            "darkmux:qwen3.6".into(),
        )
        .with_record_context(Some(ctx(serde_json::json!({
            "workspace": "acme",
            "source": "acme-core",
            "sha": "abc123",
            "rule": ["swallowed-error"],
            "unit": "u-0001",
        }))));
        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":0,"tool_name":"create_finding","args":"{\"file\":\"a.rs\"}","result":"Recorded. 1 finding(s) so far, 39 remaining in this run's budget.","ok":true}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let contents = std::fs::read_to_string(&day_file).unwrap();
        let record = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["session_id"] == crate::test_session("sess-context").wire() && v["action"] == "dispatch.tool")
            .expect("a dispatch.tool record for the create_finding call");

        assert_eq!(record["payload"]["context"]["workspace"], "acme");
        assert_eq!(record["payload"]["context"]["source"], "acme-core");
        assert_eq!(record["payload"]["context"]["sha"], "abc123");
        assert_eq!(record["payload"]["context"]["unit"], "u-0001");
        assert_eq!(record["payload"]["tool_name"], "create_finding");
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn a_tool_completed_emission_rides_the_dispatch_tool_record_whole() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-emit"),
            "crawler".into(),
            "darkmux:qwen3.6".into(),
        );
        let why = "y".repeat(2_000);
        let emitted = serde_json::json!({
            "file": "/workspace/acme/src/x.ts", "line": 82, "pattern": "unnamed-predicate",
            "evidence": "  enabled: !a && b !== null && c,", "why": why,
            "anything_else_the_model_chose": {"rect": [0, 0, 10, 10]},
        });
        let preview = "{\"file\":\"/workspace/acme/src/x.ts\",\"line\":82,\"why\":\"yyyyyyyy…";
        let event = serde_json::json!({
            "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_finding",
            "args": preview, "args_chars": 2_150,
            "result": "Recorded. 1 finding(s) so far, 39 remaining in this run's budget.",
            "ok": true, "emitted": emitted, "emit_seq": 1,
        });
        state.handle_event(&event.to_string());
        // A runtime that knows the field sends it on every `tool.completed`: null for a non-emitting call.
        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":1,"tool_name":"read","args":"{\"path\":\"/workspace/acme/src/x.ts\"}","result":"line\n","ok":true,"emitted":null,"emit_seq":null}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&day_file)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .filter(|v: &serde_json::Value| v["session_id"] == crate::test_session("sess-emit").wire() && v["action"] == "dispatch.tool")
            .collect();
        assert_eq!(records.len(), 2, "one dispatch.tool record per tool.completed event");

        let reported = &records[0]["payload"];
        assert_eq!(reported["emitted"], emitted, "the emission is forwarded whole, untouched");
        assert_eq!(reported["emitted"]["why"].as_str().unwrap().len(), 2_000);
        assert_eq!(reported["emit_seq"], serde_json::json!(1));
        assert_eq!(reported["args"], preview, "args stays the preview the runtime sent");

        let read = records[1]["payload"].as_object().unwrap();
        assert!(
            read.contains_key("emitted") && read["emitted"].is_null() && read["emit_seq"].is_null(),
            "a non-emitting call from a current runtime carries an EXPLICIT null: {read:?}"
        );
    }

    #[test]
    #[serial] // reaches emit() + the findings store; both env dirs are tempdirs
    fn an_accepted_finding_call_materializes_a_write_once_record() {
        let tmp = TempDir::new().unwrap();
        let store = tmp.path().join("findings");
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        let prev_store = std::env::var("DARKMUX_FINDINGS_DIR").ok();
        let prev_machine = std::env::var("DARKMUX_MACHINE_ID").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
            std::env::set_var("DARKMUX_FINDINGS_DIR", &store);
            std::env::set_var("DARKMUX_MACHINE_ID", "test-machine");
        }

        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::mission_test_session("crawl-1788402801", "sess-finding"),
            "crawler".into(),
            "darkmux:qwen3.6".into(),
        );
        let execution = state.execution.to_string();
        // A crawl's `context` is the launcher's blob; the mission, phase and step ids are top-level record fields.
        state.record_context = Some(ctx(serde_json::json!({
            "unit": "u7", "rule": "unnamed-predicate",
            "source": "acme", "sha": "deadbeef",
        })));
        state.phase_id = Some("crawl-1788402801-crawl".into());
        state.step_id = Some("step-7".into());

        let emitted = serde_json::json!({
            "file": "/workspace/acme/src/x.ts", "line": 82,
            "evidence": "  enabled: !a && b !== null && c,",
            "why": "three unnamed operands", "rect": [0, 0, 10, 10],
        });
        let accepted = serde_json::json!({
            "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_finding",
            "args": "{\"file\":\"x\"}", "result": "Recorded.", "ok": true,
            "emitted": emitted, "emit_seq": 4,
        });
        state.handle_event(&accepted.to_string());

        let path = store.join(&execution).join("4").join("finding.json");
        let rec: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("record written")).unwrap();
        assert_eq!(rec["key"], format!("{execution}/4"));
        assert_eq!(rec["execution"], execution.as_str());
        assert_eq!(rec["seq"], 4);
        assert_eq!(rec["tool_name"], "create_finding");
        assert_eq!(rec["schema_version"], "1");
        assert!(rec["ts"].as_str().is_some_and(|s| !s.is_empty()), "the record's own ts");
        assert_eq!(rec["proposer"]["handle"], "crawler");
        assert_eq!(rec["proposer"]["model"], "darkmux:qwen3.6");
        assert_eq!(rec["proposer"]["machine_id"], "test-machine");
        assert_eq!(rec["context"]["unit"], "u7", "the crawl's context rides verbatim");
        assert!(
            rec["context"].get("mission_id").is_none(),
            "the mission is NOT in the launcher's context blob: {rec}"
        );
        assert_eq!(
            rec["mission_id"], "crawl-1788402801",
            "the mission the dispatch ran under is a TOP-LEVEL field on the record: {rec}"
        );
        assert_eq!(rec["phase_id"], "crawl-1788402801-crawl", "got: {rec}");
        assert_eq!(rec["step_id"], "step-7", "got: {rec}");
        assert_eq!(rec["emitted"]["file"], "src/x.ts", "the one mapped field: {rec}");
        assert_eq!(rec["source"], "acme", "the source id the mapping used rides on the record: {rec}");
        for key in ["line", "why", "evidence", "rect"] {
            assert_eq!(rec["emitted"][key], emitted[key], "`{key}` must be stored untouched: {rec}");
        }
        assert_eq!(
            rec["emitted"].as_object().unwrap().len(),
            emitted.as_object().unwrap().len(),
            "no field is added to or dropped from the emission: {rec}"
        );

        std::fs::write(&path, "{\"key\":\"sentinel\"}").unwrap();
        state.handle_event(&accepted.to_string());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"key\":\"sentinel\"}",
            "a second arrival of the same key must NOT overwrite the record on disk"
        );

        // The tool name from before 2026-09-03: historical records carry it.
        state.handle_event(
            &serde_json::json!({
                "type": "tool.completed", "seq": 1, "tool_seq": 1, "tool_name": "report_finding",
                "args": "{}", "result": "Recorded.", "ok": true,
                "emitted": {"file": "y.ts"}, "emit_seq": 5,
            })
            .to_string(),
        );
        assert!(
            store.join(&execution).join("5").join("finding.json").exists(),
            "report_finding (the old name) must materialize the same record"
        );

        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":8,"tool_name":"create_finding","args":"{}","result":"REJECTED: line 9999 does not exist","ok":false,"emitted":{"file":"r.ts"},"emit_seq":8}"#,
        );
        assert!(
            !store.join(&execution).join("8").exists(),
            "a rejected (ok:false) finding call must NOT become a record"
        );

        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":2,"tool_name":"create_finding","args":"{}","result":"r","ok":true,"emitted":null,"emit_seq":6}"#,
        );
        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":3,"tool_name":"read","args":"{}","result":"r","ok":true,"emitted":{"file":"z"},"emit_seq":7}"#,
        );
        assert!(!store.join(&execution).join("6").exists(), "emitted:null → no record");
        assert!(!store.join(&execution).join("7").exists(), "a read is not a finding");

        let mut solo = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-solo"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        solo.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":0,"tool_name":"create_finding","args":"{}","result":"r","ok":true,"emitted":{"file":"s.ts"},"emit_seq":1}"#,
        );
        let solo_rec: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(store.join(solo.execution.as_str()).join("1").join("finding.json")).unwrap(),
        )
        .unwrap();
        assert!(solo_rec["mission_id"].is_null(), "no mission → explicit null: {solo_rec}");
        assert!(solo_rec["phase_id"].is_null(), "got: {solo_rec}");
        assert!(solo_rec["step_id"].is_null(), "got: {solo_rec}");
        assert!(solo_rec["context"].is_null(), "no launcher context → null: {solo_rec}");

        unsafe {
            for (k, v) in [
                ("DARKMUX_FLOWS_DIR", prev_flows),
                ("DARKMUX_FINDINGS_DIR", prev_store),
                ("DARKMUX_MACHINE_ID", prev_machine),
                ("DARKMUX_REDIS_URL", prev_redis),
            ] {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }


    fn mod_test_env(
        flows: &std::path::Path,
        mods: &std::path::Path,
        findings: &std::path::Path,
    ) -> Vec<(&'static str, Option<String>)> {
        let prev: Vec<(&'static str, Option<String>)> = [
            "DARKMUX_FLOWS_DIR",
            "DARKMUX_MODS_DIR",
            "DARKMUX_FINDINGS_DIR",
            "DARKMUX_REDIS_URL",
        ]
        .iter()
        .map(|k| (*k, std::env::var(k).ok()))
        .collect();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", flows);
            std::env::set_var("DARKMUX_MODS_DIR", mods);
            std::env::set_var("DARKMUX_FINDINGS_DIR", findings);
        }
        prev
    }

    /// (#2386) `create_from_emission` drops a key naming no stored finding, so a surviving key needs its
    /// finding stored.
    fn seed_finding(findings_root: &std::path::Path, dispatch: &str, seq: u64) {
        let rec = crate::findings::build_record(
            dispatch,
            seq,
            "2026-09-05T01:00:00Z".to_string(),
            "create_finding",
            crate::findings::Proposer {
                handle: "crawler".into(),
                model: "darkmux:qwen3.6".into(),
                machine_id: None,
            },
            crate::findings::Scope::default(),
            None,
            serde_json::json!({"file": "a.ts", "line": 4}),
        );
        crate::findings::materialize(findings_root, &rec).expect("seeding a finding");
    }

    fn restore_env(prev: Vec<(&'static str, Option<String>)>) {
        unsafe {
            for (k, v) in prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    #[serial]
    fn a_mod_from_a_dispatch_records_its_proposer_and_planned_site() {
        let tmp = TempDir::new().unwrap();
        let mods_store = tmp.path().join("mods");
        let findings_store = tmp.path().join("findings");
        let prev = mod_test_env(tmp.path(), &mods_store, &findings_store);
        let frec = crate::findings::build_record(
            "sess-p",
            1,
            "2026-09-05T01:00:00Z".to_string(),
            "create_finding",
            crate::findings::Proposer { handle: "reviewer".into(), model: "m".into(), machine_id: None },
            crate::findings::Scope::default(),
            Some(ctx(serde_json::json!({
                "source": "app", "sha": "abc",
                "site": {"file": "src/a.ts", "start": 3, "end": 9}
            }))),
            serde_json::json!({"file": "src/a.ts", "line": 4}),
        );
        crate::findings::materialize(&findings_store, &frec).unwrap();

        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-prop"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        )
        .with_profile(Some("coder-qwen38".into()));
        state.handle_event(
            &serde_json::json!({
                "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_mod",
                "args": "{}", "result": "Recorded mod 1.", "ok": true,
                "emitted": {"kit": "a kit", "for": ["sess-p/1"], "attach": []}, "emit_seq": 1,
            })
            .to_string(),
        );
        let all = crate::mods::load_all_at(&mods_store).unwrap();
        restore_env(prev);
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(
            all[0].proposer,
            Some(crate::mods::ModProposer {
                role: "coder".into(),
                profile: Some("coder-qwen38".into()),
                model: "darkmux:qwen3.6".into()
            })
        );
        let site = all[0].site.as_ref().expect("the finding sat inside a planned site");
        assert_eq!((site.file.as_str(), site.start_line, site.end_line), ("src/a.ts", 3, 9));
    }

    #[test]
    #[serial]
    fn a_mod_proposed_under_a_host_seen_root_is_stored_like_a_container_one() {
        let stored = |root: Option<&str>, header: &str| {
            let tmp = TempDir::new().unwrap();
            let mods_store = tmp.path().join("mods");
            let findings_store = tmp.path().join("findings");
            let prev = mod_test_env(tmp.path(), &mods_store, &findings_store);
            let mut context = serde_json::json!({"source": "app"});
            if let Some(r) = root {
                context["root"] = serde_json::json!(r);
            }
            let mut state = TailerState::new_for_test(
                tmp.path().join("trajectory.jsonl"),
                crate::test_session("sess-root"),
                "coder".into(),
                "darkmux:qwen3.6".into(),
            )
            .with_record_context(Some(ctx(context)));
            let kit = format!("--- {header}/app/src/a.ts\n+++ {header}/app/src/a.ts\n@@ -1 +1 @@\n-a\n+b\n");
            state.handle_event(
                &serde_json::json!({
                    "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_mod",
                    "args": "{}", "result": "Recorded mod 1.", "ok": true,
                    "emitted": {"kit": kit, "for": [], "attach": []}, "emit_seq": 1,
                })
                .to_string(),
            );
            let all = crate::mods::load_all_at(&mods_store).unwrap();
            restore_env(prev);
            all[0].kit.clone()
        };
        let docker = stored(None, "/workspace");
        assert_eq!(docker.as_deref(), Some("--- src/a.ts\n+++ src/a.ts\n@@ -1 +1 @@\n-a\n+b\n"));
        assert_eq!(stored(Some("/Users/op/tree"), "/Users/op/tree"), docker);
    }

    #[test]
    fn the_tailer_learns_the_host_seen_root_when_the_launcher_named_none() {
        let host = tailer_record_context(None, "/Users/op/ws").expect("a context naming the root");
        assert_eq!(host.root.as_deref(), Some("/Users/op/ws"));
        assert_eq!(tailer_record_context(None, "/workspace"), None);
        let launcher = ctx(serde_json::json!({"source": "app", "root": "/Users/op/tree"}));
        assert_eq!(tailer_record_context(Some(launcher.clone()), "/Users/op/other"), Some(launcher), "the launcher's own root wins");
        let src = include_str!("dispatch_internal.rs");
        assert!(src.contains("tailer_record_context(opts.record_context.clone(), &workspace_seen)"));
    }

    #[test]
    #[serial]
    fn a_sourceless_mod_kit_is_stored_alike_from_either_sandbox() {
        let stored = |context: Option<serde_json::Value>, header: &str| {
            let tmp = TempDir::new().unwrap();
            let mods_store = tmp.path().join("mods");
            let findings_store = tmp.path().join("findings");
            let prev = mod_test_env(tmp.path(), &mods_store, &findings_store);
            let mut state = TailerState::new_for_test(
                tmp.path().join("trajectory.jsonl"),
                crate::test_session("sess-noctx"),
                "coder".into(),
                "darkmux:qwen3.6".into(),
            )
            .with_record_context(context.map(ctx));
            let kit = format!("--- {header}/app/src/a.ts\n+++ {header}/app/src/a.ts\n");
            state.handle_event(
                &serde_json::json!({
                    "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_mod",
                    "args": "{}", "result": "Recorded mod 1.", "ok": true,
                    "emitted": {"kit": kit, "for": [], "attach": []}, "emit_seq": 1,
                })
                .to_string(),
            );
            let all = crate::mods::load_all_at(&mods_store).unwrap();
            restore_env(prev);
            all[0].kit.clone()
        };
        let docker = stored(None, "/workspace");
        assert_eq!(stored(Some(serde_json::json!({"root": "/Users/op/ws"})), "/Users/op/ws"), docker);
    }

    #[test]
    #[serial]
    fn the_spawned_tailer_stamps_findings_and_proposers_without_leaking_spans_into_flow_records() {
        let tmp = TempDir::new().unwrap();
        let flows = tmp.path().join("flows");
        let mods_store = tmp.path().join("mods");
        let findings_store = tmp.path().join("findings");
        std::fs::create_dir_all(&flows).unwrap();
        let prev = mod_test_env(&flows, &mods_store, &findings_store);
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(out_dir.join(".darkmux-runtime")).unwrap();
        let execution = darkmux_types::execution_id::ExecutionId::mint();
        let execution_str = execution.as_str().to_string();
        let key = format!("{execution_str}/1");
        let finding = serde_json::json!({
            "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_finding",
            "args": "{}", "result": "ok", "ok": true,
            "emitted": {"file": "src/a.ts", "line": 4}, "emit_seq": 1,
        });
        let modev = serde_json::json!({
            "type": "tool.completed", "seq": 2, "tool_seq": 1, "tool_name": "create_mod",
            "args": "{}", "result": "ok", "ok": true,
            "emitted": {"kit": "a kit", "for": [key], "attach": []}, "emit_seq": 1,
        });
        std::fs::write(
            out_dir.join(".darkmux-runtime").join("trajectory.jsonl"),
            format!("{finding}\n{modev}\n"),
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(true));
        let (_guard, handle) = spawn_guarded_tailer(
            &stop,
            out_dir,
            crate::test_session("sess-spawn"),
            execution,
            "coder".to_string(),
            "darkmux:m".to_string(),
            Some("prof-x".to_string()),
            Some(serde_json::json!([
                {"file": "src/a.ts", "start": 2, "end": 9},
                {"file": "src/unrelated-span-9.ts", "start": 1, "end": 5}
            ])),
            None,
            None,
            Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600))),
            600,
            None,
            None,
            Some(ctx(serde_json::json!({"source": "app", "sha": "abc"}))),
            None,
            None,
            None,
            None,
            None,
            DispatchStop::new(docker_sandbox("test-container")),
        );
        handle.join().expect("tailer thread");

        let mods = crate::mods::load_all_at(&mods_store).unwrap();
        let finding_ctx = crate::findings::load_at(&findings_store, execution_str.as_str(), 1).unwrap().expect("finding").context;
        let mut flow_text = String::new();
        for e in std::fs::read_dir(&flows).unwrap().flatten() {
            if e.path().is_file() {
                flow_text.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
            }
        }
        restore_env(prev);
        assert_eq!(
            finding_ctx.and_then(|c| c.site),
            Some(darkmux_flow::payload::ContextSite { file: "src/a.ts".into(), start: 2, end: 9 })
        );
        assert_eq!(mods.len(), 1, "{mods:?}");
        assert_eq!(mods[0].proposer.as_ref().and_then(|p| p.profile.as_deref()), Some("prof-x"));
        assert_eq!(mods[0].site.as_ref().map(|s| (s.start_line, s.end_line)), Some((2, 9)));
        assert!(flow_text.contains("create_finding"), "premise: the tool records were written: {flow_text}");
        assert!(!flow_text.contains("unrelated-span-9"), "the span list leaked into a flow record");
    }

    /// The spawn call cannot run without Docker, so this pins its source.
    #[test]
    fn dispatch_passes_the_resolved_profile_and_finding_sites_to_the_tailer() {
        let src = include_str!("dispatch_internal.rs");
        let call = src.find("spawn_guarded_tailer(\n        &stop_flag,").expect("dispatch()'s call");
        let args = &src[call..call + 1600];
        assert!(args.contains("Some(resolved_profile.clone()),"), "profile argument: {args}");
        assert!(args.contains("opts.finding_sites.clone(),"), "finding_sites argument: {args}");
        assert!(
            src.contains("        (r.wire_id, r.profile_name, r.hold)\n"),
            "the profile in play is the one the model resolution returned"
        );
    }

    /// (#2265) A fixture shared with the runtime side: two hand-written ones is how the attachment break hid.
    #[test]
    #[serial]
    fn the_host_records_the_wire_shape_the_runtime_actually_emits() {
        let tmp = TempDir::new().unwrap();
        let mods_store = tmp.path().join("mods");
        let findings_store = tmp.path().join("findings");
        let prev = mod_test_env(tmp.path(), &mods_store, &findings_store);
        // (#2386) Store the finding the fixture's `for` names, so the dangling-key drop does not fire.
        seed_finding(&findings_store, "sess-crawl", 3);

        let fx: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../tests/fixtures/create_mod_wire.json"),
            )
            .expect("the wire fixture"),
        )
        .unwrap();

        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-wire"),
            "coder".into(),
            "m".into(),
        );
        state.handle_event(
            &serde_json::json!({
                "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_mod",
                "args": "{}", "result": "Recorded mod 1.", "ok": true,
                "emitted": fx["emitted"], "emit_seq": 1,
            })
            .to_string(),
        );

        let all = crate::mods::load_all_at(&mods_store).unwrap();
        assert_eq!(all.len(), 1, "the runtime's own emission must produce a record: {all:?}");
        let rec = &all[0];
        assert_eq!(rec.kit.as_deref(), Some(fx["args"]["kit"].as_str().unwrap()));
        let name = std::path::Path::new(fx["attachment"]["path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(rec.attachments, vec![name.clone()]);
        assert_eq!(
            std::fs::read_to_string(
                crate::mods::attachments_dir_at(&mods_store, &rec.key).join(&name)
            )
            .unwrap(),
            fx["attachment"]["content"].as_str().unwrap(),
            "the attachment decodes to the bytes the container read"
        );
        // The fixture's kit is a JSON string, not a diff, so the kit-shape check warns; this test is about the
        // wire shape.
        assert_eq!(
            rec.warnings,
            vec![format!(
                "mod {}'s kit does not look like a unified diff (no `@@ ` hunk header) — it will render as a fenced block in the review body, never a one-click suggestion",
                rec.key
            )],
            "the only warning is the kit-shape one — the wire shape itself must still round-trip clean: {rec:?}"
        );
        restore_env(prev);
    }

    #[test]
    #[serial]
    fn a_malformed_part_is_dropped_with_a_warning_and_the_kit_is_still_recorded() {
        let tmp = TempDir::new().unwrap();
        let mods_store = tmp.path().join("mods");
        let findings_store = tmp.path().join("findings");
        let prev = mod_test_env(tmp.path(), &mods_store, &findings_store);
        // (#2386) A key that addresses nothing is itself a dropped part, so this one's finding is stored.
        seed_finding(&findings_store, "sess-ok", 1);

        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-partial"),
            "coder".into(),
            "m".into(),
        );
        state.handle_event(
            &serde_json::json!({
                "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_mod",
                "args": "{}", "result": "Recorded mod 1.", "ok": true,
                "emit_seq": 1,
                "emitted": {
                    "for": ["sess-ok/1", "sess/extra/1", 7],
                    "kit": "the change nobody may lose",
                    "attach": [
                        {"path": "good.txt", "bytes": "aGk="},
                        {"path": "no-bytes.txt"},
                        {"path": "bad.txt", "bytes": "not base64!"},
                        {"path": "dir/good.txt", "bytes": "aGk="}
                    ]
                },
            })
            .to_string(),
        );

        let all = crate::mods::load_all_at(&mods_store).unwrap();
        assert_eq!(all.len(), 1, "the mod is written despite the bad parts: {all:?}");
        let rec = &all[0];
        assert_eq!(rec.kit.as_deref(), Some("the change nobody may lose"));
        assert_eq!(rec.r#for, vec!["sess-ok/1".to_string()], "only the addressable key survives");
        assert_eq!(rec.attachments, vec!["good.txt".to_string()], "only the decodable one");
        // The fixture's kit is prose, not a diff: the kit-shape check adds a sixth warning.
        assert_eq!(rec.warnings.len(), 6, "5 dropped parts + 1 kit-shape warning: {:?}", rec.warnings);
        let joined = rec.warnings.join(" | ");
        for expected in ["sess/extra/1", "not a string", "no-bytes.txt", "bad.txt", "dir/good.txt"] {
            assert!(joined.contains(expected), "{expected} must be named: {joined}");
        }
        restore_env(prev);
    }


    fn seed_cached_binary(dir: &std::path::Path, stamp: Option<&str>) {
        std::fs::create_dir_all(dir).unwrap();
        let (binary, stamp_path) = crate::dispatch_internal::runtime_binary_cache_paths_at(dir);
        std::fs::write(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
        match stamp {
            Some(v) => std::fs::write(&stamp_path, v).unwrap(),
            None => {
                let _ = std::fs::remove_file(&stamp_path);
            }
        }
    }

    /// Docker-free: the image ref is one `validate_image_ref` refuses, so `Ok` means extraction never ran.
    #[test]
    fn a_cached_runtime_binary_stamped_for_this_build_is_reused() {
        let tmp = TempDir::new().unwrap();
        seed_cached_binary(tmp.path(), Some("3.6.0"));
        let got = ensure_runtime_binary_cached_at(tmp.path(), "-not-a-real-image", "3.6.0")
            .expect("a current cache is a hit, and a hit never touches docker");
        assert_eq!(got, tmp.path().join("darkmux-runtime"));
    }

    /// Docker-free: with a stale stamp the call must reach the extraction path, which rejects the bogus ref.
    #[test]
    fn a_cached_runtime_binary_stamped_for_another_build_is_re_extracted() {
        let tmp = TempDir::new().unwrap();
        seed_cached_binary(tmp.path(), Some("3.5.0"));
        let err = ensure_runtime_binary_cached_at(tmp.path(), "-not-a-real-image", "3.6.0")
            .expect_err("a stale stamp must NOT short-circuit");
        assert!(
            format!("{err:#}").contains("-not-a-real-image"),
            "it proceeded to re-extract: {err:#}"
        );
    }

    #[test]
    fn an_unstamped_cache_from_before_this_change_is_treated_as_stale() {
        let tmp = TempDir::new().unwrap();
        seed_cached_binary(tmp.path(), None);
        assert_eq!(crate::dispatch_internal::cached_runtime_binary_version_at(tmp.path()), None);
        let err = ensure_runtime_binary_cached_at(tmp.path(), "-not-a-real-image", "3.6.0")
            .expect_err("an unstamped cache must not short-circuit");
        assert!(format!("{err:#}").contains("-not-a-real-image"), "{err:#}");
    }

    #[test]
    fn an_absent_cache_reports_no_version() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(crate::dispatch_internal::cached_runtime_binary_version_at(tmp.path()), None);
    }


    #[test]
    fn a_matching_version_but_different_image_id_is_treated_as_stale() {
        let stamp = crate::dispatch_internal::RuntimeBinaryStamp {
            version: "3.6.0".into(),
            image_id: Some("sha256:aaa".into()),
        };
        assert!(!stamp_is_current(&stamp, "3.6.0", Some("sha256:bbb")));
        assert!(stamp_is_current(&stamp, "3.6.0", Some("sha256:aaa")));
    }

    #[test]
    fn a_stamp_or_a_live_lookup_missing_an_image_id_falls_back_to_version_only() {
        let no_id_stamp = crate::dispatch_internal::RuntimeBinaryStamp {
            version: "3.6.0".into(),
            image_id: None,
        };
        assert!(stamp_is_current(&no_id_stamp, "3.6.0", Some("sha256:aaa")), "stamp predates C4 or was written without one");
        let with_id_stamp = crate::dispatch_internal::RuntimeBinaryStamp {
            version: "3.6.0".into(),
            image_id: Some("sha256:aaa".into()),
        };
        assert!(stamp_is_current(&with_id_stamp, "3.6.0", None), "a live lookup that failed just now");
        assert!(!stamp_is_current(&no_id_stamp, "3.7.0", None));
    }

    #[test]
    fn stamp_contents_round_trips_through_parse_stamp() {
        let with_id = crate::dispatch_internal::stamp_contents("3.6.0", Some("sha256:aaa"));
        assert_eq!(parse_stamp(&with_id).unwrap(), crate::dispatch_internal::RuntimeBinaryStamp {
            version: "3.6.0".into(),
            image_id: Some("sha256:aaa".into()),
        });
        let without_id = crate::dispatch_internal::stamp_contents("3.6.0", None);
        assert!(without_id.contains("unavailable"), "{without_id}");
        assert_eq!(parse_stamp(&without_id).unwrap(), crate::dispatch_internal::RuntimeBinaryStamp {
            version: "3.6.0".into(),
            image_id: None,
        });
        assert_eq!(parse_stamp("3.5.0").unwrap(), crate::dispatch_internal::RuntimeBinaryStamp {
            version: "3.5.0".into(),
            image_id: None,
        });
    }


    /// Written in three appends with a pause between, so two writers sharing one temp file interleave.
    const FAKE_RUNTIME_BYTES: &str = "#!/bin/sh\n# fake darkmux-runtime\nexit 0\n";

    fn install_slow_extracting_docker(dir: &TempDir) -> (std::path::PathBuf, Option<String>) {
        install_extracting_docker(dir, "")
    }

    fn install_extracting_docker(dir: &TempDir, override_case: &str) -> (std::path::PathBuf, Option<String>) {
        let creates = dir.path().join("creates");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\n\
             {override_case}\n\
             image) echo sha256:fake ;;\n\
             create) echo x >> {creates}; echo cid-$$ ;;\n\
             cp) printf '#!/bin/sh\\n' > \"$3\"; sleep 0.03; \
             printf '# fake darkmux-runtime\\n' >> \"$3\"; sleep 0.03; \
             printf 'exit 0\\n' >> \"$3\" ;;\n\
             esac\n",
            creates = creates.display(),
        );
        let path = dir.path().join("docker");
        std::fs::write(&path, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::process::Command::new(&path).arg("warm-up").status().unwrap();
        let prev = std::env::var("PATH").ok();
        // SAFETY: every caller is `#[serial]`.
        unsafe { std::env::set_var("PATH", format!("{}:{}", dir.path().display(), prev.clone().unwrap_or_default())) };
        (creates, prev)
    }

    fn extract_concurrently(cache: &std::path::Path, threads: usize) -> Vec<std::result::Result<PathBuf, String>> {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let barrier = barrier.clone();
                let cache = cache.to_path_buf();
                thread::spawn(move || {
                    barrier.wait();
                    ensure_runtime_binary_cached_at(&cache, "darkmux-runtime:test", "9.9.9").map_err(|e| format!("{e:#}"))
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    }

    #[test]
    #[serial]
    fn concurrent_first_runs_all_get_one_whole_stamped_runtime_binary() {
        let shim = TempDir::new().unwrap();
        let (_creates, prev_path) = install_slow_extracting_docker(&shim);
        let mut failures = Vec::new();
        for round in 0..5 {
            let cache = TempDir::new().unwrap();
            for (i, r) in extract_concurrently(cache.path(), 6).into_iter().enumerate() {
                match r {
                    Ok(p) if p == cache.path().join(RUNTIME_BINARY_NAME) => {}
                    other => failures.push(format!("round {round} thread {i}: {other:?}")),
                }
            }
            let (binary, _) = runtime_binary_cache_paths_at(cache.path());
            let bytes = std::fs::read_to_string(&binary).unwrap_or_default();
            if bytes != FAKE_RUNTIME_BYTES {
                failures.push(format!("round {round}: published binary is not one whole copy: {bytes:?}"));
            }
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&binary).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
                if mode != 0o755 {
                    failures.push(format!("round {round}: published binary mode {mode:o}"));
                }
            }
            let stamp = crate::dispatch_internal::cached_runtime_binary_stamp_at(cache.path());
            let want = crate::dispatch_internal::RuntimeBinaryStamp { version: "9.9.9".into(), image_id: Some("sha256:fake".into()) };
            if stamp.as_ref() != Some(&want) {
                failures.push(format!("round {round}: stamp {stamp:?}"));
            }
            let mut left: Vec<String> = std::fs::read_dir(cache.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n != RUNTIME_BINARY_NAME && n != RUNTIME_BINARY_STAMP && n != RUNTIME_BINARY_LOCK)
                .collect();
            left.sort();
            if !left.is_empty() {
                failures.push(format!("round {round}: left behind {left:?}"));
            }
        }
        restore_path(prev_path);
        assert!(failures.is_empty(), "{} problem(s):\n{}", failures.len(), failures.join("\n"));
    }

    #[test]
    #[serial]
    fn concurrent_first_runs_extract_the_runtime_binary_once() {
        let shim = TempDir::new().unwrap();
        let (creates, prev_path) = install_slow_extracting_docker(&shim);
        let cache = TempDir::new().unwrap();
        let results = extract_concurrently(cache.path(), 6);
        restore_path(prev_path);
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        let n = std::fs::read_to_string(&creates).unwrap_or_default().lines().count();
        assert_eq!(n, 1, "six concurrent first runs ran `docker create` {n} times");
    }

    /// (#3410) A file sharing only the old fixed name's stem is not ours: an older darkmux may be writing it.
    #[test]
    #[serial]
    fn an_extraction_sweeps_the_temp_files_a_crashed_one_left() {
        let shim = TempDir::new().unwrap();
        let (_creates, prev_path) = install_slow_extracting_docker(&shim);
        let cache = TempDir::new().unwrap();
        let orphan = cache.path().join(".darkmux-runtime.tmp.1.0");
        std::fs::write(&orphan, "half a binary").unwrap();
        std::fs::write(cache.path().join("darkmux-runtime.partial"), "a pre-fix writer's").unwrap();
        let got = ensure_runtime_binary_cached_at(cache.path(), "darkmux-runtime:test", "9.9.9");
        restore_path(prev_path);
        got.unwrap();
        assert!(!orphan.exists(), "the crashed extraction's temp file is swept");
        assert!(cache.path().join("darkmux-runtime.partial").exists());
    }

    #[test]
    #[serial]
    fn a_failed_publish_leaves_no_temp_file() {
        let shim = TempDir::new().unwrap();
        let (_creates, prev_path) = install_slow_extracting_docker(&shim);
        let cache = TempDir::new().unwrap();
        std::fs::create_dir_all(cache.path().join(RUNTIME_BINARY_NAME).join("occupied")).unwrap();
        let got = ensure_runtime_binary_cached_at(cache.path(), "darkmux-runtime:test", "9.9.9");
        restore_path(prev_path);
        let err = got.expect_err("a directory at the binary's name cannot be renamed over");
        assert!(format!("{err:#}").contains("publishing runtime binary"), "{err:#}");
        let temps: Vec<_> = std::fs::read_dir(cache.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".darkmux-runtime.tmp."))
            .collect();
        assert!(temps.is_empty(), "{temps:?}");
    }

    fn failed_extraction(override_case: &str) -> (String, Vec<String>) {
        let shim = TempDir::new().unwrap();
        let (_creates, prev_path) = install_extracting_docker(&shim, override_case);
        let cache = TempDir::new().unwrap();
        let got = ensure_runtime_binary_cached_at(cache.path(), "darkmux-runtime:test", "9.9.9");
        restore_path(prev_path);
        let err = format!("{:#}", got.expect_err("the extraction must fail"));
        let mut left: Vec<String> = std::fs::read_dir(cache.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != RUNTIME_BINARY_LOCK)
            .collect();
        left.sort();
        (err, left)
    }

    #[test]
    #[serial]
    fn a_failed_docker_create_names_the_image_and_publishes_nothing() {
        let (err, left) = failed_extraction("create) echo 'no such image' >&2; exit 1 ;;");
        assert!(err.contains("docker create darkmux-runtime:test failed") && err.contains("no such image"), "{err}");
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    #[serial]
    fn an_empty_container_id_is_refused() {
        let (err, left) = failed_extraction("create) ;;");
        assert!(err.contains("empty container id"), "{err}");
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    #[serial]
    fn a_failed_docker_cp_leaves_no_partial_copy() {
        let (err, left) = failed_extraction("cp) printf 'half' > \"$3\"; echo 'disk full' >&2; exit 1 ;;");
        assert!(err.contains("docker cp of the runtime binary failed") && err.contains("disk full"), "{err}");
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn each_extraction_gets_its_own_temp_path() {
        let dir = std::path::Path::new("/cache");
        let a = crate::dispatch_internal::runtime_binary_temp_path(dir);
        let b = crate::dispatch_internal::runtime_binary_temp_path(dir);
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(dir), "same directory, so the publish is one rename");
    }

    #[test]
    fn runtime_binary_file_exists_is_independent_of_a_readable_stamp() {
        let tmp = TempDir::new().unwrap();
        assert!(!crate::dispatch_internal::runtime_binary_file_exists_at(tmp.path()), "nothing written yet");
        seed_cached_binary(tmp.path(), None);
        assert!(crate::dispatch_internal::runtime_binary_file_exists_at(tmp.path()), "the binary file is there");
        assert_eq!(
            crate::dispatch_internal::cached_runtime_binary_stamp_at(tmp.path()),
            None,
            "but it predates the stamp"
        );
    }

    #[test]
    #[serial]
    fn the_argv_execution_id_is_the_id_the_finding_tailer_stamps() {
        let tmp = TempDir::new().unwrap();
        let findings_store = tmp.path().join("findings");
        let prev = mod_test_env(tmp.path(), &tmp.path().join("mods"), &findings_store);

        let session = crate::test_session("step-review-unit-0007");

        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            session,
            "crawler".into(),
            "m".into(),
        );
        let mut config = base_argv_config();
        config.execution = state.execution.clone();
        let argv = build_docker_run_argv(&config);
        let at = argv.iter().position(|a| a == "--execution-id").expect("--execution-id is passed");
        let told = argv[at + 1].clone();
        state.handle_event(
            &serde_json::json!({
                "type": "tool.completed", "seq": 1, "tool_seq": 0,
                "tool_name": "create_finding", "args": "{}", "result": "Recorded.",
                "ok": true, "emit_seq": 1,
                "emitted": {"file": "a.ts", "line": 4, "pattern": "p", "evidence": "e", "why": "w"},
            })
            .to_string(),
        );
        let stored = crate::findings::load_at(&findings_store, &told, 1)
            .expect("readable")
            .expect("the tailer stamped its key under the SAME id the argv carries");
        assert_eq!(stored.key, format!("{told}/1"));
        assert_eq!(told, state.execution.as_str());
        restore_env(prev);
    }

    #[serial]
    #[test]
    fn the_dispatch_start_payload_names_the_records_that_were_briefed() {
        let refs = vec![
            crate::brief_refs::BriefRef::finding("sess-a/1"),
            crate::brief_refs::BriefRef::mod_("mod-1-aaa"),
        ];
        let with = serde_json::to_value(dispatch_start_payload(
            "img", "msg", "sys", std::path::Path::new("/ws"), false, None, None, None, &refs, &Default::default(),
        ).unwrap()).unwrap();
        assert_eq!(
            with["brief_refs"],
            serde_json::json!([
                {"kind": "finding", "key": "sess-a/1"},
                {"kind": "mod", "key": "mod-1-aaa"},
            ])
        );
        let without = serde_json::to_value(dispatch_start_payload(
            "img", "msg", "sys", std::path::Path::new("/ws"), false, None, None, None, &[], &Default::default(),
        ).unwrap()).unwrap();
        assert_eq!(without["brief_refs"], serde_json::json!([]));
    }

    #[test]
    fn build_docker_run_argv_binds_briefed_mod_attachments_read_only() {
        let mut config = base_argv_config();
        let container = crate::mods::attachments_container_dir("mod-7-abc");
        config.mod_attachment_mounts =
            vec![(PathBuf::from("/store/mods/mod-7-abc/attachments"), container.clone())];
        let argv = build_docker_run_argv(&config);

        let bind = format!("/store/mods/mod-7-abc/attachments:{container}:ro");
        let at = argv.iter().position(|a| a == &bind).unwrap_or_else(|| {
            panic!("the mod's attachments must be bound read-only: {argv:?}")
        });
        assert_eq!(argv[at - 1], "-v", "the bind must be preceded by its -v flag: {argv:?}");
        let image_at = argv.iter().position(|a| a == &config.image).expect("the image arg");
        assert!(at < image_at, "docker-run OPTIONS precede the image arg: {argv:?}");
        assert!(
            bind.contains("/darkmux-mods/mod-7-abc/attachments"),
            "the mount path is `mods::attachments_container_dir`: {bind}"
        );

        let plain = build_docker_run_argv(&base_argv_config());
        assert!(
            !plain.iter().any(|a| a.contains("/darkmux-mods")),
            "a dispatch that names no mod mounts nothing: {plain:?}"
        );
    }

    #[test]
    #[serial] // reaches emit() + both stores; every env dir is a tempdir
    fn an_accepted_create_mod_call_materializes_a_mod_record() {
        let tmp = TempDir::new().unwrap();
        let mods_store = tmp.path().join("mods");
        let findings_store = tmp.path().join("findings");
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        let prev_findings = std::env::var("DARKMUX_FINDINGS_DIR").ok();
        let prev_mods = std::env::var("DARKMUX_MODS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
            std::env::set_var("DARKMUX_FINDINGS_DIR", &findings_store);
            std::env::set_var("DARKMUX_MODS_DIR", &mods_store);
        }

        let planted = crate::findings::build_record(
            "sess-crawl",
            3,
            "2026-09-03T00:00:00Z".into(),
            "create_finding",
            crate::findings::Proposer {
                handle: "crawler".into(),
                model: "darkmux:qwen3.6".into(),
                machine_id: None,
            },
            crate::findings::Scope {
                mission_id: Some("crawl-1".into()),
                phase_id: None,
                step_id: None,
            },
            Some(ctx(serde_json::json!({"unit": "u7"}))),
            serde_json::json!({"file": "src/x.ts", "line": 82}),
        );
        crate::findings::materialize(&findings_store, &planted).unwrap();

        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::mission_test_session("crawl-1", "sess-mod"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.phase_id = Some("crawl-1-fix".into());
        state.step_id = Some("step-2".into());

        // `-a\n+b\n`: the bytes the container read, base64 as the emission carries them.
        let emitted = serde_json::json!({
            "for": ["sess-crawl/03"],
            "kit": "{\"n\": 12345678901234567890}",
            "attach": [{"path": "src/patch.diff", "bytes": "LWEKK2IK"}],
        });
        state.handle_event(
            &serde_json::json!({
                "type": "tool.completed", "seq": 1, "tool_seq": 0, "tool_name": "create_mod",
                "args": "{}", "result": "Recorded mod 1.", "ok": true,
                "emitted": emitted, "emit_seq": 1,
            })
            .to_string(),
        );

        let all = crate::mods::load_all_at(&mods_store).unwrap();
        assert_eq!(all.len(), 1, "one accepted create_mod → one record: {all:?}");
        let rec = &all[0];
        assert_eq!(
            rec.by, "coder (darkmux:qwen3.6)",
            "the proposer is the dispatch's own role and model"
        );
        assert_eq!(rec.r#for, vec!["sess-crawl/3".to_string()], "`for` is canonicalized");
        assert_eq!(
            rec.kit.as_deref(),
            Some("{\"n\": 12345678901234567890}"),
            "the kit is stored byte-exact, never parsed and re-serialized"
        );
        assert_eq!(rec.mission_id.as_deref(), Some("crawl-1"));
        assert_eq!(rec.phase_id.as_deref(), Some("crawl-1-fix"));
        assert_eq!(rec.step_id.as_deref(), Some("step-2"));
        assert_eq!(rec.attachments, vec!["patch.diff".to_string()]);
        assert_eq!(
            std::fs::read(
                crate::mods::attachments_dir_at(&mods_store, &rec.key).join("patch.diff")
            )
            .unwrap(),
            b"-a\n+b\n",
            "the attachment is decoded byte-identical"
        );
        assert_eq!(
            rec.context.findings[0].emitted,
            Some(serde_json::json!({"file": "src/x.ts", "line": 82})),
            "the named finding's own emission is copied onto the mod: {rec:?}"
        );
        assert_eq!(rec.context.findings[0].mission_id.as_deref(), Some("crawl-1"));

        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":1,"tool_name":"create_mod","args":"{}","result":"NOT RECORDED — `kit` is required","ok":false,"emitted":{"kit":"x"},"emit_seq":2}"#,
        );
        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":2,"tool_name":"create_mod","args":"{}","result":"r","ok":true,"emitted":null,"emit_seq":3}"#,
        );
        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":3,"tool_name":"write","args":"{}","result":"r","ok":true,"emitted":{"kit":"x"},"emit_seq":4}"#,
        );
        assert_eq!(
            crate::mods::load_all_at(&mods_store).unwrap().len(),
            1,
            "only the accepted create_mod call made a record"
        );

        unsafe {
            for (k, v) in [
                ("DARKMUX_FLOWS_DIR", prev_flows),
                ("DARKMUX_FINDINGS_DIR", prev_findings),
                ("DARKMUX_MODS_DIR", prev_mods),
                ("DARKMUX_REDIS_URL", prev_redis),
            ] {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    #[serial] // reaches emit() + the findings store
    fn the_finding_record_stores_exactly_what_the_flow_record_stores() {
        let tmp = TempDir::new().unwrap();
        let store = tmp.path().join("findings");
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        let prev_store = std::env::var("DARKMUX_FINDINGS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
            std::env::set_var("DARKMUX_FINDINGS_DIR", &store);
        }

        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-parity"),
            "crawler".into(),
            "darkmux:qwen3.6".into(),
        );
        let execution = state.execution.to_string();
        state.record_context = None;

        let over_cap = serde_json::json!({"why": "z".repeat(MAX_EMITTED_BYTES + 10)});
        state.handle_event(
            &serde_json::json!({
                "type": "tool.completed", "seq": 1, "tool_seq": 0,
                "tool_name": "create_finding", "args": "{}", "result": "Recorded.",
                "ok": true, "emitted": over_cap, "emit_seq": 1,
            })
            .to_string(),
        );

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_store {
                Some(v) => std::env::set_var("DARKMUX_FINDINGS_DIR", v),
                None => std::env::remove_var("DARKMUX_FINDINGS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let flow: serde_json::Value = std::fs::read_to_string(&day_file)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["action"] == "dispatch.tool")
            .expect("a dispatch.tool record");
        let rec: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(store.join(&execution).join("1").join("finding.json"))
                .expect("record written"),
        )
        .unwrap();

        assert_eq!(
            flow["payload"]["emitted"]["emitted_truncated"],
            serde_json::json!(true),
            "fixture must actually exceed the bound, or this test proves nothing"
        );
        assert_eq!(
            rec["emitted"], flow["payload"]["emitted"],
            "the finding record must store EXACTLY the bounded value the flow record stores"
        );
        assert!(
            flow["payload"].get("context").is_none(),
            "a dispatch with no record_context writes no context on the flow record"
        );
        assert!(
            rec["context"].is_null(),
            "…and none on the finding record: {rec}"
        );
    }

    #[test]
    fn an_emission_over_the_bound_is_replaced_by_a_flagged_prefix() {
        let huge = "z".repeat(MAX_EMITTED_BYTES + 10);
        let bounded = bound_emitted(Some(&serde_json::json!({"why": huge}))).expect("an emission is forwarded");
        assert_eq!(bounded["emitted_truncated"], serde_json::json!(true));
        assert!(bounded["truncated"].as_str().unwrap().len() <= MAX_EMITTED_BYTES);
        assert!(bounded["truncated"].as_str().unwrap().starts_with("{\"why\":\"zzz"));

        let small = serde_json::json!({"file": "a.ts", "line": 1, "why": "w"});
        assert_eq!(bound_emitted(Some(&small)), Some(small.clone()), "under the bound: untouched, no flag");
        assert!(bound_emitted(None).is_none());
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn no_record_context_means_no_context_key_at_all() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-no-context"),
            "crawler".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"tool.completed","seq":1,"tool_seq":0,"tool_name":"read","args":"{}","result":"ok","ok":true}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let contents = std::fs::read_to_string(&day_file).unwrap();
        let record = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["session_id"] == crate::test_session("sess-no-context").wire() && v["action"] == "dispatch.tool")
            .expect("a dispatch.tool record");

        assert!(
            record["payload"].as_object().unwrap().get("context").is_none(),
            "no record_context set — payload must carry no `context` key at all: {:?}",
            record["payload"]
        );
    }


    #[test]
    fn detector_telemetry_payload_maps_cycle_event() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "seq": 7,
            "tool_name": "read",
            "count": 3,
            "window_size": 10,
        });
        let payload =serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone())).expect("maps cycle")).unwrap();
        assert_eq!(payload["kind"], "cycle");
        assert_eq!(payload["severity"], "warn");
        let detail = payload["detail"].as_str().expect("detail is a string");
        assert!(!detail.is_empty(), "detail must be non-empty");
        assert!(
            detail.contains("read") && detail.contains('3') && detail.contains("10"),
            "detail must weave in the event fields; got {detail:?}"
        );
    }

    #[test]
    fn detector_telemetry_payload_drops_clean_gate_observation() {
        let event = serde_json::json!({
            "type": "dispatch.gate.observation",
            "seq": 2,
            "observation": 1,
            "slice_chars": 4000,
            "tail_ratio": 1.0,
            "interval_tokens": 1000,
            "degenerate": false,
        });
        assert!(
            detector_telemetry_payload(&ev_as("dispatch.gate.observation", event.clone())).is_none(),
            "a clean observation must not become a flow record"
        );
    }

    #[test]
    fn detector_telemetry_payload_maps_degenerate_gate_observation() {
        let event = serde_json::json!({
            "type": "dispatch.gate.observation",
            "seq": 2,
            "observation": 17,
            "slice_chars": 68000,
            "tail_ratio": 0.242_333_2,
            "interval_tokens": 1000,
            "degenerate": true,
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.gate.observation", event.clone()))
            .expect("a degenerate observation must map to a record")).unwrap();
        assert_eq!(payload["kind"], "repetition");
        assert_eq!(payload["severity"], "warn");
        assert_eq!(payload["observation"], 17);
        assert_eq!(payload["slice_chars"], 68000);
        let detail = payload["detail"].as_str().expect("detail is a string");
        assert!(!detail.is_empty());
        assert!(detail.contains("17") && detail.contains("68000"), "got {detail:?}");
    }

    #[test]
    fn detector_telemetry_payload_maps_gate_abort() {
        let event = serde_json::json!({
            "type": "dispatch.gate.abort",
            "seq": 3,
            "observation": 6,
            "slice_chars": 24000,
            "generated_chars": 8000,
            "interval_tokens": 1000,
            "tool_call_in_flight": false,
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.gate.abort", event.clone()))
            .expect("an abort must always map to a record")).unwrap();
        assert_eq!(payload["kind"], "repetition");
        assert_eq!(payload["severity"], "warn");
        assert_eq!(payload["observation"], 6);
        assert_eq!(payload["slice_chars"], 24000);
        assert_eq!(payload["generated_chars"], 8000);
    }

    #[test]
    fn detector_telemetry_payload_renders_unknown_for_null_completion_tokens() {
        let event = serde_json::json!({
            "type": "dispatch.intra_turn_stall.recovered",
            "seq": 4,
            "completion_tokens": serde_json::Value::Null,
            "recoveries_used": 1,
            "recoveries_budget": 3,
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.intra_turn_stall.recovered", event.clone()))
            .expect("maps intra-turn-stall")).unwrap();
        assert_eq!(payload["kind"], "intra-turn-stall");
        assert_eq!(payload["severity"], "info");
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("unknown tokens"),
            "null completion_tokens must render as 'unknown'; got {detail:?}"
        );
    }


    #[test]
    fn detector_telemetry_payload_forwards_bound_for_per_turn_cap_salvaged() {
        let event = serde_json::json!({
            "type": "dispatch.per_turn_cap.salvaged",
            "seq": 3,
            "completion_tokens": 999,
            "cap": 1000,
            "salvaged_tool_calls": 2,
            "bound": {"kind": "reasoning_checkpoint_interval", "value": 1000, "source": "built-in"},
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.per_turn_cap.salvaged", event.clone()))
            .expect("maps per-turn-cap")).unwrap();
        assert_eq!(
            payload["bound"],
            serde_json::json!({"kind": "reasoning_checkpoint_interval", "value": 1000, "source": "built-in"}),
            "the runtime's bound must forward verbatim onto the flow payload"
        );
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("the reasoning check-in interval") && detail.contains("built-in 1000"),
            "detail must name the KIND and provenance in words, not just a bare number; got {detail:?}"
        );
    }


    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn handle_event_forwards_a_discarded_tool_call_onto_the_flow_stream() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-discard"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.tool_call.discarded","seq":15,"ts":1,"name":"edit","arguments_chars":1,"cut":"server_length"}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect(
                "a discarded tool call must reach the flow stream — no day-file means the \
                 tailer's allowlist dropped it (#2836)",
            );

        let contents = std::fs::read_to_string(&day_file).unwrap();
        let records: Vec<serde_json::Value> = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| {
                v["session_id"] == crate::test_session("sess-discard").wire()
                    && v["payload"]["kind"] == "discarded_tool_call"
            })
            .collect();
        assert_eq!(records.len(), 1, "exactly one record; day-file was:\n{contents}");
        assert_eq!(records[0]["payload"]["name"], "edit");
        assert_eq!(records[0]["payload"]["cut"], "server_length");
        assert_eq!(records[0]["payload"]["severity"], "warn");
    }



    #[test]
    fn detector_telemetry_payload_maps_discarded_tool_call_event() {
        let event = serde_json::json!({
            "type": "dispatch.tool_call.discarded",
            "seq": 15,
            "name": "edit",
            "arguments_chars": 1,
            "cut": "server_length",
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.tool_call.discarded", event.clone()))
            .expect("maps discarded_tool_call")).unwrap();
        assert_eq!(payload["kind"], "discarded_tool_call");
        assert_eq!(
            payload["severity"], "warn",
            "destroyed work is not an `info` — it is the thing #2836 exists to stop"
        );
        assert_eq!(payload["name"], "edit");
        assert_eq!(payload["arguments_chars"], 1);
        assert_eq!(payload["cut"], "server_length");
        let detail = payload["detail"].as_str().expect("detail is a string");
        assert!(
            detail.contains("edit"),
            "detail must name the tool that was lost; got {detail:?}"
        );
        // Exact, because `contains` passed the live run's swallowed line continuation and its run of spaces.
        assert!(
            !detail.contains("  "),
            "operator-facing prose must not carry the source's own indentation; \
             got {detail:?}"
        );
        assert!(
            detail.contains("1 character of"),
            "one character is not '1 characters'; got {detail:?}"
        );
    }

    #[test]
    fn a_discarded_tool_call_detail_pluralizes_above_one_character() {
        let event = serde_json::json!({
            "type": "dispatch.tool_call.discarded",
            "seq": 3,
            "name": "write",
            "arguments_chars": 42,
            "cut": "runtime_abort:degenerate",
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.tool_call.discarded", event.clone()))
            .expect("maps discarded_tool_call")).unwrap();
        let detail = payload["detail"].as_str().expect("detail is a string");
        assert!(detail.contains("42 characters of"), "got {detail:?}");
        assert!(!detail.contains("  "), "got {detail:?}");
        assert_eq!(payload["cut"], "runtime_abort:degenerate");
    }


    #[test]
    fn detector_telemetry_payload_maps_malformed_tool_names_event() {
        let event = serde_json::json!({
            "type": "dispatch.tool.malformed_names",
            "seq": 4,
            "count": 5,
            "model": "mistralai/devstral-small-2-2512",
            "sample_name_prefix": "} catch (error) { --- [TOOL_CALLS]",
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.tool.malformed_names", event.clone()))
            .expect("maps malformed_tool_names")).unwrap();
        assert_eq!(payload["kind"], "malformed_tool_names");
        assert_eq!(payload["severity"], "warn");
        assert_eq!(payload["count"], 5);
        assert_eq!(payload["model"], "mistralai/devstral-small-2-2512");
        assert_eq!(payload["sample_name_prefix"], "} catch (error) { --- [TOOL_CALLS]");
        let detail = payload["detail"].as_str().expect("detail is a string");
        assert!(
            detail.contains('5') && detail.contains("mistralai/devstral-small-2-2512"),
            "detail must weave in count + model; got {detail:?}"
        );
        assert_eq!(payload["reason"], "not_a_tool");
        assert!(
            !detail.contains("not granted"),
            "the not-a-tool wording must never say 'not granted' — that's the OTHER reason's wording"
        );
    }

    #[test]
    fn detector_telemetry_payload_maps_real_tool_not_granted_reason() {
        let event = serde_json::json!({
            "type": "dispatch.tool.malformed_names",
            "seq": 4,
            "count": 1,
            "model": "mistralai/devstral-small-2-2512",
            "sample_name_prefix": "bash",
            "reason": "real_tool_not_granted",
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.tool.malformed_names", event.clone()))
            .expect("maps malformed_tool_names")).unwrap();
        assert_eq!(payload["kind"], "malformed_tool_names", "same detector kind, different reason");
        assert_eq!(payload["reason"], "real_tool_not_granted");
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("not granted") && detail.contains("bash"),
            "detail must name the offending tool and say it's not granted; got {detail:?}"
        );
        assert!(
            !detail.contains("[TOOL_CALLS]") && !detail.contains("quoted"),
            "must NOT use the not-a-tool wording — bash is a real tool; got {detail:?}"
        );
    }

    #[test]
    #[serial] // reaches emit_telemetry() -> darkmux_flow::record() via poll_and_emit()
    fn handle_event_malformed_tool_names_and_tool_failure_accumulate_separately() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        let lines = "\
            {\"type\":\"tool.completed\",\"tool_seq\":1,\"tool_name\":\"read\",\"ok\":true}\n\
            {\"type\":\"tool.completed\",\"tool_seq\":2,\"tool_name\":\"bash\",\"ok\":false}\n\
            {\"type\":\"dispatch.tool.malformed_names\",\"seq\":1,\"count\":5,\"model\":\"devstral\",\"sample_name_prefix\":\"bogus\"}\n";
        std::fs::write(&path, lines).unwrap();
        state.poll_and_emit();

        assert_eq!(state.summary.fold.tool_calls(), 2, "total_tools counts only DISPATCHED calls");
        assert_eq!(
            state.summary.fold.tool_calls_failed(), 1,
            "exactly the one dispatched-and-failed call, never the 5 malformed ones"
        );
        assert_eq!(
            state.summary.fold.tool_calls_invalid_name, 5,
            "the coalesced event's count lands here, not in tool_calls/tool_calls_failed"
        );
        assert!(
            state.summary.detections.iter().any(|d| d.kind == DetectorKind::MalformedToolNames),
            "must also reach the envelope's detections array"
        );
    }

    #[test]
    #[serial]
    fn handle_event_ungranted_and_not_a_tool_reasons_accumulate_separately() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        let lines = "\
            {\"type\":\"dispatch.tool.malformed_names\",\"seq\":1,\"count\":3,\"model\":\"devstral\",\"sample_name_prefix\":\"bogus\",\"reason\":\"not_a_tool\"}\n\
            {\"type\":\"dispatch.tool.malformed_names\",\"seq\":2,\"count\":2,\"model\":\"devstral\",\"sample_name_prefix\":\"bash\",\"reason\":\"real_tool_not_granted\"}\n\
            {\"type\":\"dispatch.tool.malformed_names\",\"seq\":3,\"count\":1,\"model\":\"devstral\",\"sample_name_prefix\":\"legacy\"}\n";
        std::fs::write(&path, lines).unwrap();
        state.poll_and_emit();

        assert_eq!(
            state.summary.fold.tool_calls_invalid_name, 4,
            "the not_a_tool event's 3 plus the reason-less (legacy) event's 1 = 4"
        );
        assert_eq!(
            state.summary.fold.tool_calls_ungranted, 2,
            "the real_tool_not_granted event's 2, kept in its OWN bucket"
        );
        let kinds_and_reasons: Vec<(DetectorKind, &str)> = state
            .summary
            .detections
            .iter()
            .map(|d| (d.kind, d.reason.as_deref().unwrap()))
            .collect();
        assert_eq!(
            kinds_and_reasons,
            vec![
                (DetectorKind::MalformedToolNames, "not_a_tool"),
                (DetectorKind::MalformedToolNames, "real_tool_not_granted"),
                (DetectorKind::MalformedToolNames, "not_a_tool"),
            ],
            "detections array must carry each firing's own reason"
        );
    }

    #[test]
    fn detector_telemetry_payload_forwards_bound_for_per_turn_cap_salvaged_max_tokens_per_call() {
        let event = serde_json::json!({
            "type": "dispatch.per_turn_cap.salvaged",
            "seq": 5,
            "completion_tokens": 3999,
            "cap": 4000,
            "salvaged_tool_calls": 1,
            "bound": {"kind": "max_tokens_per_call", "value": 4000, "source": "config"},
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.per_turn_cap.salvaged", event.clone()))
            .expect("maps per-turn-cap")).unwrap();
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("the per-call token cap") && detail.contains("config 4000"),
            "detail must name max_tokens_per_call's kind + config provenance; got {detail:?}"
        );
    }

    #[test]
    fn detector_telemetry_payload_forwards_bound_for_intra_turn_stall_recovered() {
        let event = serde_json::json!({
            "type": "dispatch.intra_turn_stall.recovered",
            "seq": 6,
            "completion_tokens": 500,
            "recoveries_used": 1,
            "recoveries_budget": 2,
            "bound": {"kind": "max_tokens_per_call", "value": 10000, "source": "env"},
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.intra_turn_stall.recovered", event.clone()))
            .expect("maps intra-turn-stall")).unwrap();
        assert_eq!(
            payload["bound"],
            serde_json::json!({"kind": "max_tokens_per_call", "value": 10000, "source": "env"}),
        );
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("the per-call token cap") && detail.contains("env 10000"),
            "got {detail:?}"
        );
    }

    #[test]
    fn detector_telemetry_payload_falls_back_to_legacy_wording_when_bound_absent() {
        let event = serde_json::json!({
            "type": "dispatch.per_turn_cap.salvaged",
            "seq": 3,
            "completion_tokens": 999,
            "cap": 1000,
            "salvaged_tool_calls": 2,
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.per_turn_cap.salvaged", event.clone()))
            .expect("maps per-turn-cap even without a bound field")).unwrap();
        assert!(payload.get("bound").is_none(), "no bound field on the event -> none on the payload");
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("salvaged; request bound was the per-call cap"),
            "must degrade to the (#2190-reworded) generic wording, got {detail:?}"
        );
    }

    /// (#2190) Enumerated by hand against `runtime/src/bounds.rs`'s `BoundKind`: add each new variant here.
    #[test]
    fn bound_label_names_every_bound_kind() {
        let cases = [
            ("reasoning_checkpoint_interval", "the reasoning check-in interval"),
            ("generation_checkpoint_interval", "the generation check-in interval"),
            ("max_tokens_per_call", "the per-call token cap"),
            ("max_turns", "the max-turns cap"),
            ("max_tokens", "the cumulative max-tokens cap"),
            ("inactivity_timeout", "the inactivity timeout"),
        ];
        for (kind, expected) in cases {
            assert_eq!(
                bound_label(kind),
                expected,
                "bound_label(\"{kind}\") must resolve to a named clause, not fall to \
                 the `other` (\"an unrecognized bound (...)\") arm"
            );
        }
    }

    #[test]
    fn detector_telemetry_payload_names_generation_checkpoint_interval_bound() {
        let event = serde_json::json!({
            "type": "dispatch.intra_turn_stall.recovered",
            "seq": 7,
            "completion_tokens": 648,
            "recoveries_used": 2,
            "recoveries_budget": 2,
            "bound": {"kind": "generation_checkpoint_interval", "value": 4000, "source": "built-in"},
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.intra_turn_stall.recovered", event.clone()))
            .expect("maps intra-turn-stall")).unwrap();
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("the generation check-in interval (built-in 4000)"),
            "must name the generation check-in interval, not \"an unrecognized bound\"; got {detail:?}"
        );
        assert!(
            !detail.contains("unrecognized"),
            "must never render as an unrecognized bound; got {detail:?}"
        );
        assert!(
            detail.contains("dropped + recovered; request bound was"),
            "must use the non-causal '; request bound was' phrasing, got {detail:?}"
        );
    }

    #[test]
    fn an_unknown_verdict_or_reason_is_never_reported_as_a_known_value() {
        let known = |v: &str| {
            let c = match darkmux_trajectory::parse_line(&format!(r#"{{"type":"dispatch.checkpoint","seq":1,"verdict":"{v}"}}"#)) {
                Some(darkmux_trajectory::TrajectoryEvent::Checkpoint(c)) => c,
                other => panic!("{other:?}"),
            };
            checkpoint_payload(&c)
        };
        assert!(matches!(known("conclude").map(|p| p.verdict), Some(CheckpointVerdict::Conclude)));
        assert!(matches!(known("continue").map(|p| p.verdict), Some(CheckpointVerdict::Continue)));
        assert!(known("from_the_future").is_none(), "no checkpoint record claims a verdict nobody read");

        let m = |r: &str| {
            match darkmux_trajectory::parse_line(&format!(r#"{{"type":"dispatch.tool.malformed_names","count":2,"reason":"{r}"}}"#)) {
                Some(darkmux_trajectory::TrajectoryEvent::MalformedToolNames(m)) => malformed_detail(&m),
                other => panic!("{other:?}"),
            }
        };
        let unknown = m("from_the_future");
        assert!(unknown.contains("reason this darkmux does not know"), "{unknown}");
        assert!(!unknown.contains("not a real tool") && !unknown.contains("REAL tool"), "{unknown}");
        assert!(m("not_a_tool").contains("not a real tool"));
    }

    #[test]
    fn detector_telemetry_payload_maps_empty_tool_calls_recovered_event() {
        let event = serde_json::json!({
            "type": "dispatch.empty_tool_calls.recovered",
            "seq": 2,
            "completion_tokens": 286,
            "recoveries_used": 2,
            "recoveries_budget": 2,
            "bound": {"kind": "generation_checkpoint_interval", "value": 4000, "source": "built-in"},
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.empty_tool_calls.recovered", event.clone()))
            .expect("maps empty_tool_calls")).unwrap();
        assert_eq!(payload["kind"], serde_json::json!("empty_tool_calls"));
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("finish_reason=tool_calls with no tool calls"),
            "detail must name the real shape, got {detail:?}"
        );
        assert!(
            !detail.contains("runaway-reasoning"),
            "must NOT use the runaway-reasoning wording for this shape, got {detail:?}"
        );
    }

    #[test]
    fn detector_telemetry_payload_maps_escalation_triggered_event() {
        let event = serde_json::json!({
            "type": "dispatch.escalation.triggered",
            "seq": 4,
            "reason": "escalation_empty_tool_calls",
            "model": "devstral-small-2-2512",
            "prompt_tokens": 19133,
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.escalation.triggered", event.clone()))
            .expect("maps escalation")).unwrap();
        assert_eq!(payload["kind"], serde_json::json!("escalation"));
        assert_eq!(payload["model"], serde_json::json!("devstral-small-2-2512"));
        assert_eq!(payload["prompt_tokens"], serde_json::json!(19133));
        assert_eq!(payload["reason"], serde_json::json!("escalation_empty_tool_calls"));
        let detail = payload["detail"].as_str().unwrap();
        assert!(
            detail.contains("devstral-small-2-2512") && detail.contains("19133"),
            "detail must also name model + prompt_tokens in prose, got {detail:?}"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn handle_event_per_turn_cap_salvaged_carries_bound_into_the_detections_summary() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-bound-detections"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.per_turn_cap.salvaged","seq":1,"ts":1,"completion_tokens":999,"cap":1000,"salvaged_tool_calls":1,"bound":{"kind":"reasoning_checkpoint_interval","value":1000,"source":"built-in"}}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        assert_eq!(state.summary.detections.len(), 1, "one detection recorded");
        assert_eq!(
            state.summary.detections[0].bound,
            Some(BoundRef {
                kind: "reasoning_checkpoint_interval".into(),
                value: Some(1000),
                source: Some("built-in".into()),
            }),
            "bound must survive into the envelope-bound detections summary, not just the live flow record"
        );
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn handle_event_dispatch_checkpoint_forwards_bound() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-checkpoint-bound"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.checkpoint","seq":1,"ts":1,"checkpoint":1,"slice_tokens":900,"tail_ratio":0.1,"verdict":"continue","bound":{"kind":"reasoning_checkpoint_interval","value":1000,"source":"config"}}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");

        let contents = std::fs::read_to_string(&day_file).unwrap();
        let record = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["session_id"] == crate::test_session("sess-checkpoint-bound").wire() && v["action"] == "dispatch.checkpoint")
            .expect("dispatch.checkpoint record must exist");
        assert_eq!(
            record["payload"]["bound"],
            serde_json::json!({"kind": "reasoning_checkpoint_interval", "value": 1000, "source": "config"}),
            "dispatch.checkpoint's payload must forward the runtime's bound verbatim"
        );
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn handle_event_dispatch_checkpoint_forwards_policy_and_would_conclude() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-checkpoint-policy"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.checkpoint","seq":1,"ts":1,"checkpoint":1,"slice_tokens":900,
                "tail_ratio":0.17,"verdict":"continue","judged_chars":121276,"policy":"observe",
                "would_conclude":true,
                "bound":{"kind":"reasoning_checkpoint_interval","value":1000,"source":"built-in"}}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let contents = std::fs::read_to_string(&day_file).unwrap();
        let record = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["session_id"] == crate::test_session("sess-checkpoint-policy").wire() && v["action"] == "dispatch.checkpoint")
            .expect("dispatch.checkpoint record must exist");
        assert_eq!(record["payload"]["policy"], "observe");
        assert_eq!(record["payload"]["would_conclude"], true);
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn handle_event_degenerate_gate_observation_forwards_repetition_stamped_observe() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-gate-observe"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.gate.observation","seq":2,"ts":1,"observation":17,
                "slice_chars":68000,"tail_ratio":0.2423332,"interval_tokens":1000,
                "degenerate":true,"policy":"observe","acted":false}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let contents = std::fs::read_to_string(&day_file).unwrap();
        let record = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["session_id"] == crate::test_session("sess-gate-observe").wire() && v["action"] == "telemetry.detector")
            .expect("a telemetry.detector record must exist for the degenerate observation");
        assert_eq!(record["payload"]["kind"], "repetition");
        assert_eq!(record["payload"]["turn_seq"], 2);
        assert_eq!(record["payload"]["policy"], "observe");
        assert_eq!(record["payload"]["acted"], false);
        let detail = record["payload"]["detail"].as_str().unwrap();
        assert!(detail.contains("recorded, not concluded"), "got {detail:?}");
    }

    #[test]
    #[serial]
    fn a_refused_compaction_reaches_the_flow_stream_as_a_detector_record() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-compaction-skipped"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"compaction.skipped","turn":7,"attempted_generation":3,"ts":1,"messages":42,"reason":"summary longer than the turns it replaces"}"#,
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-compaction-skipped"));
        let detectors: Vec<&serde_json::Value> =
            records.iter().filter(|v| v["action"] == "telemetry.detector").collect();
        assert_eq!(detectors.len(), 1, "one record for the refusal; got {records:?}");
        let payload = &detectors[0]["payload"];
        assert_eq!(payload["kind"], "compaction_skipped");
        assert_eq!(payload["severity"], "warn", "a refusal recovered nothing: never the check-marked `info`");
        let detail = payload["detail"].as_str().unwrap();
        for part in ["turn 7", "generation 3", "42 messages", "summary longer than the turns it replaces"] {
            assert!(detail.contains(part), "detail must name {part:?}; got {detail:?}");
        }
    }

    #[test]
    #[serial]
    fn handle_event_gate_abort_forwards_repetition_stamped_enforce() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-gate-abort"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.gate.abort","seq":2,"ts":1,"observation":6,
                "slice_chars":24000,"generated_chars":8000,"interval_tokens":1000,
                "tool_call_in_flight":false,"policy":"enforce","acted":true}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let contents = std::fs::read_to_string(&day_file).unwrap();
        let record = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["session_id"] == crate::test_session("sess-gate-abort").wire() && v["action"] == "telemetry.detector")
            .expect("a telemetry.detector record must exist for the abort");
        assert_eq!(record["payload"]["kind"], "repetition");
        assert_eq!(record["payload"]["turn_seq"], 2);
        assert_eq!(record["payload"]["policy"], "enforce");
        assert_eq!(record["payload"]["acted"], true);
    }

    #[test]
    #[serial]
    fn handle_event_gate_observation_from_a_pre_policy_runtime_forwards_policy_as_null() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-gate-legacy"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        // No `policy` or `acted` keys: a runtime from before #2887.
        state.handle_event(
            r#"{"type":"dispatch.gate.observation","seq":2,"ts":1,"observation":17,
                "slice_chars":68000,"tail_ratio":0.2423332,"interval_tokens":1000,
                "degenerate":true}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");
        let contents = std::fs::read_to_string(&day_file).unwrap();
        let record = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["session_id"] == crate::test_session("sess-gate-legacy").wire() && v["action"] == "telemetry.detector")
            .expect("a telemetry.detector record must exist for the degenerate observation");
        assert!(record["payload"]["policy"].is_null(), "got {}", record["payload"]);
        assert!(record["payload"]["acted"].is_null(), "got {}", record["payload"]);
        let detail = record["payload"]["detail"].as_str().unwrap();
        assert!(!detail.contains("observed"), "got {detail:?}");
        assert!(!detail.contains("ended the call"), "got {detail:?}");
    }

    #[test]
    fn turn_tokens_payload_maps_usage_to_per_turn_payload() {
        let event = serde_json::json!({
            "type": "model.completed",
            "seq": 12,
            "finish_reason": "tool_calls",
            "usage": { "prompt_tokens": 24000, "completion_tokens": 850 },
        });
        let payload = serde_json::to_value(turn_tokens_payload(&mc(event.clone()), "coder", "m", "ep", None)).unwrap();
        assert_eq!(payload["turn_seq"], 12);
        assert_eq!(payload["prompt_tokens"], 24000);
        assert_eq!(payload["completion_tokens"], 850);
        assert_eq!(payload["total_tokens"], 24850);
        assert!(payload["reasoning_tokens"].is_null());
        assert!(payload["cached_tokens"].is_null());
    }

    #[test]
    fn turn_tokens_payload_carries_cache_writes_read_back_from_the_trajectory() {
        let event = serde_json::json!({
            "type": "model.completed", "seq": 3, "finish_reason": "stop",
            "usage": { "prompt_tokens": 1000, "completion_tokens": 9, "total_tokens": 1009, "cached_tokens": 900, "cache_write_tokens": 96 },
        });
        let payload = serde_json::to_value(turn_tokens_payload(&mc(event), "reviewer", "m", "ep", None)).unwrap();
        assert_eq!((payload["cached_tokens"].as_u64(), payload["cache_write_tokens"].as_u64()), (Some(900), Some(96)), "{payload}");
    }

    #[test]
    fn turn_tokens_payload_maps_reasoning_and_cached_tokens_when_present() {
        let event = serde_json::json!({
            "type": "model.completed",
            "seq": 7,
            "usage": {
                "prompt_tokens": 75, "completion_tokens": 1186, "total_tokens": 1261,
                "reasoning_tokens": 1024, "cached_tokens": 64,
            },
        });
        let payload = serde_json::to_value(turn_tokens_payload(&mc(event.clone()), "coder", "m", "ep", None)).unwrap();
        assert_eq!(payload["reasoning_tokens"], 1024);
        assert_eq!(payload["cached_tokens"], 64);
        assert!(payload["reasoning_tokens"].as_u64().unwrap() <= payload["completion_tokens"].as_u64().unwrap());
    }

    /// (#1444) A recorded `gemini-2.5-flash` block: the endpoint billed 11,598 tokens where prompt plus
    /// completion is 10,098.
    #[test]
    fn turn_tokens_payload_prefers_the_providers_own_total() {
        let event = serde_json::json!({
            "type": "model.completed",
            "seq": 4,
            "usage": { "prompt_tokens": 9970, "completion_tokens": 128, "total_tokens": 11598 },
        });
        let payload = serde_json::to_value(turn_tokens_payload(&mc(event.clone()), "coder", "m", "ep", None)).unwrap();
        assert_eq!(
            payload["total_tokens"], 11598,
            "the provider's own total must win; prompt + completion (10098) understates by 1500"
        );
        assert_eq!(payload["prompt_tokens"], 9970);
        assert_eq!(payload["completion_tokens"], 128);
    }

    #[test]
    fn turn_tokens_payload_falls_back_to_the_sum_when_no_total_reported() {
        let event = serde_json::json!({
            "type": "model.completed",
            "seq": 5,
            "usage": { "prompt_tokens": 300, "completion_tokens": 45 },
        });
        let payload = serde_json::to_value(turn_tokens_payload(&mc(event.clone()), "coder", "m", "ep", None)).unwrap();
        assert_eq!(payload["total_tokens"], 345, "no reported total → derive from the split");
    }


    #[test]
    fn a_hosted_executions_record_claims_no_local_tier() {
        let rec = build_unmanaged_record(
            "coder",
            &crate::mission_test_session("m1", "sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            "gpt-remote",
            None,
            darkmux_flow::Payload::DispatchStart(DispatchStartPayload {
                endpoint: Some("azure:host/gpt-remote".to_string()),
                ..Default::default()
            }),
        );
        assert!(matches!(rec.tier, darkmux_flow::Tier::Darkmux), "{:?}", rec.tier);
        assert_eq!(serde_json::to_value(&rec).unwrap()["tier"], "darkmux");
    }

    #[test]
    fn build_unmanaged_record_threads_mission_id_through() {
        let rec = build_unmanaged_record(
            "coder",
            &crate::mission_test_session("m1", "sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            "gpt-remote",
            Some("p1"),
            darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()),
        );
        assert_eq!(
            rec.mission_id.as_deref(),
            Some("m1"),
            "mission_id must thread through verbatim, not get dropped on the way to FlowRecord"
        );
        assert_eq!(rec.phase_id.as_deref(), Some("p1"));

        let bare = build_unmanaged_record(
            "coder",
            &crate::test_session("sess-2"), &darkmux_types::execution_id::ExecutionId::mint(),
            "gpt-remote",
            None,
            darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()),
        );
        assert!(bare.mission_id.is_none(), "a None mission_id must never be fabricated into Some");
    }

    #[test]
    fn a_direct_completion_quotes_the_same_counts_as_its_usage_record() {
        let facts = crate::usage::CallFacts {
            call_kind: crate::usage::CallKind::SingleShot,
            role_id: Some("coder"),
            requested_model: "m",
            reported_model: None,
            endpoint: "ep",
            endpoint_id: None,
        };
        for counts in [
            darkmux_trajectory::UsageCounts { prompt: Some(9970), completion: Some(128), total: Some(11598), ..Default::default() },
            darkmux_trajectory::UsageCounts { prompt: Some(300), completion: Some(45), ..Default::default() },
            darkmux_trajectory::UsageCounts { reasoning: Some(0), cached: Some(64), ..Default::default() },
        ] {
            let end = single_call_complete(&crate::dispatch_envelope::DirectTokens::of(&counts), 0, 0);
            let complete = serde_json::to_value(&end).unwrap();
            let record = crate::usage::usage_payload(&facts, &counts);
            for key in ["prompt_tokens", "completion_tokens", "total_tokens", "reasoning_tokens", "cached_tokens"] {
                let recorded = serde_json::to_value(&record).unwrap().get(key).cloned().unwrap_or(serde_json::Value::Null);
                assert_eq!(complete.get(key).cloned().unwrap_or(serde_json::Value::Null), recorded, "{key} for {counts:?}");
            }
        }
    }

    #[test]
    fn turn_tokens_payload_marks_absent_or_null_usage_absent() {
        let absent = serde_json::json!({ "type": "model.completed", "seq": 3 });
        assert_eq!(serde_json::to_value(turn_tokens_payload(&mc(absent.clone()), "coder", "m", "ep", None)).unwrap()["token_source"], "absent", "absent usage → an absent record, no counts");
        let null = serde_json::json!({
            "type": "model.completed", "seq": 3, "usage": serde_json::Value::Null,
        });
        assert_eq!(serde_json::to_value(turn_tokens_payload(&mc(null.clone()), "coder", "m", "ep", None)).unwrap()["token_source"], "absent", "null usage → an absent record, no counts");
    }

    #[test]
    fn turn_tokens_payload_omits_an_unreported_count() {
        let event = serde_json::json!({
            "type": "model.completed",
            "seq": 1,
            "usage": { "completion_tokens": 500 },
        });
        let payload = serde_json::to_value(turn_tokens_payload(&mc(event.clone()), "coder", "m", "ep", None)).unwrap();
        assert!(payload.get("prompt_tokens").is_none(), "{payload}");
        assert_eq!(payload["completion_tokens"], 500);
        assert!(payload.get("total_tokens").is_none(), "{payload}");
    }

    #[test]
    fn heartbeat_payload_forwards_new_fields() {
        let event = serde_json::json!({
            "type": "model.partial",
            "seq": 1,
            "partial_index": 3,
            "cumulative_chars": 120,
            "generated_chars": 340,
            "ts": 1_758_700_000_123u64,
        });
        let payload = hb(event.clone());
        assert_eq!(payload["cumulative_chars"], 120);
        assert_eq!(payload["generated_chars"], 340);
        assert_eq!(payload["sampled_at_ms"], 1_758_700_000_123u64);
    }

    #[test]
    fn heartbeat_payload_forwards_the_writing_phase_only_when_present() {
        let writing = serde_json::json!({
            "type": "model.partial", "seq": 2, "partial_index": 7,
            "cumulative_chars": 0, "generated_chars": 812, "ts": 5_000u64,
            "phase": "writing_tool_call", "tool_name": "edit",
        });
        let payload = hb(writing.clone());
        assert_eq!(payload["phase"], "writing_tool_call");
        assert_eq!(payload["tool_name"], "edit");
        assert_eq!(payload["generated_chars"], 812);

        let plain = serde_json::json!({
            "type": "model.partial", "seq": 2, "partial_index": 3,
            "cumulative_chars": 10, "generated_chars": 40, "ts": 4_000u64,
        });
        let payload = hb(plain.clone());
        assert!(payload.get("phase").is_none(), "no phase key without a named call: {payload}");
        assert!(payload.get("tool_name").is_none(), "no tool_name key without a named call: {payload}");
    }

    fn heartbeats_in(flows: &std::path::Path) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(flows) {
            for e in entries.flatten() {
                for line in std::fs::read_to_string(e.path()).unwrap_or_default().lines() {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                    if v.get("action").and_then(|a| a.as_str()) == Some("dispatch.turn.heartbeat") {
                        out.push(v);
                    }
                }
            }
        }
        out
    }

    #[test]
    #[serial]
    fn tailer_stream_start_emits_an_opening_heartbeat_with_the_prompt_size() {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":140000}}"#
        )
        .unwrap();
        drop(f);
        state.poll_and_emit();

        let beats = heartbeats_in(&isolated.path().join("flows"));
        assert_eq!(beats.len(), 1, "a stream start must emit exactly one opening heartbeat: {beats:?}");
        let p = &beats[0]["payload"];
        assert_eq!(p["turn_seq"], 3);
        assert_eq!(p["generated_chars"], 0);
        assert_eq!(p["sampled_at_ms"], 1_758_700_000_000u64);
        assert_eq!(p["prompt_chars"], 144_000, "system + prompt chars: {p}");
        assert_eq!(*shared.lock().unwrap(), original_deadline);
    }

    #[test]
    #[serial]
    fn tailer_tool_call_writing_tick_emits_a_writing_heartbeat_without_resetting_the_deadline() {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"model.tool_call.writing","seq":2,"partial_index":9,"cumulative_chars":0,"generated_chars":1500,"phase":"writing_tool_call","tool_name":"write","ts":1758700070000}}"#
        )
        .unwrap();
        drop(f);
        state.poll_and_emit();

        let beats = heartbeats_in(&isolated.path().join("flows"));
        assert_eq!(beats.len(), 1, "a writing tick must forward as a heartbeat: {beats:?}");
        let p = &beats[0]["payload"];
        assert_eq!(p["phase"], "writing_tool_call");
        assert_eq!(p["tool_name"], "write");
        assert_eq!(p["generated_chars"], 1500);
        assert_eq!(p["sampled_at_ms"], 1_758_700_070_000u64);
        assert_eq!(
            *shared.lock().unwrap(),
            original_deadline,
            "a writing tick must not reset the inactivity deadline"
        );
    }

    #[test]
    #[serial]
    fn live_sender_for_honors_the_dispatch_opt_out_and_the_knob() {
        let k = "DARKMUX_LIVE_SAMPLE_MS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "250") };
        assert!(live_sender_for(false).is_none(), "an opted-out (lab) dispatch has no sender");
        assert!(live_sender_for(true).is_some());
        unsafe { std::env::set_var(k, "0") };
        assert!(live_sender_for(true).is_none(), "the knob still turns it off for everyone");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    /// Checked on the source: exercising the call site needs a real container.
    #[test]
    fn the_production_tailer_spawn_honors_the_dispatch_opt_out() {
        let src = include_str!("dispatch_internal.rs");
        let spawn = src.find("let (_tailer_stop_guard, tailer_handle) = spawn_guarded_tailer(").expect("the spawn site");
        let call = &src[spawn..spawn + src[spawn..].find(");").unwrap()];
        assert!(call.contains("live_sender_for(opts.live_channel)"), "the spawn must pass the dispatch's own live_channel");
        assert_eq!(src.matches("spawn_guarded_tailer(").count(), 2, "one definition, one production call");
    }

    /// Event times are fixed, so the live sampler's output is deterministic.
    fn live_fixture_lines() -> Vec<String> {
        let mut lines = vec![
            r#"{"type":"model.streaming.start","seq":1,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#.to_string(),
        ];
        let (mut gen, mut vis) = (0u64, 0u64);
        for i in 1..=60u64 {
            gen += 12;
            // Chunks 20..=22 are reasoning only: the visible count holds.
            if !(20..=22).contains(&i) {
                vis += 12;
            }
            lines.push(format!(
                r#"{{"type":"model.partial","seq":1,"partial_index":{i},"delta_chars":12,"cumulative_chars":{vis},"generated_chars":{gen},"ts":{}}}"#,
                1_758_700_000_000u64 + i * 20
            ));
        }
        lines.push(r#"{"type":"model.streaming.end","seq":1,"partial_count":60,"total_content_chars":684,"tool_calls_count":0,"observations":0,"idle_ticks":7,"idle_tick_us":91,"ts":1758700001300}"#.to_string());
        lines.push(r#"{"type":"compaction.start","generation":1,"requested_model":"util-4b","ts":1758700001400}"#.to_string());
        lines.push(r#"{"type":"compaction.call","generation":1,"requested_model":"util-4b","usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120},"ts":1758700001700}"#.to_string());
        lines
    }

    /// Actions only: a full record carries the host's `machine_uid`.
    fn record_actions_in(flows: &std::path::Path) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(flows) {
            for e in entries.flatten() {
                for line in std::fs::read_to_string(e.path()).unwrap_or_default().lines() {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                    if let Some(a) = v.get("action").and_then(|a| a.as_str()) {
                        out.push(a.to_string());
                    }
                }
            }
        }
        out
    }

    fn run_live_fixture(live: Option<darkmux_flow::live::LiveSender>) -> (Vec<String>, TrajectorySummary) {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let shared = Arc::new(Mutex::new(Instant::now()));
        let mut state = TailerState::new(traj_path.clone(), crate::test_session("live-sess"), darkmux_types::execution_id::ExecutionId::mint(), "coder".into(), "work-35b".into(), shared, 600)
            .with_compactor_model(Some("util-4b".into()))
            .with_live(live, 250);
        let mut f = std::fs::File::create(&traj_path).unwrap();
        for l in live_fixture_lines() {
            writeln!(f, "{l}").unwrap();
        }
        drop(f);
        state.poll_and_emit();
        state.live_flush_final();
        state.finish_live();
        (record_actions_in(&isolated.path().join("flows")), state.summary)
    }

    #[test]
    #[serial]
    fn tailer_live_channel_forwards_samples_and_writes_no_record() {
        let (without, _) = run_live_fixture(None);
        let sock_dir = TempDir::new().unwrap();
        let sock = sock_dir.path().join("live.sock");
        let rx = darkmux_flow::live::bind_ingest(&sock).unwrap();
        rx.set_nonblocking(true).unwrap();
        let (with, summary) = run_live_fixture(Some(darkmux_flow::live::LiveSender::to_path(sock)));
        assert!(!without.is_empty(), "the fixture writes durable records");
        assert_eq!(with, without, "the live channel added or changed flow records");

        let mut samples = Vec::new();
        let mut buf = [0u8; darkmux_flow::live::MAX_LIVE_DATAGRAM];
        while let Ok(n) = rx.recv(&mut buf) {
            samples.push(darkmux_flow::live::LiveSample::from_datagram(&buf[..n]).expect("a well-formed sample"));
        }
        let model: Vec<_> = samples.iter().filter(|s| s.kind == darkmux_flow::live::LiveKind::Model).collect();
        let utility: Vec<_> = samples.iter().filter(|s| s.kind == darkmux_flow::live::LiveKind::Utility).collect();
        // 1.2 s at a 250 ms cadence is about 5 steady samples, plus the opener and the burst's four edges.
        assert!((7..=14).contains(&model.len()), "{} model samples", model.len());
        assert!(model[0].fields.contains_key("prompt_chars"), "the opener goes first");
        assert!(model.iter().all(|s| s.session_id.as_deref() == Some(&*crate::test_session("live-sess").wire()) && s.cadence_ms == 250));
        let gens: Vec<u64> = model.iter().filter_map(|s| s.fields["generated_chars"].as_u64()).collect();
        // The burst's edges: the last visible chunk (19), the first reasoning one (20), the burst's last (22) and
        // the first visible chunk after it (23).
        for edge in [19 * 12, 20 * 12, 22 * 12, 23 * 12] {
            assert!(gens.contains(&edge), "burst edge {edge} missing from {gens:?}");
        }
        assert_eq!(gens.last(), Some(&(60 * 12)), "the final chunk was stranded: {gens:?}");
        assert_eq!(utility.len(), 2, "the compaction's start and end");
        assert_eq!(utility[0].fields["event"], "start");
        assert_eq!(utility[1].fields["event"], "end");
        assert_eq!(utility[0].fields["job_id"], utility[1].fields["job_id"]);
        assert_eq!(utility[1].fields["duration_ms"], 300);
        assert_eq!(utility[0].model.as_deref(), Some("util-4b"));

        let live = &summary.live;
        assert_eq!(live.samples_sent as usize, samples.len(), "the summary counts what was sent");
        assert_eq!((live.dropped_no_receiver, live.dropped_full), (0, 0));
        assert_eq!((live.enabled, live.cadence_ms), (true, 250));
        assert!(live.bytes > 0);
        assert!(live.sampler_us >= live.forward_us, "{live:?}");
        let json = serde_json::to_value(live.to_payload()).unwrap();
        assert_eq!(json["sampler_ms"], live.sampler_us as f64 / 1_000.0, "{json}");
        assert!(json.get("sampler_us").is_none() && json.get("forward_us").is_none(), "milliseconds only: {json}");
    }

    #[test]
    #[serial]
    fn utility_sends_count_in_the_stamped_sampler_cost() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let sock_dir = TempDir::new().unwrap();
        let sock = sock_dir.path().join("live.sock");
        let rx = darkmux_flow::live::bind_ingest(&sock).unwrap();
        rx.set_nonblocking(true).unwrap();
        let mut st = TailerState::new(tmp.path().join("trajectory.jsonl"), crate::test_session("u-sess"), darkmux_types::execution_id::ExecutionId::mint(), "coder".into(), "m".into(), Arc::new(Mutex::new(Instant::now())), 600)
            .with_live(Some(darkmux_flow::live::LiveSender::to_path(sock)), 250);
        let mut buf = [0u8; darkmux_flow::live::MAX_LIVE_DATAGRAM];
        for job in 0..200 {
            st.live_utility(serde_json::json!({ "event": "start", "job_id": job }), Some("util-4b"));
            while rx.recv(&mut buf).is_ok() {}
        }
        st.finish_live();
        let live = &st.summary.live;
        assert_eq!(live.samples_sent, 200, "{live:?}");
        assert!(live.forward_us > 0, "200 sends take measurable time: {live:?}");
        assert!(live.sampler_us >= live.forward_us, "the utility sends are missing from the stamped cost: {live:?}");
    }

    #[test]
    #[serial]
    fn tailer_refreshes_a_silent_tool_call_write_on_the_host_clock() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let traj = tmp.path().join("trajectory.jsonl");
        let sock_dir = TempDir::new().unwrap();
        let sock = sock_dir.path().join("live.sock");
        let rx = darkmux_flow::live::bind_ingest(&sock).unwrap();
        rx.set_nonblocking(true).unwrap();
        let mut st = TailerState::new(traj.clone(), crate::test_session("w-sess"), darkmux_types::execution_id::ExecutionId::mint(), "coder".into(), "m".into(), Arc::new(Mutex::new(Instant::now())), 600)
            .with_live(Some(darkmux_flow::live::LiveSender::to_path(sock)), 250);
        let t = 1_758_700_000_000u64;
        std::fs::write(
            &traj,
            format!(
                "{}\n{}\n",
                format_args!(r#"{{"type":"model.streaming.start","seq":1,"ts":{t},"system_chars":10,"prompt_chars":10}}"#),
                format_args!(r#"{{"type":"model.partial","seq":1,"partial_index":1,"cumulative_chars":0,"generated_chars":40,"phase":"writing_tool_call","tool_name":"write","ts":{}}}"#, t + 50),
            ),
        )
        .unwrap();
        st.poll_and_emit();
        for dt in [100u64, 300, 400, 600, 900, 1_200] {
            st.live_flush(t + dt);
        }
        let mut refreshed = Vec::new();
        let mut buf = [0u8; darkmux_flow::live::MAX_LIVE_DATAGRAM];
        while let Ok(n) = rx.recv(&mut buf) {
            let s = darkmux_flow::live::LiveSample::from_datagram(&buf[..n]).unwrap();
            if let Some(r) = s.fields.get("refreshed_at_ms").and_then(|v| v.as_u64()) {
                assert_eq!(s.fields["sampled_at_ms"], t + 50, "a refresh keeps the state's own time");
                refreshed.push(r - t);
            }
            assert!(s.at_ms > t + 10_000_000, "a host send time, not the fixture's runtime time");
        }
        assert_eq!(refreshed, vec![300, 600, 900, 1_200], "one refresh per cadence, stamped with the host's clock");
        st.live_flush_final();
        assert!(rx.recv(&mut buf).is_err(), "no refresh from the final flush");
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&traj).unwrap();
        writeln!(f, r#"{{"type":"model.streaming.end","seq":1,"partial_count":1,"total_content_chars":0,"tool_calls_count":1,"observations":0,"ts":{}}}"#, t + 1_300).unwrap();
        drop(f);
        st.poll_and_emit();
        st.live_flush(t + 5_000);
        assert!(rx.recv(&mut buf).is_err(), "nothing after the stream ended");
    }

    #[test]
    #[serial]
    fn tailer_live_channel_with_no_daemon_drops_and_carries_on() {
        let (without, _) = run_live_fixture(None);
        let dir = TempDir::new().unwrap();
        let (off, off_summary) = run_live_fixture(None);
        assert_eq!((off_summary.live.enabled, off_summary.live.cadence_ms, off_summary.live.samples_sent), (false, 0, 0));
        assert_eq!(serde_json::to_value(off_summary.live.to_payload()).unwrap()["enabled"], false);
        assert_eq!(off, without);
        let (with, summary) = run_live_fixture(Some(darkmux_flow::live::LiveSender::to_path(dir.path().join("absent.sock"))));
        assert_eq!(with, without);
        assert_eq!(summary.live.samples_sent, 0);
        assert!(summary.live.dropped_no_receiver > 0, "no daemon is a no-receiver drop");
        assert_eq!(summary.live.dropped_full, 0);
    }

    fn two_event_poll(lines: &[&str]) -> (Vec<serde_json::Value>, Instant, Instant) {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let original_deadline = Instant::now() - Duration::from_secs(3600);
        let shared = Arc::new(Mutex::new(original_deadline));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let mut f = std::fs::File::create(&traj_path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        drop(f);
        state.poll_and_emit();
        // Payloads only: a full record carries the host's `machine_uid`.
        let beats = heartbeats_in(&isolated.path().join("flows"))
            .into_iter()
            .map(|r| serde_json::json!({ "payload": r["payload"].clone() }))
            .collect();
        let deadline = *shared.lock().unwrap();
        (beats, deadline, original_deadline)
    }

    #[test]
    #[serial]
    fn tailer_first_chunk_after_the_opener_emits_and_resets_the_deadline() {
        let (beats, deadline, original) = two_event_poll(&[
            r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":140000}"#,
            r#"{"type":"model.partial","seq":3,"partial_index":1,"cumulative_chars":0,"generated_chars":12,"ts":1758700000300}"#,
        ]);
        assert_eq!(beats.len(), 2, "opener AND first chunk must both emit: {beats:?}");
        assert_eq!(beats[0]["payload"]["generated_chars"], 0);
        assert_eq!(beats[1]["payload"]["generated_chars"], 12);
        assert!(deadline > original, "the first real chunk must reset the inactivity deadline");

        // The previous turn's last chunk emitted moments before this opener, so the 2 s window is shut.
        let (beats, _, _) = two_event_poll(&[
            r#"{"type":"model.partial","seq":2,"partial_index":40,"cumulative_chars":0,"generated_chars":900}"#,
            r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":140000}"#,
            r#"{"type":"model.partial","seq":3,"partial_index":1,"cumulative_chars":0,"generated_chars":12,"ts":1758700000300}"#,
        ]);
        assert_eq!(beats.len(), 3, "prev chunk, opener, and the new turn's first chunk all emit: {beats:?}");
    }

    #[test]
    #[serial]
    fn tailer_real_chunk_after_a_writing_tick_emits_and_resets_the_deadline() {
        let (beats, deadline, original) = two_event_poll(&[
            r#"{"type":"model.tool_call.writing","seq":2,"partial_index":9,"cumulative_chars":0,"generated_chars":1500,"phase":"writing_tool_call","tool_name":"write","ts":1758700070000}"#,
            r#"{"type":"model.partial","seq":2,"partial_index":10,"cumulative_chars":0,"generated_chars":1620,"ts":1758700070300}"#,
        ]);
        assert_eq!(beats.len(), 2, "tick AND the chunk after it must both emit: {beats:?}");
        assert_eq!(beats[0]["payload"]["phase"], "writing_tool_call");
        assert_eq!(beats[1]["payload"]["generated_chars"], 1620);
        assert!(deadline > original, "the real chunk after a tick must reset the inactivity deadline");
    }

    #[test]
    #[serial]
    fn tailer_chunks_and_ticks_still_coalesce_inside_the_window() {
        let (beats, _, _) = two_event_poll(&[
            r#"{"type":"model.partial","seq":2,"partial_index":1,"cumulative_chars":0,"generated_chars":10}"#,
            r#"{"type":"model.partial","seq":2,"partial_index":2,"cumulative_chars":0,"generated_chars":20}"#,
        ]);
        assert_eq!(beats.len(), 1, "two chunks in one window coalesce: {beats:?}");
        let (beats, deadline, original) = two_event_poll(&[
            r#"{"type":"model.tool_call.writing","seq":2,"partial_index":1,"cumulative_chars":0,"generated_chars":10,"phase":"writing_tool_call","tool_name":"write"}"#,
            r#"{"type":"model.tool_call.writing","seq":2,"partial_index":1,"cumulative_chars":0,"generated_chars":10,"phase":"writing_tool_call","tool_name":"write"}"#,
        ]);
        assert_eq!(beats.len(), 1, "two ticks in one window coalesce: {beats:?}");
        assert_eq!(deadline, original, "ticks never reset the deadline");
    }

    #[test]
    #[serial]
    fn tailer_prompt_progress_emits_a_heartbeat_with_the_fact_and_resets_the_deadline() {
        let (beats, deadline, original) = two_event_poll(&[
            r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#,
            r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":512,"total":2516}"#,
        ]);
        assert_eq!(beats.len(), 2, "opener and the first progress report both emit: {beats:?}");
        assert!(beats[0]["payload"].get("prompt_processed").is_none(), "the opener carries no progress: {beats:?}");
        let p = &beats[1]["payload"];
        assert_eq!((p["prompt_processed"].as_u64(), p["prompt_total"].as_u64()), (Some(512), Some(2516)), "{p}");
        assert_eq!(p["turn_seq"], 3);
        assert_eq!(p["generated_chars"], 0, "prefill generated nothing: {p}");
        assert_eq!(p["sampled_at_ms"], 1_758_700_008_000u64);
        assert!(p.get("prompt_chars").is_none(), "a progress beat is not an opener: {p}");
        assert!(deadline > original, "an advancing prefill must reset the inactivity deadline");
    }

    #[test]
    #[serial]
    fn tailer_prompt_progress_that_did_not_advance_does_not_reset_the_deadline() {
        let (_, deadline, original) = two_event_poll(&[
            r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#,
            r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":0,"total":2516}"#,
        ]);
        assert_eq!(deadline, original, "a zero report must not reset the deadline");
        let (_, deadline, original) = two_event_poll(&[
            r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":512,"total":2516}"#,
            r#"{"type":"model.prompt.progress","seq":3,"ts":1758700009000,"processed":512,"total":2516}"#,
        ]);
        assert!(deadline > original, "the first report advanced");
    }

    #[test]
    #[serial]
    fn tailer_a_repeated_progress_report_neither_resets_the_deadline_nor_writes_a_beat() {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let shared = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(3600)));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let append = |line: &str| writeln!(std::fs::OpenOptions::new().create(true).append(true).open(&traj_path).unwrap(), "{line}").unwrap();
        append(r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#);
        append(r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":512,"total":2516}"#);
        state.poll_and_emit();
        let after_first = *shared.lock().unwrap();
        let beats_after_first = heartbeats_in(&isolated.path().join("flows")).len();
        std::thread::sleep(Duration::from_millis(30));
        state.last_heartbeat_at = state.last_heartbeat_at.map(|t| t - HEARTBEAT_MIN_INTERVAL);
        append(r#"{"type":"model.prompt.progress","seq":3,"ts":1758700010000,"processed":512,"total":2516}"#);
        state.poll_and_emit();
        assert_eq!(*shared.lock().unwrap(), after_first, "a repeated count moved the inactivity deadline");
        assert_eq!(heartbeats_in(&isolated.path().join("flows")).len(), beats_after_first, "a repeated count wrote a durable heartbeat");
    }

    #[test]
    #[serial]
    fn tailer_chunks_after_the_prefill_are_never_prompt_phase() {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let shared = Arc::new(Mutex::new(Instant::now()));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let append = |line: &str| writeln!(std::fs::OpenOptions::new().create(true).append(true).open(&traj_path).unwrap(), "{line}").unwrap();
        append(r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#);
        append(r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":2516,"total":2516}"#);
        state.poll_and_emit();
        for i in 1..=30u64 {
            state.last_heartbeat_at = state.last_heartbeat_at.map(|t| t - HEARTBEAT_MIN_INTERVAL);
            append(&format!(r#"{{"type":"model.partial","seq":3,"partial_index":{i},"cumulative_chars":0,"generated_chars":0,"ts":{}}}"#, 1_758_700_009_000u64 + i * 2000));
            state.poll_and_emit();
        }
        let beats = heartbeats_in(&isolated.path().join("flows"));
        assert_eq!(beats.len(), 32, "every chunk wrote a durable beat: {}", beats.len());
        let prompt_phase: Vec<&serde_json::Value> = beats
            .iter()
            .filter(|b| darkmux_flow::is_prompt_phase_heartbeat(&serde_json::from_value(b["payload"].clone()).unwrap()))
            .collect();
        assert_eq!(prompt_phase.len(), 2, "only the opener and the report travel, not {} of 32", prompt_phase.len());
        assert!(prompt_phase[0]["payload"].get("prompt_chars").is_some());
        assert_eq!(prompt_phase[1]["payload"]["prompt_processed"], 2516);
    }

    #[test]
    #[serial]
    fn tailer_a_progress_report_after_the_first_chunk_writes_no_beat() {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let shared = Arc::new(Mutex::new(Instant::now()));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let append = |line: &str| writeln!(std::fs::OpenOptions::new().create(true).append(true).open(&traj_path).unwrap(), "{line}").unwrap();
        let open_window = |s: &mut TailerState| s.last_heartbeat_at = s.last_heartbeat_at.map(|t| t - HEARTBEAT_MIN_INTERVAL);
        append(r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#);
        append(r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":512,"total":2516}"#);
        state.poll_and_emit();
        open_window(&mut state);
        append(r#"{"type":"model.partial","seq":3,"partial_index":1,"cumulative_chars":2,"generated_chars":2,"ts":1758700009000}"#);
        state.poll_and_emit();
        open_window(&mut state);
        append(r#"{"type":"model.prompt.progress","seq":3,"ts":1758700010000,"processed":2516,"total":2516}"#);
        state.poll_and_emit();
        open_window(&mut state);
        append(r#"{"type":"model.partial","seq":3,"partial_index":2,"cumulative_chars":9,"generated_chars":9,"ts":1758700012000}"#);
        state.poll_and_emit();
        let beats = heartbeats_in(&isolated.path().join("flows"));
        let shape: Vec<(Option<u64>, Option<u64>)> =
            beats.iter().map(|b| (b["payload"]["partial_index"].as_u64(), b["payload"]["prompt_processed"].as_u64())).collect();
        assert_eq!(shape, [(None, None), (None, Some(512)), (Some(1), Some(512)), (Some(2), Some(2516))], "the late report rides the next chunk's beat only");
        let prompt_phase = beats
            .iter()
            .filter(|b| darkmux_flow::is_prompt_phase_heartbeat(&serde_json::from_value(b["payload"].clone()).unwrap()))
            .count();
        assert_eq!(prompt_phase, 2, "the opener and the report before the first chunk");
    }

    fn relay_rig() -> (darkmux_types::test_isolation::IsolatedState, TempDir, TailerState) {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let state = TailerState::new(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::new(Mutex::new(Instant::now())),
            600,
        );
        (isolated, tmp, state)
    }

    fn relay_feed(tmp: &TempDir, state: &mut TailerState, line: &str) {
        use std::io::Write;
        writeln!(std::fs::OpenOptions::new().create(true).append(true).open(tmp.path().join("trajectory.jsonl")).unwrap(), "{line}").unwrap();
        state.last_heartbeat_at = state.last_heartbeat_at.map(|t| t - HEARTBEAT_MIN_INTERVAL);
        state.poll_and_emit();
    }

    #[test]
    #[serial]
    fn tailer_marks_the_first_generation_beat_of_every_stream() {
        let (isolated, tmp, mut state) = relay_rig();
        relay_feed(&tmp, &mut state, r#"{"type":"model.streaming.start","seq":1,"ts":1758700000000,"system_chars":10,"prompt_chars":10}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.partial","seq":1,"partial_index":1,"cumulative_chars":5,"generated_chars":5,"ts":1758700001000}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.streaming.start","seq":2,"ts":1758700004000,"system_chars":10,"prompt_chars":20}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.partial","seq":2,"partial_index":1,"cumulative_chars":5,"generated_chars":5,"ts":1758700006000}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.partial","seq":2,"partial_index":2,"cumulative_chars":9,"generated_chars":9,"ts":1758700008000}"#);
        let marked: Vec<(u64, u64)> = heartbeats_in(&isolated.path().join("flows"))
            .iter()
            .filter(|b| b["payload"]["hub_relay"] == true)
            .map(|b| (b["payload"]["turn_seq"].as_u64().unwrap(), b["payload"]["partial_index"].as_u64().unwrap()))
            .collect();
        assert_eq!(marked, [(1, 1), (2, 1)], "each stream's first generation beat, 5 s apart");
    }

    #[test]
    #[serial]
    fn tailer_a_new_stream_on_the_same_turn_reads_its_prefill_again() {
        let (isolated, tmp, mut state) = relay_rig();
        relay_feed(&tmp, &mut state, r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":10,"prompt_chars":10}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.partial","seq":3,"partial_index":1,"cumulative_chars":5,"generated_chars":5,"ts":1758700001000}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.streaming.start","seq":3,"ts":1758700002000,"system_chars":10,"prompt_chars":20}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.prompt.progress","seq":3,"ts":1758700003000,"processed":512,"total":1024}"#);
        let beats = heartbeats_in(&isolated.path().join("flows"));
        let last = beats.last().expect("beats");
        assert_eq!(last["payload"]["prompt_processed"], 512, "the report wrote a beat: {last}");
        assert!(darkmux_flow::is_prompt_phase_heartbeat(&serde_json::from_value(last["payload"].clone()).unwrap()), "{last}");
    }

    #[test]
    #[serial]
    fn tailer_marks_one_generation_beat_per_20_s_for_the_hub() {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let shared = Arc::new(Mutex::new(Instant::now()));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let append = |line: &str| writeln!(std::fs::OpenOptions::new().create(true).append(true).open(&traj_path).unwrap(), "{line}").unwrap();
        append(r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#);
        append(r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":2516,"total":2516}"#);
        state.poll_and_emit();
        const FIRST: u64 = 1_758_700_010_000;
        for i in 0..=30u64 {
            state.last_heartbeat_at = state.last_heartbeat_at.map(|t| t - HEARTBEAT_MIN_INTERVAL);
            append(&format!(
                r#"{{"type":"model.partial","seq":3,"partial_index":{},"cumulative_chars":{},"generated_chars":{},"ts":{}}}"#,
                i + 1,
                i * 30,
                i * 40 + 4,
                FIRST + i * 2000
            ));
            state.poll_and_emit();
        }
        let beats = heartbeats_in(&isolated.path().join("flows"));
        assert_eq!(beats.len(), 33, "every chunk wrote a durable beat");
        let relayed: Vec<u64> = beats
            .iter()
            .filter(|b| b["payload"]["hub_relay"] == true)
            .map(|b| b["payload"]["sampled_at_ms"].as_u64().unwrap() - FIRST)
            .collect();
        assert_eq!(relayed, [0, 2_000, 22_000, 42_000], "the stream-open chunk, the first real output, then one per 20 s from it");
        let to_hub = beats
            .iter()
            .filter(|b| darkmux_flow::heartbeat_rides_hub(&serde_json::from_value(b["payload"].clone()).unwrap()))
            .count();
        assert_eq!(to_hub, 6, "the opener, the report and four generation beats");
    }

    /// Real shape: PG2's turn 8 (2026-10-18), chunk times and counts as written, writing ticks every 2 s.
    #[test]
    #[serial]
    fn tailer_relays_a_short_turns_first_output_and_its_tool_call() {
        let (isolated, tmp, mut state) = relay_rig();
        relay_feed(&tmp, &mut state, r#"{"type":"model.streaming.start","seq":8,"ts":1792325897697,"system_chars":10,"prompt_chars":57235}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.partial","seq":8,"partial_index":1,"cumulative_chars":0,"generated_chars":3,"ts":1792325898984}"#);
        relay_feed(&tmp, &mut state, r#"{"type":"model.partial","seq":8,"partial_index":163,"cumulative_chars":0,"generated_chars":656,"ts":1792325900856}"#);
        for ts in [1_792_325_903_460u64, 1_792_325_905_469, 1_792_325_907_476] {
            relay_feed(&tmp, &mut state, &format!(r#"{{"type":"model.tool_call.writing","seq":8,"partial_index":293,"cumulative_chars":262,"generated_chars":1238,"phase":"writing_tool_call","tool_name":"edit","ts":{ts}}}"#));
        }
        let marked: Vec<u64> = heartbeats_in(&isolated.path().join("flows"))
            .iter()
            .filter(|b| b["payload"]["hub_relay"] == true)
            .map(|b| b["payload"]["sampled_at_ms"].as_u64().unwrap())
            .collect();
        assert_eq!(marked, [1_792_325_898_984, 1_792_325_900_856, 1_792_325_903_460], "chunk, first output, first writing beat");
    }

    #[test]
    #[serial]
    fn tailer_coalesced_prompt_progress_keeps_the_latest_report() {
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let shared = Arc::new(Mutex::new(Instant::now()));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "test-role".into(),
            "test-model".into(),
            Arc::clone(&shared),
            600,
        );
        let mut f = std::fs::File::create(&traj_path).unwrap();
        for l in [
            r#"{"type":"model.streaming.start","seq":3,"ts":1758700000000,"system_chars":4000,"prompt_chars":9000}"#,
            r#"{"type":"model.prompt.progress","seq":3,"ts":1758700008000,"processed":512,"total":2516}"#,
            r#"{"type":"model.prompt.progress","seq":3,"ts":1758700009000,"processed":1024,"total":2516}"#,
            r#"{"type":"model.prompt.progress","seq":3,"ts":1758700009500,"processed":2516,"total":2516}"#,
        ] {
            writeln!(f, "{l}").unwrap();
        }
        state.poll_and_emit();
        state.last_heartbeat_at = state.last_heartbeat_at.map(|t| t - HEARTBEAT_MIN_INTERVAL);
        writeln!(f, r#"{{"type":"model.partial","seq":3,"partial_index":1,"cumulative_chars":2,"generated_chars":2,"ts":1758700009700}}"#).unwrap();
        writeln!(f, r#"{{"type":"model.streaming.start","seq":4,"ts":1758700010000,"system_chars":4000,"prompt_chars":9100}}"#).unwrap();
        writeln!(f, r#"{{"type":"model.partial","seq":4,"partial_index":1,"cumulative_chars":2,"generated_chars":2,"ts":1758700010300}}"#).unwrap();
        writeln!(f, r#"{{"type":"model.prompt.progress","seq":4,"ts":1758700010400,"processed":100,"total":200}}"#).unwrap();
        writeln!(f, r#"{{"type":"model.streaming.start","seq":4,"ts":1758700011000,"system_chars":4000,"prompt_chars":9200}}"#).unwrap();
        writeln!(f, r#"{{"type":"model.partial","seq":4,"partial_index":1,"cumulative_chars":2,"generated_chars":2,"ts":1758700011300}}"#).unwrap();
        drop(f);
        state.poll_and_emit();
        writeln!(std::fs::OpenOptions::new().append(true).open(&traj_path).unwrap(), r#"{{"type":"model.prompt.progress","seq":4,"ts":1758700011400,"processed":150,"total":200}}"#).unwrap();
        state.poll_and_emit();
        state.last_heartbeat_at = state.last_heartbeat_at.map(|t| t - HEARTBEAT_MIN_INTERVAL);
        writeln!(std::fs::OpenOptions::new().append(true).open(&traj_path).unwrap(), r#"{{"type":"model.partial","seq":5,"partial_index":1,"cumulative_chars":2,"generated_chars":2,"ts":1758700012300}}"#).unwrap();
        state.poll_and_emit();

        let beats = heartbeats_in(&isolated.path().join("flows"));
        let progress: Vec<(u64, Option<u64>)> = beats
            .iter()
            .map(|b| (b["payload"]["turn_seq"].as_u64().unwrap(), b["payload"]["prompt_processed"].as_u64()))
            .collect();
        assert_eq!(
            progress,
            vec![(3, None), (3, Some(512)), (3, Some(2516)), (4, None), (4, None), (4, None), (4, None), (5, None)],
            "the held-back 2516 rides on the next beat of its turn; a new stream or turn starts clean"
        );
    }

    #[test]
    fn heartbeat_payload_of_a_progress_report_carries_the_fact() {
        let payload = match ev(serde_json::json!({"type": "model.prompt.progress", "seq": 2, "ts": 7u64, "processed": 3, "total": 4})) {
            darkmux_trajectory::TrajectoryEvent::PromptProgress(p) => heartbeat_payload(&Chunk::of_progress(&p)),
            other => panic!("{other:?}"),
        };
        let v = serde_json::to_value(payload).unwrap();
        assert_eq!((v["prompt_processed"].as_u64(), v["prompt_total"].as_u64(), v["turn_seq"].as_u64()), (Some(3), Some(4), Some(2)), "{v}");
        assert!(v.get("partial_index").is_none(), "no chunk was read: {v}");
    }

    /// (#1544) `DARKMUX_FLOWS_DIR` is process-global, so non-serial tests write here too: scope every read to
    /// the test's own session.
    fn drain_flow_records_for_session(
        dir: &std::path::Path,
        session: &darkmux_types::session_id::SessionId,
    ) -> Vec<serde_json::Value> {
        let wire = session.wire();
        drain_flow_records(dir)
            .into_iter()
            .filter(|v| v["session_id"] == wire.as_str())
            .collect()
    }

    fn drain_flow_records(dir: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .flat_map(|p| std::fs::read_to_string(&p).unwrap_or_default().into_bytes())
            .collect::<Vec<u8>>()
            .split(|&b| b == b'\n')
            .filter_map(|l| serde_json::from_slice::<serde_json::Value>(l).ok())
            .collect()
    }

    #[test]
    #[serial]
    fn bookend_guard_armed_emits_dispatch_error_on_drop() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        {
            let mut sink = |r: darkmux_flow::FlowRecord| {
                let _ = darkmux_flow::record(r);
            };
            let mut guard = DispatchBookendGuard::new(
                &mut sink,
                "coder".into(),
                crate::mission_test_session("pre-1.0-compat-sweep", "sess-orphan"), darkmux_types::execution_id::ExecutionId::mint(),
                "darkmux:qwen3.6".into(),
                Some("s694".into()),
                None,
            );
            guard.open(crate::dispatch::build_dispatch_record(
                darkmux_flow::Level::Info,
                "coder",
                &crate::mission_test_session("pre-1.0-compat-sweep", "sess-orphan"), &darkmux_types::execution_id::ExecutionId::mint(),
                Some("darkmux:qwen3.6"),
                Some("s694"),
                darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()),
            ));
            // Dropped here, at the end of scope, with no close or disarm.
        }

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let rec = drain_flow_records_for_session(tmp.path(), &crate::mission_test_session("pre-1.0-compat-sweep", "sess-orphan"))
            .into_iter()
            .find(|v| v["action"] == "dispatch.error")
            .expect("armed guard should emit a dispatch.error terminal on drop");
        assert_eq!(rec["session_id"], crate::mission_test_session("pre-1.0-compat-sweep", "sess-orphan").wire());
        assert_eq!(rec["mission_id"], "pre-1.0-compat-sweep");
        assert_eq!(rec["phase_id"], "s694");
        assert_eq!(rec["payload"]["result_class"], "error");
    }

    #[test]
    #[serial]
    fn bookend_guard_close_is_the_only_terminal() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        {
            let mut sink = |r: darkmux_flow::FlowRecord| {
                let _ = darkmux_flow::record(r);
            };
            let mut guard = DispatchBookendGuard::new(
                &mut sink,
                "coder".into(),
                crate::test_session("sess-clean"), darkmux_types::execution_id::ExecutionId::mint(),
                "darkmux:qwen3.6".into(),
                None,
                None,
            );
            guard.open(crate::dispatch::build_dispatch_record(
                darkmux_flow::Level::Info,
                "coder",
                &crate::test_session("sess-clean"), &darkmux_types::execution_id::ExecutionId::mint(),
                Some("darkmux:qwen3.6"),
                None,
                darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()),
            ));
            guard.close(crate::dispatch::build_dispatch_record(
                darkmux_flow::Level::Info,
                "coder",
                &crate::test_session("sess-clean"), &darkmux_types::execution_id::ExecutionId::mint(),
                Some("darkmux:qwen3.6"),
                None,
                darkmux_flow::Payload::DispatchComplete(DispatchEndPayload::new(0)),
            ));
        }

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let terminals: Vec<String> = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-clean"))
            .into_iter()
            .filter_map(|v| v["action"].as_str().map(str::to_string))
            .filter(|a| a == "dispatch.complete" || a == "dispatch.error")
            .collect();
        assert_eq!(terminals, vec!["dispatch.complete"], "close() is the one terminal; the Drop backstop adds none");
    }

    #[test]
    #[serial]
    fn bookend_guard_fires_on_panic_unwind() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        // Silence the expected panic backtrace so test output stays clean.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(|| {
            let mut sink = |r: darkmux_flow::FlowRecord| {
                let _ = darkmux_flow::record(r);
            };
            let mut guard = DispatchBookendGuard::new(
                &mut sink,
                "coder".into(),
                crate::mission_test_session("pre-1.0-compat-sweep", "sess-panic"), darkmux_types::execution_id::ExecutionId::mint(),
                "darkmux:qwen3.6".into(),
                None,
                None,
            );
            guard.open(crate::dispatch::build_dispatch_record(
                darkmux_flow::Level::Info,
                "coder",
                &crate::mission_test_session("pre-1.0-compat-sweep", "sess-panic"), &darkmux_types::execution_id::ExecutionId::mint(),
                Some("darkmux:qwen3.6"),
                None,
                darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()),
            ));
            panic!("simulated mid-dispatch panic");
        });
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the closure should have panicked");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let rec = drain_flow_records_for_session(tmp.path(), &crate::mission_test_session("pre-1.0-compat-sweep", "sess-panic"))
            .into_iter()
            .find(|v| v["action"] == "dispatch.error")
            .expect("guard should emit a dispatch.error terminal on panic unwind");
        assert_eq!(rec["session_id"], crate::mission_test_session("pre-1.0-compat-sweep", "sess-panic").wire());
        assert_eq!(rec["mission_id"], "pre-1.0-compat-sweep");
    }

    #[test]
    #[serial]
    fn checkpoint_continuations_count_as_one_turn() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-ckpt"),
            "pr-reviewer".into(),
            "darkmux:qwen3.8".into(),
        );

        for _ in 0..4 {
            state.handle_event(
                r#"{"type":"model.completed","seq":1,"finish_reason":"length","tool_calls":null,"usage":{"prompt_tokens":100,"completion_tokens":999}}"#,
            );
        }
        state.handle_event(
            r#"{"type":"model.completed","seq":2,"finish_reason":"stop","tool_calls":null,"usage":{"prompt_tokens":200,"completion_tokens":50}}"#,
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            if let Some(v) = prev_redis {
                std::env::set_var("DARKMUX_REDIS_URL", v);
            }
        }

        assert_eq!(
            state.summary.fold.turns(), 2,
            "four checkpoint continuations of one thought plus one real turn is \
             TWO turns, not five — counting API calls inflates every \
             operator-visible turn count for reasoning-heavy dispatches"
        );
    }

    #[test]
    #[serial]
    fn handle_event_cycle_emits_telemetry_record() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        // Scrubs DARKMUX_REDIS_URL so a stray shell value cannot block the sink's write on an unreachable peer.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-cycle"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.cycle.suspected","seq":9,"tool_name":"read","canonical_args":"{}","count":3,"window_size":10}"#,
        );

        // Restore the env before the assertions, so a failing one cannot leak it.
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        // Globbed, since the day-file helper is crate-private.
        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");

        let contents = std::fs::read_to_string(&day_file).unwrap();
        let telemetry = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["category"] == "telemetry")
            .expect("a telemetry record should have been emitted");

        assert_eq!(telemetry["category"], "telemetry");
        assert_eq!(telemetry["source"], "detector");
        assert_eq!(telemetry["action"], "telemetry.detector");
        assert_eq!(telemetry["handle"], "coder");
        assert_eq!(telemetry["payload"]["kind"], "cycle");
        assert_eq!(telemetry["payload"]["severity"], "warn");
        assert!(
            telemetry["payload"]["detail"]
                .as_str()
                .map(|s| !s.is_empty())
                .unwrap_or(false),
            "detail must be present and non-empty"
        );
    }

    #[test]
    #[serial]
    fn handle_event_model_completed_emits_per_turn_tokens_telemetry() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-tokens"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"model.completed","seq":5,"finish_reason":"tool_calls","usage":{"prompt_tokens":31000,"completion_tokens":1200}}"#,
        );
        state.handle_event(r#"{"type":"model.completed","seq":6,"finish_reason":"stop"}"#);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-tokens"));
        let tokens: Vec<&serde_json::Value> = records
            .iter()
            .filter(|v| v["category"] == "telemetry" && v["source"] == "tokens")
            .collect();
        assert_eq!(tokens.len(), 2, "one tokens record per call; got {tokens:?}");
        assert_eq!(tokens[1]["payload"]["token_source"], "absent");
        assert_eq!(tokens[1]["payload"]["turn_seq"], 6);
        assert!(tokens[1]["payload"].get("total_tokens").is_none(), "no fabricated count");
        let rec = tokens[0];
        assert_eq!(rec["action"], "telemetry.tokens");
        assert_eq!(rec["handle"], "coder");
        assert_eq!(rec["session_id"], &*crate::test_session("sess-tokens").wire());
        assert_eq!(rec["payload"]["turn_seq"], 5);
        assert_eq!(rec["payload"]["prompt_tokens"], 31000);
        assert_eq!(rec["payload"]["completion_tokens"], 1200);
        assert_eq!(rec["payload"]["total_tokens"], 32200);
        let turns = records.iter().filter(|v| v["action"] == "dispatch.turn").count();
        assert_eq!(turns, 2, "dispatch.turn unaffected by the telemetry emission");
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record()
    fn handle_event_model_completed_keeps_a_usage_count_beyond_u32_max_whole() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-sat"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        // `u32::MAX` is 4_294_967_295; these are each 5 over it.
        state.handle_event(
            r#"{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{"prompt_tokens":4294967300,"completion_tokens":4294967300,"reasoning_tokens":4294967300,"cached_tokens":4294967300}}"#,
        );
        let over = 4_294_967_300u64;
        assert_eq!(state.summary.fold.tokens.prompt, over, "never narrowed to 4");
        assert_eq!(state.summary.fold.tokens.completion, over);
        assert_eq!(state.summary.fold.tokens.reasoning, Some(over));
        assert_eq!(state.summary.fold.tokens.cached, Some(over));
        assert_eq!(state.summary.fold.tokens.total, 2 * over, "no provider total: prompt + completion");
    }

    #[test]
    #[serial]
    fn handle_event_stamps_step_id_and_running_counts_for_agentic_seat() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        // The coder seat's shared mission-run session, not `step-<id>`.
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("mission-run-m1-build-abc"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        )
        .with_step(Some("coder-1".into()));

        state.handle_event(
            r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","usage":{"prompt_tokens":100,"completion_tokens":20}}"#,
        );
        state.handle_event(r#"{"type":"tool.completed","tool_seq":1,"tool_name":"read","ok":true}"#);
        state.handle_event(r#"{"type":"tool.completed","tool_seq":2,"tool_name":"bash","ok":true}"#);
        state.handle_event(
            r#"{"type":"model.completed","seq":2,"finish_reason":"tool_calls","usage":{"prompt_tokens":150,"completion_tokens":30}}"#,
        );
        state.handle_event(r#"{"type":"tool.completed","tool_seq":3,"tool_name":"edit","ok":true}"#);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        // (#1664) Scoped to this session: an unscoped drain counted a sibling test's records.
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("mission-run-m1-build-abc"));

        let execution = state.execution.as_str();
        let of_the_execution: Vec<&serde_json::Value> = records.iter().filter(|r| r.get("action").is_some()).collect();
        assert!(of_the_execution.len() >= 7, "two turns, three tools, two usage records: {records:?}");
        for r in of_the_execution {
            assert_eq!(r["execution_id"], execution, "a record of the execution names it: {r}");
        }

        let turn_recs: Vec<&serde_json::Value> = records
            .iter()
            .filter(|v| v["action"] == "dispatch.turn")
            .collect();
        assert_eq!(turn_recs.len(), 2, "one dispatch.turn per model.completed");
        assert_eq!(turn_recs[0]["payload"]["turns_so_far"], 1);
        assert_eq!(turn_recs[1]["payload"]["turns_so_far"], 2);
        for r in &turn_recs {
            assert_eq!(r["payload"]["step_id"], "coder-1", "turn record must carry step_id");
        }

        let tool_recs: Vec<&serde_json::Value> = records
            .iter()
            .filter(|v| v["action"] == "dispatch.tool")
            .collect();
        assert_eq!(tool_recs.len(), 3, "one dispatch.tool per tool.completed");
        assert_eq!(tool_recs[0]["payload"]["tool_calls_so_far"], 1);
        assert_eq!(tool_recs[1]["payload"]["tool_calls_so_far"], 2);
        assert_eq!(tool_recs[2]["payload"]["tool_calls_so_far"], 3);
        for r in &tool_recs {
            assert_eq!(r["payload"]["step_id"], "coder-1", "tool record must carry step_id");
        }

        let tok_recs: Vec<&serde_json::Value> = records
            .iter()
            .filter(|v| v["category"] == "telemetry" && v["source"] == "tokens")
            .collect();
        assert_eq!(tok_recs.len(), 2, "one tokens record per usage-bearing turn");
        for r in &tok_recs {
            assert_eq!(r["payload"]["step_id"], "coder-1", "tokens record must carry step_id");
        }
    }

    #[test]
    fn turn_tool_paths_aligns_with_the_calls_and_is_absent_when_none_has_one() {
        let ev = serde_json::json!({ "calls_planned": true, "tool_calls": [
            { "id": "a", "name": "read", "arguments_chars": 40, "path": "/workspace/src/a.rs" },
            { "id": "b", "name": "bash", "arguments_chars": 12 },
            { "id": "c", "name": "write", "arguments_chars": 90, "path": "src/b.rs" },
            { "id": "e", "name": "read", "arguments_chars": 90, "path": "x".repeat(MAX_TRAJ_FIELD_BYTES + 1) },
        ]});
        assert_eq!(
            turn_tool_paths(&mc(ev.clone())).map(|v| serde_json::json!(v)),
            Some(serde_json::json!(["/workspace/src/a.rs", null, "src/b.rs", null]))
        );
        let none = serde_json::json!({ "calls_planned": true, "tool_calls": [{ "id": "b", "name": "bash", "arguments_chars": 12 }] });
        assert_eq!(turn_tool_paths(&mc(none.clone())), None);
        assert_eq!(turn_tool_paths(&mc(serde_json::json!({ "calls_planned": true, "tool_calls": [] }))), None);
        assert_eq!(turn_tool_paths(&mc(serde_json::json!({ "calls_planned": true, "tool_calls": null }))), None);
        assert_eq!(turn_tool_paths(&mc(serde_json::json!({}))), None);
    }

    #[test]
    fn turn_tool_names_aligns_with_the_calls_and_is_present_whenever_there_are_calls() {
        let ev = serde_json::json!({ "calls_planned": true, "tool_calls": [
            { "id": "a", "name": "write", "arguments_chars": 40, "path": "src/a.rs" },
            { "id": "b", "name": "read", "arguments_chars": 12, "path": "src/b.rs" },
            { "id": "d", "name": "x".repeat(MAX_TRAJ_FIELD_BYTES + 1), "arguments_chars": 1 },
        ]});
        assert_eq!(turn_tool_names(&mc(ev.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!(["write", "read", null])));
        let invented = serde_json::json!({ "calls_planned": true, "tool_calls": [{ "id": "a", "name": "rm_rf_everything", "arguments_chars": 2 }] });
        assert_eq!(turn_tool_names(&mc(invented.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!([null])));
        let bash = serde_json::json!({ "calls_planned": true, "tool_calls": [{ "id": "b", "name": "bash", "arguments_chars": 12 }] });
        assert_eq!(turn_tool_names(&mc(bash.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!(["bash"])));
        assert_eq!(turn_tool_names(&mc(serde_json::json!({ "calls_planned": true, "tool_calls": [] }))), None);
        assert_eq!(turn_tool_names(&mc(serde_json::json!({ "calls_planned": true, "tool_calls": null }))), None);
        assert_eq!(turn_tool_names(&mc(serde_json::json!({}))), None);
    }

    #[test]
    fn turn_lists_need_the_runtime_to_say_its_calls_were_planned() {
        let unplanned = serde_json::json!({ "tool_calls": [
            { "id": "a", "name": "read", "arguments_chars": 12, "path": "src/y.rs" },
        ]});
        assert_eq!(turn_tool_names(&mc(unplanned.clone())), None);
        assert_eq!(turn_tool_paths(&mc(unplanned.clone())), None);
        let mut planned = unplanned.clone();
        planned["calls_planned"] = serde_json::json!(true);
        assert_eq!(turn_tool_names(&mc(planned.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!(["read"])));
        assert_eq!(turn_tool_paths(&mc(planned.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!(["src/y.rs"])));
    }

    #[test]
    fn turn_lists_hold_only_the_calls_that_run() {
        let ev = serde_json::json!({ "calls_planned": true, "tool_calls": [
            { "id": "a", "name": "write", "arguments_chars": 40, "path": "src/x.rs", "runs": false },
            { "id": "b", "name": "read", "arguments_chars": 12, "path": "src/y.rs" },
            { "id": "c", "name": "frobnicate", "arguments_chars": 2, "runs": false },
            { "id": "d", "name": "edit", "arguments_chars": 30, "path": "src/z.rs", "runs": true },
        ]});
        assert_eq!(turn_tool_names(&mc(ev.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!(["read", "edit"])));
        assert_eq!(turn_tool_paths(&mc(ev.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!(["src/y.rs", "src/z.rs"])));
        let none_run = serde_json::json!({ "calls_planned": true, "tool_calls": [
            { "id": "a", "name": "write", "arguments_chars": 40, "path": "src/x.rs", "runs": false },
        ]});
        assert_eq!(turn_tool_names(&mc(none_run.clone())).map(|v| serde_json::json!(v)), Some(serde_json::json!([])), "no call runs: an empty list, not a missing one");
        assert_eq!(turn_tool_paths(&mc(none_run.clone())), None);
    }

    #[test]
    #[serial]
    fn handle_event_turn_record_carries_tool_paths() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-paths"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","calls_planned":true,"tool_calls":[{"id":"a","name":"read","arguments_chars":40,"path":"src/a.rs"},{"id":"b","name":"bash","arguments_chars":9}]}"#,
        );
        state.handle_event(
            r#"{"type":"model.completed","seq":2,"finish_reason":"tool_calls","calls_planned":true,"tool_calls":[{"id":"c","name":"bash","arguments_chars":9}]}"#,
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-paths"));
        let turns: Vec<_> = records.iter().filter(|v| v["action"] == "dispatch.turn").collect();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["payload"]["tool_paths"], serde_json::json!(["src/a.rs", null]));
        assert_eq!(turns[0]["payload"]["tool_names"], serde_json::json!(["read", "bash"]));
        assert_eq!(turns[0]["payload"]["tool_calls_count"], 2);
        assert!(turns[1]["payload"].get("tool_paths").is_none(), "no key when no call names a path: {:?}", turns[1]);
        assert_eq!(turns[1]["payload"]["tool_names"], serde_json::json!(["bash"]));
    }

    #[test]
    #[serial]
    fn handle_event_omits_step_id_when_not_a_graph_step() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-oneoff"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{"prompt_tokens":100,"completion_tokens":20}}"#,
        );
        state.handle_event(r#"{"type":"tool.completed","tool_seq":1,"tool_name":"read","ok":true}"#);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-oneoff"));
        let turn = records
            .iter()
            .find(|v| v["action"] == "dispatch.turn")
            .expect("a dispatch.turn record");
        assert!(
            turn["payload"].get("step_id").is_none(),
            "no step_id key when the dispatch isn't a graph step; got {turn:?}"
        );
        assert_eq!(turn["payload"]["turns_so_far"], 1);
    }

    #[test]
    #[serial]
    fn handle_event_context_emits_telemetry_record() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-context"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"dispatch.context","seq":3,"used":42000,"max":101000}"#,
        );

        // Restore the env before the assertions, so a failing one cannot leak it.
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");

        let contents = std::fs::read_to_string(&day_file).unwrap();
        // Scoped to this test's session: concurrent non-serial tests write telemetry to the same dir.
        let telemetry = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| {
                v["category"] == "telemetry"
                    && v["source"] == "context"
                    && v["session_id"] == crate::test_session("sess-context").wire()
            })
            .expect("a telemetry record should have been emitted");

        assert_eq!(telemetry["category"], "telemetry");
        assert_eq!(telemetry["source"], "context");
        assert_eq!(telemetry["action"], "telemetry.context");
        assert_eq!(telemetry["payload"]["used"], 42000);
        assert_eq!(telemetry["payload"]["max"], 101000);
    }

    #[test]
    #[serial]
    fn handle_event_compaction_emits_work_and_telemetry_records() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let traj_path = tmp.path().join("trajectory.jsonl");
        let mut state = TailerState::new_for_test(
            traj_path,
            crate::test_session("sess-compaction"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        state.handle_event(
            r#"{"type":"compaction","generation":1,"before_messages":30,"after_messages":6,"summary_chars":1500,"tokens_before":48000,"tokens_after":9000}"#,
        );

        // Restore the env before the assertions, so a failing one cannot leak it.
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        let day_file = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("trajectory.jsonl")
            })
            .expect("a flow day-file should have been written");

        let contents = std::fs::read_to_string(&day_file).unwrap();
        let records: Vec<serde_json::Value> = contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect();

        let work = records
            .iter()
            .find(|v| {
                v["action"] == "dispatch.compaction"
                    && v["session_id"] == crate::test_session("sess-compaction").wire()
            })
            .expect("the dispatch.compaction work record should still be emitted");
        assert_eq!(work["payload"]["generation"], 1);
        assert_eq!(work["payload"]["before_messages"], 30);
        assert_eq!(work["payload"]["after_messages"], 6);

        // Scoped to this test's session: concurrent non-serial tests write telemetry to the same dir.
        let telemetry = records
            .iter()
            .find(|v| {
                v["category"] == "telemetry"
                    && v["source"] == "compaction"
                    && v["session_id"] == crate::test_session("sess-compaction").wire()
            })
            .expect("a source=compaction telemetry record should have been emitted");
        assert_eq!(telemetry["action"], "telemetry.compaction");
        assert_eq!(telemetry["payload"]["from"], 48000);
        assert_eq!(telemetry["payload"]["to"], 9000);
    }


    fn palette(allow: &[&str], deny: &[&str]) -> crate::types::ToolPalette {
        crate::types::ToolPalette {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn allowed_tools_empty_palette_returns_none_so_runtime_uses_full_catalog() {
        let p = palette(&[], &[]);
        assert_eq!(compute_runtime_allowed_tools(&p), None);
    }

    #[test]
    fn allowed_tools_coder_palette_exposes_all_runtime_tools() {
        let p = palette(&["read", "edit", "write", "exec", "process"], &[]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        // `process` has no runtime equivalent and is dropped.
        let mut sorted = result.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["bash", "edit", "read", "search", "write"]);
    }

    #[test]
    fn allowed_tools_code_reviewer_palette_excludes_edit_and_write() {
        let p = palette(&["read", "exec", "update_plan"], &["edit", "write", "process"]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        let mut sorted = result.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["bash", "read", "search"]);
        assert!(!result.contains(&"edit".to_string()));
        assert!(!result.contains(&"write".to_string()));
    }

    #[test]
    fn allowed_tools_deny_overrides_allow() {
        let p = palette(&["edit"], &["edit"]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        assert!(result.is_empty(), "deny must win over allow; got {result:?}");
    }

    #[test]
    fn allowed_tools_unknown_role_vocab_silently_dropped() {
        let p = palette(&["fake-tool", "not-a-thing"], &[]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        assert!(result.is_empty(), "unknown role-vocab → empty; got {result:?}");
    }

    #[test]
    fn allowed_tools_role_read_expands_to_runtime_read_and_search() {
        let p = palette(&["read"], &[]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        let mut sorted = result.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["read", "search"]);
    }


    #[test]
    fn unknown_role_vocab_empty_palette_returns_empty() {
        let p = palette(&[], &[]);
        assert!(unknown_role_vocab_tokens(&p).is_empty());
    }

    #[test]
    fn unknown_role_vocab_all_known_tokens_returns_empty() {
        let p = palette(&["read", "edit", "write"], &["exec", "process", "update_plan"]);
        assert!(unknown_role_vocab_tokens(&p).is_empty());
    }

    #[test]
    fn unknown_role_vocab_typo_in_allow_is_surfaced() {
        let p = palette(&["read", "exce"], &[]);
        assert_eq!(unknown_role_vocab_tokens(&p), vec!["exce".to_string()]);
    }

    #[test]
    fn unknown_role_vocab_dedupes_and_sorts_across_allow_and_deny() {
        let p = palette(&["fake-tool", "exce"], &["fake-tool", "another-typo"]);
        let unknowns = unknown_role_vocab_tokens(&p);
        assert_eq!(
            unknowns,
            vec![
                "another-typo".to_string(),
                "exce".to_string(),
                "fake-tool".to_string(),
            ]
        );
    }

    #[test]
    fn unknown_role_vocab_future_token_is_flagged() {
        let p = palette(&["read", "vendor-specific-tool"], &[]);
        assert_eq!(
            unknown_role_vocab_tokens(&p),
            vec!["vendor-specific-tool".to_string()]
        );
    }

    #[test]
    fn unknown_role_vocab_does_not_flag_known_no_runtime_tokens() {
        let p = palette(&["process", "update_plan"], &[]);
        assert!(
            unknown_role_vocab_tokens(&p).is_empty(),
            "process and update_plan are known role-vocab; should NOT be flagged"
        );
    }

    #[test]
    fn known_role_vocab_csv_contains_all_known_tokens() {
        let csv = known_role_vocab_csv();
        for token in ["read", "edit", "write", "exec", "process", "update_plan"] {
            assert!(
                csv.contains(token),
                "known_role_vocab_csv missing `{token}`; got: {csv}"
            );
        }
    }

    #[test]
    fn allowed_tools_role_exec_maps_to_runtime_bash() {
        let p = palette(&["exec"], &[]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        assert_eq!(result, vec!["bash".to_string()]);
    }

    #[test]
    fn allowed_tools_deny_role_read_strips_both_read_and_search() {
        let p = palette(&["read"], &["read"]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        assert!(
            result.is_empty(),
            "denying role-vocab `read` must strip BOTH runtime `read` and `search`; got {result:?}"
        );
    }

    #[test]
    fn allowed_tools_deny_role_read_alongside_allowed_exec_leaves_only_bash() {
        let p = palette(&["read", "exec"], &["read"]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        assert_eq!(result, vec!["bash".to_string()]);
    }


    #[test]
    fn reasoning_text_under_the_bound_passes_through() {
        assert_eq!(cap_str("short", MAX_REASONING_TEXT_BYTES), "short");
    }

    #[test]
    fn reasoning_text_over_the_bound_is_cut_and_marked() {
        let oversize = "x".repeat(MAX_REASONING_TEXT_BYTES + 100);
        let out = cap_str(&oversize, MAX_REASONING_TEXT_BYTES);
        assert!(out.len() < oversize.len(), "must be shorter than input");
        assert!(out.contains("[truncated"), "must carry truncation marker");
        assert!(out.contains(&oversize.len().to_string()), "marker must include original byte count");
    }

    #[test]
    fn reasoning_text_is_cut_on_a_utf8_boundary() {
        // The byte past the cap is mid-codepoint (a 4-byte emoji starts one byte before it).
        let mut s = "a".repeat(MAX_REASONING_TEXT_BYTES - 1);
        s.push('🦀');
        s.push_str(&"b".repeat(50));
        let out = cap_str(&s, MAX_REASONING_TEXT_BYTES);
        assert!(out.starts_with(&"a".repeat(MAX_REASONING_TEXT_BYTES - 1)));
        assert!(!out.contains('🦀'), "a split codepoint is dropped whole");
        assert!(out.contains("[truncated"));
    }

    #[test]
    fn the_verdict_at_the_tail_survives_result_truncation() {
        let verdict = "Tests: 2 failed, 86 passed, 88 total";
        let body = format!(
            "exit: 1\n--- stdout ---\n{}\n{verdict}\n",
            "PASS test/noise.test.js\n".repeat(4000)
        );
        assert!(body.len() > 4096, "fixture must actually exceed the cap");

        let out = cap_result_middle(&body, 4096);
        assert!(
            out.contains(verdict),
            "the verdict at the TAIL must survive — that is the point of eliding the middle"
        );
        assert!(out.contains("exit: 1"), "the head must survive too");
        assert!(
            out.contains("middle elided"),
            "the cut must announce itself in-band, never silently"
        );
        assert!(
            out.contains(&format!("{} chars", body.chars().count())),
            "the marker must carry the TRUE original size"
        );

        // The behavior this replaces would have lost the verdict, so this test cannot pass for the wrong reason.
        assert!(
            !cap_str(&body, 4096).contains(verdict),
            "guard: if head-only truncation kept the verdict, this test proves nothing"
        );
    }

    #[test]
    fn a_result_under_the_cap_is_returned_untouched() {
        let small = "exit: 0\n--- stdout ---\nok\n";
        assert_eq!(cap_result_middle(small, 4096), small);
    }

    #[test]
    fn result_elision_never_splits_a_codepoint() {
        // Caps small enough to reach the degenerate path where head and tail would overlap.
        let s = "héllo wörld ".repeat(500);
        for cap in [32usize, 64, 128, 512, 4096] {
            let out = cap_result_middle(&s, cap);
            let v = serde_json::Value::String(out);
            assert!(
                serde_json::to_string(&v).is_ok(),
                "cap {cap} produced text that will not serialize"
            );
        }
    }

    #[test]
    fn cap_str_bounds_short_fields() {
        let huge = "z".repeat(MAX_TRAJ_FIELD_BYTES + 5000);
        let s = cap_str(&huge, MAX_TRAJ_FIELD_BYTES);
        assert!(s.len() <= MAX_TRAJ_FIELD_BYTES + 100, "bounded near the cap (+marker)");
        assert!(s.contains("[truncated"), "carries the marker");
        assert!(s.contains(&huge.len().to_string()), "marker names the original size");
        assert_eq!(cap_str("read", MAX_TRAJ_FIELD_BYTES), "read");
    }

    #[test]
    fn detector_detail_is_bounded_against_oversize_tool_name() {
        let huge = "t".repeat(100_000);
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": huge,
            "count": 3,
            "window_size": 10,
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone()))
            .expect("cycle event yields a payload")).unwrap();
        let detail = payload["detail"].as_str().expect("detail string");
        assert!(detail.len() <= MAX_TRAJ_FIELD_BYTES + 100, "detail bounded near the cap");
        assert!(detail.contains("[truncated"), "carries the marker");
        assert_eq!(payload["kind"], "cycle");
        assert_eq!(payload["severity"], "warn");
    }


    #[test]
    fn detector_telemetry_payload_stamps_area_files_for_file_cycle() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "seq": 9,
            "tool_name": "edit",
            "canonical_args": r#"{"path":"src/lib.rs"}"#,
            "count": 3,
            "window_size": 10,
        });
        let payload =serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone())).expect("maps cycle")).unwrap();
        assert_eq!(
            payload["area"]["files"],
            serde_json::json!(["src/lib.rs"]),
            "a file-bearing cycle keys the caution to the edited path"
        );
    }

    #[test]
    fn detector_telemetry_payload_omits_area_for_fileless_cycle() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": "bash",
            "canonical_args": r#"{"command":"ls -la"}"#,
            "count": 3,
            "window_size": 10,
        });
        let payload =
            detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone())).expect("maps cycle");
        assert!(payload.area.is_none(), "bash cycle has no file area");
    }

    #[test]
    fn detector_telemetry_payload_omits_area_for_search_cycle_directory_path() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": "search",
            "canonical_args": r#"{"pattern":"TODO","path":"src/"}"#,
            "count": 3,
            "window_size": 10,
        });
        let payload =
            detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone())).expect("maps cycle");
        assert!(
            payload.area.is_none(),
            "search's path is a directory, not a file — must not be stamped as area.files"
        );
    }

    #[test]
    fn detector_telemetry_payload_omits_area_on_malformed_canonical_args() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": "edit",
            "canonical_args": "not json{{",
            "count": 3,
            "window_size": 10,
        });
        let payload = serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone()))
            .expect("maps cycle even with bad args")).unwrap();
        assert!(payload.get("area").is_none());
        assert_eq!(payload["kind"], "cycle");
    }

    #[test]
    fn detector_telemetry_payload_omits_area_when_canonical_args_absent() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": "read",
            "count": 3,
            "window_size": 10,
        });
        let payload =
            detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone())).expect("maps cycle");
        assert!(payload.area.is_none());
    }

    #[test]
    fn detector_telemetry_payload_omits_area_for_turn_level_detector() {
        let event = serde_json::json!({
            "type": "dispatch.reasoning_loop.suspected",
            "count": 4,
            "window_size": 6,
        });
        let payload = detector_telemetry_payload(&ev_as("dispatch.reasoning_loop.suspected", event.clone()))
            .expect("maps reasoning-loop");
        assert!(payload.area.is_none());
    }

    #[test]
    fn detector_area_path_is_bounded() {
        let huge = "p".repeat(100_000);
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": "edit",
            "canonical_args": serde_json::json!({ "path": huge }).to_string(),
            "count": 3,
            "window_size": 10,
        });
        let payload =serde_json::to_value(detector_telemetry_payload(&ev_as("dispatch.cycle.suspected", event.clone())).expect("maps cycle")).unwrap();
        let file = payload["area"]["files"][0].as_str().expect("file string");
        assert!(file.len() <= MAX_TRAJ_FIELD_BYTES + 100, "path bounded near the cap");
        assert!(file.contains("[truncated"), "carries the marker");
    }

    #[test]
    fn detector_area_forwards_code_hash() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": "edit",
            "canonical_args": r#"{"path":"src/a.rs"}"#,
            "code_hash": "deadbeef",
            "count": 3,
            "window_size": 10,
        });
        let area = area_of("dispatch.cycle.suspected", event.clone()).expect("has area");
        assert_eq!(area["files"][0], "src/a.rs");
        assert_eq!(area["code_hash"], "deadbeef");
    }

    #[test]
    fn detector_area_omits_code_hash_when_absent() {
        let event = serde_json::json!({
            "type": "dispatch.cycle.suspected",
            "tool_name": "read",
            "canonical_args": r#"{"path":"src/a.rs"}"#,
            "count": 3,
            "window_size": 10,
        });
        let area = area_of("dispatch.cycle.suspected", event.clone()).expect("has area");
        assert_eq!(area["files"][0], "src/a.rs");
        assert!(area.get("code_hash").is_none(), "no code_hash key when uncaptured");
    }

    #[test]
    fn detector_area_maps_tool_repeated_failure() {
        let edit_fail = serde_json::json!({
            "type": "dispatch.tool.repeated_failure",
            "tool_name": "edit",
            "canonical_args": r#"{"path":"src/b.rs"}"#,
            "code_hash": "cafe",
            "failure_count": 3,
        });
        let area = area_of("dispatch.tool.repeated_failure", edit_fail.clone()).expect("file area");
        assert_eq!(area["files"][0], "src/b.rs");
        assert_eq!(area["code_hash"], "cafe");

        let bash_fail = serde_json::json!({
            "type": "dispatch.tool.repeated_failure",
            "tool_name": "bash",
            "canonical_args": r#"{"command":"ls"}"#,
            "failure_count": 3,
        });
        assert!(
            area_of("dispatch.tool.repeated_failure", bash_fail.clone()).is_none(),
            "a bash failure is engagement-level, not file-scoped"
        );
    }

    #[test]
    fn extract_tool_target_path_pulls_path_and_degrades() {
        assert_eq!(
            extract_tool_target_path(r#"{"path":"a/b.rs","offset":1}"#).as_deref(),
            Some("a/b.rs")
        );
        assert!(extract_tool_target_path(r#"{"command":"ls"}"#).is_none());
        assert!(extract_tool_target_path(r#"{"path":42}"#).is_none());
        assert!(extract_tool_target_path("not json").is_none());
    }


    fn fixture_state(trajectory_path: PathBuf) -> TailerState {
        TailerState::new_for_test(
            trajectory_path,
            crate::test_session("test-session"),
            "test-role".into(),
            "test-model".into(),
        )
    }

    #[test]
    fn tailer_state_with_phase_stamps_the_phase() {
        let tmp = TempDir::new().unwrap();
        let bare = fixture_state(tmp.path().join("t.jsonl"));
        assert!(bare.phase_id.is_none());
        let stamped = fixture_state(tmp.path().join("t.jsonl")).with_phase(Some("s694-profiles-schema".into()));
        assert_eq!(stamped.phase_id.as_deref(), Some("s694-profiles-schema"));
    }

    #[test]
    fn tailer_state_handles_missing_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("never-written.jsonl");
        let mut state = fixture_state(path);
        state.poll_and_emit(); // no panic; no events
        assert_eq!(state.offset, 0);
        assert!(state.pending.is_empty());
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record() via poll_and_emit(); found by a direct sweep beyond the issue's own named seven
    fn tailer_state_carries_partial_line_across_polls() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        {
            let mut f = std::fs::File::create(&path).unwrap();
            write!(f, "{{\"type\":\"model.compl").unwrap();
        }
        state.poll_and_emit();
        assert_eq!(state.summary.fold.turns(), 0, "no complete line yet");
        assert!(!state.pending.is_empty(), "partial line carried");

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "eted\",\"seq\":1,\"finish_reason\":\"stop\"}}").unwrap();
        }
        state.poll_and_emit();
        assert_eq!(state.summary.fold.turns(), 1, "complete line dispatched after second poll");
        assert!(state.pending.is_empty(), "pending drained after newline");
    }

    #[test]
    fn drain_complete_lines_preserves_multibyte_across_extends() {
        let mut pending: Vec<u8> = Vec::new();

        // First chunk: the prefix and the first 2 bytes of the crab emoji.
        pending.extend_from_slice(b"{\"reasoning_text\":\"");
        pending.extend_from_slice(b"\xF0\x9F");
        let lines = drain_complete_lines_from_bytes(&mut pending);
        assert!(lines.is_empty(), "no newline yet — nothing drained");

        // Second chunk: the emoji's last 2 bytes, the close and the newline.
        pending.extend_from_slice(b"\xA6\x80 reactor\"}\n");
        let lines = drain_complete_lines_from_bytes(&mut pending);
        assert_eq!(lines.len(), 1, "complete line drained");
        assert!(
            lines[0].contains("🦀 reactor"),
            "multi-byte char must round-trip intact; got: {}",
            lines[0]
        );
        assert!(
            !lines[0].contains('\u{FFFD}'),
            "no replacement chars should appear; got: {}",
            lines[0]
        );
        assert!(pending.is_empty(), "pending drained after newline");
    }

    #[test]
    fn drain_complete_lines_handles_multiple_lines_per_call() {
        let mut pending: Vec<u8> = b"line one\nline two\npartial".to_vec();
        let lines = drain_complete_lines_from_bytes(&mut pending);
        assert_eq!(lines, vec!["line one".to_string(), "line two".to_string()]);
        assert_eq!(pending, b"partial");
    }

    #[test]
    fn drain_complete_lines_skips_empty_lines() {
        let mut pending: Vec<u8> = b"alpha\n\nbeta\n".to_vec();
        let lines = drain_complete_lines_from_bytes(&mut pending);
        assert_eq!(lines, vec!["alpha".to_string(), "beta".to_string()]);
        assert!(pending.is_empty());
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record() via poll_and_emit(); found by a direct sweep beyond the issue's own named seven
    fn tailer_state_dispatches_event_after_multibyte_split() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(b"{\"type\":\"model.completed\",\"seq\":1,\"finish_reason\":\"stop\"}\n")
                .unwrap();
            f.write_all(b"{\"type\":\"model.reasoning\",\"reasoning_text\":\"")
                .unwrap();
            f.write_all(b"\xF0\x9F").unwrap();
        }
        state.poll_and_emit();
        assert_eq!(state.summary.fold.turns(), 1, "first line dispatched");

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"\xA6\x80 reactor\"}\n").unwrap();
        }
        state.poll_and_emit();
        assert!(
            state.pending.is_empty(),
            "all lines drained after second poll; got pending={:?}",
            state.pending
        );
    }

    #[test]
    fn tailer_state_resets_on_truncation() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        std::fs::write(&path, b"some-bytes\n").unwrap();
        state.poll_and_emit();
        let offset_before = state.offset;
        assert!(offset_before > 0);

        std::fs::write(&path, b"").unwrap();
        state.poll_and_emit();
        assert_eq!(state.offset, 0);
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record() via poll_and_emit(); found by a direct sweep beyond the issue's own named seven
    fn tailer_skips_malformed_lines() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        let lines = "not json\n\
            {\"type\":\"tool.completed\",\"tool_seq\":1,\"tool_name\":\"bash\"}\n";
        std::fs::write(&path, lines).unwrap();
        state.poll_and_emit();
        assert_eq!(state.summary.fold.tool_calls(), 1, "later valid event still processed");
    }


    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record() via poll_and_emit(); found by a direct sweep beyond the issue's own named seven
    fn heartbeat_first_partial_emits() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        let line = r#"{"type":"model.partial","seq":1,"partial_index":0,"cumulative_chars":10}"#;
        std::fs::write(&path, format!("{line}\n")).unwrap();
        state.poll_and_emit();
        assert_eq!(state.summary.heartbeats, 1);
        assert!(state.last_heartbeat_at.is_some());
    }

    #[test]
    #[serial] // (#1882) reaches emit() -> darkmux_flow::record() via poll_and_emit(); found by a direct sweep beyond the issue's own named seven
    fn heartbeat_rate_limits_consecutive_partials() {
        // (#2718) Pins every darkmux write destination for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("trajectory.jsonl");
        let mut state = fixture_state(path.clone());

        let lines = "\
            {\"type\":\"model.partial\",\"seq\":1,\"partial_index\":0,\"cumulative_chars\":10}\n\
            {\"type\":\"model.partial\",\"seq\":1,\"partial_index\":1,\"cumulative_chars\":20}\n";
        std::fs::write(&path, lines).unwrap();
        state.poll_and_emit();
        assert_eq!(state.summary.heartbeats, 1, "second partial within window must be coalesced");
    }





    #[test]
    fn utility_residency_pm_uses_the_compaction_window_as_n_ctx() {
        let pm = super::utility_residency_pm("util-4b", 68_000);
        assert_eq!(pm.id, "util-4b");
        assert_eq!(pm.n_ctx, Some(68_000));
    }

    #[test]
    fn utility_residency_pm_namespaces_like_the_dispatch_model() {
        let pm = super::utility_residency_pm("util-4b", 68_000);
        assert_eq!(darkmux_profiles::ownership::namespaced_identifier(&pm), "darkmux:util-4b");
    }

    #[test]
    fn ensure_utility_resident_warns_and_does_not_abort_on_load_failure() {
        let warning = super::ensure_utility_resident(Some("util-4b"), Some(68_000), |_pm| {
            anyhow::bail!("insufficient RAM")
        }).unwrap()
        .expect("a failed load must produce a warning");
        assert!(warning.contains("util-4b"), "{warning}");
        assert!(warning.contains("68000"), "{warning}");
        assert!(warning.contains("WARNING"), "{warning}");
        assert!(
            warning.contains("darkmux:util-4b"),
            "the warning must name the identifier compaction will actually address: {warning}"
        );
        assert!(
            warning.contains("compaction will fail and end the run"),
            "the warning must state the real post-#2536 consequence: {warning}"
        );
        assert!(
            !warning.contains("JIT-load") && !warning.contains("truncate"),
            "the pre-#2536 JIT-load/truncation claim is now false — an identifier is not a \
             model key, so nothing JIT-loads: {warning}"
        );
    }

    #[test]
    fn a_compactor_load_refused_for_memory_fails_the_dispatch_with_its_code() {
        use darkmux_types::client_code::ClientCode;
        for code in [ClientCode::Busy, ClientCode::MemoryInUse, ClientCode::WontFit] {
            let mut compaction = crate::dispatch::CompactionDispatchArgs {
                compactor_model: Some("util-4b".to_string()),
                ..Default::default()
            };
            let refused = super::apply_compactor_setup(&mut compaction, "util-4b", Some(64_000), false, |_pm, _src| {
                Err(anyhow::Error::new(crate::engine_dispatch::refuse(code, "short of memory")).context("darkmux: loading `darkmux:util-4b` was refused"))
            });
            let err = refused.expect_err("a refusal fails the dispatch");
            assert_eq!(crate::engine_dispatch::refusal_code(&err), Some(code.as_str()), "{err:#}");
            assert!(format!("{err:#}").contains("util-4b"), "{err:#}");
        }
        let mut compaction = crate::dispatch::CompactionDispatchArgs { compactor_model: Some("util-4b".to_string()), ..Default::default() };
        let warning = super::apply_compactor_setup(&mut compaction, "util-4b", Some(64_000), false, |_pm, _src| anyhow::bail!("lms load failed"))
            .expect("a plain load failure does not fail the dispatch");
        assert!(warning.is_some_and(|w| w.contains("WARNING")), "it warns, as before");
    }

    #[test]
    fn a_launch_refused_for_memory_ends_with_the_refusal_code() {
        let refused = anyhow::Error::new(crate::engine_dispatch::refuse(darkmux_types::client_code::ClientCode::MemoryInUse, "short")).context("compactor");
        match super::refused_launch_terminal(&refused, 5, None, None) {
            Some(darkmux_flow::Payload::DispatchError(p)) => assert_eq!(p.code.as_deref(), Some("memory_in_use")),
            other => panic!("{other:?}"),
        }
        assert!(super::refused_launch_terminal(&anyhow::anyhow!("docker run failed"), 5, None, None).is_none());
    }

    #[test]
    fn ensure_utility_resident_silent_on_success_or_unconfigured() {
        let loaded: std::sync::Mutex<Vec<(String, Option<u32>)>> = std::sync::Mutex::new(Vec::new());
        let result = super::ensure_utility_resident(Some("util-4b"), Some(68_000), |pm| {
            loaded.lock().unwrap().push((pm.id.clone(), pm.n_ctx));
            Ok(())
        }).unwrap();
        assert!(result.is_none());
        assert_eq!(*loaded.lock().unwrap(), vec![("util-4b".to_string(), Some(68_000))]);

        assert!(super::ensure_utility_resident(None, Some(68_000), |_| Ok(())).unwrap().is_none());
        assert!(super::ensure_utility_resident(Some("util-4b"), None, |_| Ok(())).unwrap().is_none());
    }


    #[test]
    fn compactor_wire_model_id_namespaces_a_bare_key() {
        assert_eq!(super::compactor_wire_model_id("qwen3-4b-instruct-2507"), "darkmux:qwen3-4b-instruct-2507");
    }

    #[test]
    fn compactor_wire_model_id_is_idempotent_over_an_already_namespaced_key() {
        assert_eq!(
            super::compactor_wire_model_id("darkmux:qwen3-4b-instruct-2507"),
            super::compactor_wire_model_id("qwen3-4b-instruct-2507"),
            "both spellings of internal.utility must converge on one wire id"
        );
        assert_eq!(
            super::compactor_wire_model_id("darkmux:qwen3-4b-instruct-2507"),
            "darkmux:qwen3-4b-instruct-2507"
        );
    }

    // (#2536) Known gap: deleting the whole `apply_compactor_residency` call still compiles and stays green.

    #[test]
    fn apply_compactor_residency_writes_the_namespaced_id_onto_the_compaction_args() {
        let ensured: std::sync::Mutex<Vec<(String, Option<u32>)>> = std::sync::Mutex::new(Vec::new());
        let mut compaction = crate::dispatch::CompactionDispatchArgs {
            compactor_model: Some("util-4b".to_string()),
            context_window: Some(120_000),
            ..Default::default()
        };
        let warning = super::apply_compactor_residency(&mut compaction, "util-4b", 68_000, |pm| {
            ensured.lock().unwrap().push((pm.id.clone(), pm.n_ctx));
            Ok(())
        }).unwrap();
        assert!(warning.is_none(), "a successful load must not warn: {warning:?}");
        assert_eq!(
            ensured.lock().unwrap().as_slice(),
            &[("util-4b".to_string(), Some(68_000))],
            "the residency load must still run, at the resolved COMPACTOR window (#1616), \
             for the configured compactor"
        );
        assert_eq!(
            compaction.compactor_model.as_deref(),
            Some("darkmux:util-4b"),
            "this field becomes the container's --compactor-model flag and then the \
             compactor's own chat-completions `model` — it must be darkmux's own \
             namespaced identifier, not the bare key (#2536)"
        );
        assert_eq!(
            compaction.context_window,
            Some(120_000),
            "the PRIMARY model's window (the compaction TRIGGER input) must not be \
             overwritten by the compactor's LOAD window (#1616)"
        );
    }

    #[test]
    fn apply_compactor_setup_refuses_compaction_when_no_window_resolves() {
        let mut compaction = crate::dispatch::CompactionDispatchArgs {
            compactor_model: Some("util-4b".to_string()),
            context_window: None,
            ..Default::default()
        };
        let warning = super::apply_compactor_setup(
            &mut compaction,
            "util-4b",
            None,
            false,
            |_pm, _src| Ok(()),
        ).unwrap();
        assert!(warning.is_some(), "must warn on refusal when neither window is set");
        assert!(warning.as_ref().unwrap().contains("refusing compaction"));
        assert_eq!(
            compaction.compactor_model, None,
            "compactor_model must be cleared to refuse compaction and avoid posting a bare key (#3074)"
        );
        assert_eq!(
            compaction.compactor_context_window, None,
            "compactor_context_window must stay None"
        );
        let mut args = Vec::new();
        super::apply_compaction_flags(&mut args, &compaction);
        assert!(
            !args.iter().any(|a| a == "--compactor-model"),
            "argv must not post a bare compactor key when window was unresolved"
        );
    }

    #[test]
    fn apply_compactor_setup_loads_and_namespaces_when_compactor_n_ctx_set() {
        let mut compaction = crate::dispatch::CompactionDispatchArgs {
            compactor_model: Some("util-4b".to_string()),
            context_window: None,
            ..Default::default()
        };
        let warning = super::apply_compactor_setup(
            &mut compaction,
            "util-4b",
            Some(64_000),
            false,
            |_pm, _src| Ok(()),
        ).unwrap();
        assert!(warning.is_none());
        assert_eq!(
            compaction.compactor_model.as_deref(),
            Some("darkmux:util-4b")
        );
    }

    #[test]
    fn apply_compactor_residency_puts_the_namespaced_id_on_the_container_argv() {
        let mut compaction = crate::dispatch::CompactionDispatchArgs {
            compactor_model: Some("util-4b".to_string()),
            context_window: Some(120_000),
            ..Default::default()
        };
        let warning =
            super::apply_compactor_residency(&mut compaction, "util-4b", 68_000, |_pm| Ok(())).unwrap();
        assert!(warning.is_none());

        let config = DockerRunConfig {
            host_identity: None,
            output_schema: None,
            container_name: "darkmux-dispatch-compactor-wire".to_string(),
            workspace: PathBuf::from("/tmp/ws"),
            host_out: PathBuf::from("/tmp/out"),
            mod_attachment_mounts: Vec::new(),
            inject: false,
            runtime_binary: None,
            runtime_leading_args: Vec::new(),
            image: "darkmux-runtime:latest".to_string(),
            role_id: "test-role".to_string(),
            execution: darkmux_types::execution_id::ExecutionId::parse("exec-test").unwrap(),
            model: "primary-model".to_string(),
            system_prompt: "Basic role.".to_string(),
            message: "Hello world".to_string(),
            json: false,
            allowed_tools: None,
            compaction,
            feedback_templates: serde_json::Value::Null,
            cache_dir: Some(PathBuf::from("/tmp/cache")),
            feedback_injection: false,
            turn_delay_ms: 0,
            detection_policy: darkmux_types::config::DetectionPolicy::Conclude,
            inactivity_timeout_seconds: 600,
            inactivity_timeout_seconds_source: crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::BuiltIn,
            ),
            max_pause_ms_env: None,
            remote_chat_url: None,
            remote_needs_auth: false,
            compactor_needs_auth: false,
            dialect: None,
            assistant_prefill: None,
            base_url_override: None,
            workspace_read_only: false,
            workdir_git_read_only: None,
            resume_checkpoint: false,
            container_host_access: darkmux_platform::ContainerHostAccess::Builtin,
            container_user: darkmux_platform::ContainerUser::Image,
            toolchain: Default::default(),
        };
        let argv = build_docker_run_argv(&config);
        let flag = argv
            .iter()
            .position(|a| a == "--compactor-model")
            .expect("the compactor flag must be on the argv");
        assert_eq!(
            argv[flag + 1],
            "darkmux:util-4b",
            "the container is spawned addressing the bare key, not darkmux's own \
             instance (#2536): {argv:?}"
        );
    }

    #[test]
    fn apply_compactor_residency_agrees_across_both_utility_binding_spellings() {
        let mut bare = crate::dispatch::CompactionDispatchArgs {
            compactor_model: Some("util-4b".to_string()),
            ..Default::default()
        };
        super::apply_compactor_residency(&mut bare, "util-4b", 68_000, |_| Ok(())).unwrap();
        let mut namespaced = crate::dispatch::CompactionDispatchArgs {
            compactor_model: Some("darkmux:util-4b".to_string()),
            ..Default::default()
        };
        super::apply_compactor_residency(&mut namespaced, "darkmux:util-4b", 68_000, |_| Ok(())).unwrap();
        assert_eq!(
            bare.compactor_model, namespaced.compactor_model,
            "#1615: both spellings of internal.utility must dispatch identically"
        );
        assert_eq!(bare.compactor_model.as_deref(), Some("darkmux:util-4b"));
    }

    #[test]
    fn apply_compactor_residency_stays_namespaced_on_a_load_failure() {
        let mut compaction = crate::dispatch::CompactionDispatchArgs {
            compactor_model: Some("util-4b".to_string()),
            ..Default::default()
        };
        let warning = super::apply_compactor_residency(&mut compaction, "util-4b", 68_000, |_pm| {
            anyhow::bail!("insufficient RAM")
        }).unwrap();
        assert!(warning.is_some(), "a load failure must still warn");
        assert_eq!(
            compaction.compactor_model.as_deref(),
            Some("darkmux:util-4b"),
            "the load was attempted under the namespaced identifier even though it failed"
        );
    }

    // (#2536, #2537) They agree without an `identifier` opt-out and diverge with one, since the compactor's load
    // never honors one: whoever collapses them must pick a side.
    #[test]
    fn wire_model_id_computations_agree_without_an_identifier_opt_out_and_diverge_with_one() {
        use darkmux_types::{Profile, ProfileModel};
        let bare_key = "qwen3-4b-instruct-2507";
        let profile_of = |identifier: Option<&str>| Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: bare_key.into(),
                n_ctx: Some(120_000),
                capabilities: Default::default(),
                identifier: identifier.map(str::to_string),
            }],
            runtime: None,
            use_when: None,
        };

        assert_eq!(
            super::managed_wire_model(&profile_of(None).models[0]),
            super::compactor_wire_model_id(bare_key),
            "with no opt-out, the main dispatch model and the compactor must dispatch \
             against the identical namespaced identifier for the same bare model key \
             (#2536/#2537)"
        );

        assert_eq!(
            super::managed_wire_model(&profile_of(Some("my-own-alias")).models[0]),
            "my-own-alias",
            "the main path honors an explicit profile `identifier` (#2240)"
        );
        assert_eq!(
            super::compactor_wire_model_id(bare_key),
            "darkmux:qwen3-4b-instruct-2507",
            "the compactor path cannot honor one — `utility_residency_pm` builds its \
             ProfileModel with `identifier: None`, so the LOAD never honors one either, \
             and the wire mirrors the load exactly (#2536)"
        );
    }


    #[test]
    fn map_load_result_ok_is_ok() {
        assert!(super::map_load_result(Ok(Default::default()), "m", 4096).is_ok());
    }

    #[test]
    fn map_load_result_insufficient_resources_is_operator_actionable() {
        use darkmux_gestalt::HostError;
        let err = super::map_load_result(
            Err(HostError::InsufficientResources {
                detail: "out of memory while allocating KV cache".into(),
            }),
            "qwen3-35b",
            65536,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("insufficient RAM"), "{err}");
        assert!(err.contains("qwen3-35b"), "{err}");
        assert!(err.contains("65536"), "{err}");
        assert!(err.contains("machine eject") || err.contains("lower the profile"), "{err}");
        assert!(err.contains("out of memory while allocating KV cache"), "{err}");
    }

    #[test]
    fn map_load_result_timeout_names_phase_and_the_knob() {
        use darkmux_gestalt::HostError;
        let err = super::map_load_result(
            Err(HostError::Timeout { phase: "load", waited: std::time::Duration::from_secs(600) }),
            "m",
            4096,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("did not finish"), "{err}");
        assert!(err.contains("DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS"), "{err}");
    }

    #[test]
    fn map_load_result_unknown_model_points_at_lms_ls() {
        use darkmux_gestalt::HostError;
        let err = super::map_load_result(
            Err(HostError::UnknownModel { model_key: "ghost".into() }),
            "ghost",
            4096,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ghost"), "{err}");
        assert!(err.contains("lms ls"), "{err}");
    }

    #[cfg(unix)]
    fn load_with_fake_lms(arms: &str, n_ctx: u32) -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let bin = tmp.path().join("lms");
        std::fs::write(&bin, format!("#!/bin/sh\ncase \"$1\" in\n{arms}\nesac\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A fresh executable's first exec can be slow on macOS: pay it here, not inside the load's deadline.
        assert!(std::process::Command::new(&bin).status().unwrap().success());
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: #[serial] on every caller; restored below.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
        let out = super::load_at_ctx_bounded("m", "darkmux:m", n_ctx);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        out
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn a_load_that_lands_below_the_asked_context_is_an_error() {
        let err = load_with_fake_lms(
            r#"  load) exit 0 ;;
  ps) echo '[{"identifier":"darkmux:m","modelKey":"m","contextLength":4096}]' ;;
  ls) echo '[{"modelKey":"m","type":"llm","maxContextLength":131072}]' ;;"#,
            32768,
        )
        .expect_err("LM Studio holds it at 4096, not the 32768 asked");
        let err = format!("{err:#}");
        for part in ["darkmux:m", "4096", "32768", "n_ctx"] {
            assert!(err.contains(part), "names {part}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn a_load_that_lands_at_or_above_the_asked_context_is_ok() {
        for resolved in [32768, 40960] {
            load_with_fake_lms(
                &format!(
                    r#"  load) exit 0 ;;
  ps) echo '[{{"identifier":"darkmux:m","modelKey":"m","contextLength":{resolved}}}]' ;;"#
                ),
                32768,
            )
            .unwrap_or_else(|e| panic!("resolved {resolved}: {e:#}"));
        }
    }


#[test]
fn a_foreign_resident_is_never_a_reload_target() {
    assert!(
        !super::is_reloadable_target("qwen3-4b", "qwen3-4b", "qwen3-4b", None),
        "a bare identifier is USER state — matching the model key must not make it ours"
    );
}

#[test]
fn a_darkmux_owned_resident_of_the_same_model_is_a_reload_target() {
    assert!(super::is_reloadable_target(
        "qwen3-4b",
        "darkmux:qwen3-4b",
        "qwen3-4b",
        None
    ));
}

#[test]
fn a_darkmux_owned_resident_of_another_model_is_not_a_reload_target() {
    assert!(!super::is_reloadable_target(
        "llama-3-8b",
        "darkmux:llama-3-8b",
        "qwen3-4b",
        None
    ));
}

#[test]
fn with_both_copies_resident_only_the_darkmux_one_is_selected() {
    let residents = [
        ("qwen3-4b", "qwen3-4b"),           // the operator's, loaded first
        ("qwen3-4b", "darkmux:qwen3-4b"),   // darkmux's own
    ];
    let picked: Vec<&str> = residents
        .iter()
        .filter(|(m, id)| super::is_reloadable_target(m, id, "qwen3-4b", None))
        .map(|(_, id)| *id)
        .collect();
    assert_eq!(
        picked,
        vec!["darkmux:qwen3-4b"],
        "exactly one target, and never the operator's — insertion order must not decide this"
    );
}


fn lms_payload(event: LmsEvent, model: &str, gb: Option<u64>) -> TelemetryLmsPayload {
    TelemetryLmsPayload { event, model: model.to_string(), gb, role: None, baseline: None, step_id: None, context: None }
}

#[test]
fn tag_lms_role_stamps_role_and_baseline_on_a_load() {
    let payload = lms_payload(LmsEvent::Load, "primary-35b", Some(20));
    let tagged = serde_json::to_value(super::tag_lms_role(payload, "primary-35b", &["compactor-4b".to_string()], true)).unwrap();
    assert_eq!(tagged["role"], "primary");
    assert_eq!(tagged["baseline"], true);
}

#[test]
fn tag_lms_role_omits_baseline_when_not_the_seed() {
    let payload = lms_payload(LmsEvent::Load, "compactor-4b", Some(2));
    let tagged = serde_json::to_value(super::tag_lms_role(payload, "primary-35b", &["compactor-4b".to_string()], false)).unwrap();
    assert_eq!(tagged["role"], "utility");
    assert!(tagged.get("baseline").is_none(), "baseline must be ABSENT, not `false`: {tagged:?}");
}

#[test]
fn tag_lms_role_tags_an_unload_by_the_same_rule_as_a_load() {
    let payload = lms_payload(LmsEvent::Unload, "utility-4b", None);
    let tagged = serde_json::to_value(super::tag_lms_role(payload, "primary-35b", &["utility-4b".to_string()], false)).unwrap();
    assert_eq!(tagged["role"], "utility");
}


fn drive_lms_tracker(
    primary: &str,
    utility: &[String],
    ticks: Vec<Vec<darkmux_types::LoadedModel>>,
) -> Vec<serde_json::Value> {
    use std::cell::RefCell;
    let emitted: RefCell<Vec<serde_json::Value>> = RefCell::new(Vec::new());
    let mut tracker = super::LmsTelemetryTracker::new(primary.to_string(), utility.to_vec());
    for snapshot in ticks {
        let snapshot = RefCell::new(Some(snapshot));
        tracker.tick(
            &|| Ok(snapshot.borrow_mut().take().expect("list_loaded called twice in one tick")),
            &|p| emitted.borrow_mut().push(serde_json::to_value(p).unwrap()),
        );
    }
    emitted.into_inner()
}

fn loaded(model: &str, gb: &str) -> darkmux_types::LoadedModel {
    darkmux_types::LoadedModel {
        identifier: format!("darkmux:{model}"),
        model: model.to_string(),
        status: "loaded".to_string(),
        size: format!("{gb} GB"),
        context: 65536,
        queued: None,
    }
}

#[test]
fn residency_load_message_names_the_window_source() {
    use super::WindowSource;
    let profile = super::loading_message("worker-35b", 65_536, WindowSource::Profile);
    assert!(profile.contains("profile") && profile.contains("65536"), "{profile}");
    let binding = super::loading_message("util-4b", 120_000, WindowSource::UtilityBinding);
    assert!(binding.contains("internal.utility") && !binding.contains("profile"), "{binding}");
    let fallback = super::loading_message("util-4b", 16_384, WindowSource::UtilityFallback);
    assert!(fallback.contains("fallback") && !fallback.contains("profile"), "{fallback}");
}

#[test]
fn lms_tracker_tags_both_a_pinned_compactor_and_the_binding_as_the_utility_seat() {
    let emitted = drive_lms_tracker(
        "darkmux:primary-35b",
        &["darkmux:pinned-compactor".to_string(), "util-4b".to_string()],
        vec![
            vec![loaded("primary-35b", "20.00")],
            vec![loaded("primary-35b", "20.00"), loaded("pinned-compactor", "2.00"), loaded("util-4b", "2.00")],
        ],
    );
    let by_model = |m: &str| emitted.iter().find(|p| p["model"] == m).unwrap_or_else(|| panic!("no payload for {m}: {emitted:?}"));
    assert_eq!(by_model("pinned-compactor")["role"], "utility");
    assert_eq!(by_model("util-4b")["role"], "utility", "the binding's own load is the utility seat, never a resident");
}

#[test]
fn lms_tracker_seed_tick_tags_every_resident_as_a_baseline_load() {
    let emitted = drive_lms_tracker(
        "darkmux:primary-35b",
        &["compactor-4b".to_string()],
        vec![vec![loaded("primary-35b", "20.00"), loaded("compactor-4b", "2.00")]],
    );
    assert_eq!(emitted.len(), 2, "one payload per resident model: {emitted:?}");
    let by_model = |m: &str| emitted.iter().find(|p| p["model"] == m).unwrap_or_else(|| panic!("no payload for {m}: {emitted:?}"));
    assert_eq!(by_model("primary-35b")["role"], "primary");
    assert_eq!(by_model("primary-35b")["baseline"], true);
    assert_eq!(by_model("compactor-4b")["role"], "utility");
    assert_eq!(by_model("compactor-4b")["baseline"], true);
}

#[test]
fn lms_tracker_later_loads_are_not_baseline() {
    let emitted = drive_lms_tracker(
        "primary-35b",
        &[],
        vec![
            vec![loaded("primary-35b", "20.00")],
            vec![loaded("primary-35b", "20.00"), loaded("other-specialist-14b", "14.00")],
        ],
    );
    assert_eq!(emitted.len(), 2, "seed load + one later load: {emitted:?}");
    assert_eq!(emitted[0]["model"], "primary-35b");
    assert_eq!(emitted[0]["baseline"], true);
    assert_eq!(emitted[1]["model"], "other-specialist-14b");
    assert_eq!(emitted[1]["role"], "resident");
    assert!(
        emitted[1].get("baseline").is_none(),
        "a load after the seed tick must carry NO baseline: {emitted:?}"
    );
}

#[test]
fn lms_tracker_tags_an_unload_with_its_seat() {
    let emitted = drive_lms_tracker(
        "primary-35b",
        &["compactor-4b".to_string()],
        vec![
            vec![loaded("primary-35b", "20.00"), loaded("compactor-4b", "2.00")],
            vec![loaded("primary-35b", "20.00")],
        ],
    );
    assert_eq!(emitted.len(), 3, "two seed loads + one unload: {emitted:?}");
    let unload = emitted.iter().find(|p| p["event"] == "unload").unwrap_or_else(|| panic!("no unload: {emitted:?}"));
    assert_eq!(unload["model"], "compactor-4b");
    assert_eq!(unload["role"], "utility");
    assert!(unload.get("baseline").is_none(), "an unload is never the baseline: {unload:?}");
}

#[test]
fn lms_tracker_skips_a_failed_probe_without_consuming_the_seed() {
    use std::cell::RefCell;
    let emitted: RefCell<Vec<serde_json::Value>> = RefCell::new(Vec::new());
    let mut tracker = super::LmsTelemetryTracker::new("primary-35b".to_string(), Vec::new());
    tracker.tick(&|| anyhow::bail!("lms ps timed out"), &|p| emitted.borrow_mut().push(serde_json::to_value(p).unwrap()));
    assert!(emitted.borrow().is_empty(), "a failed probe emits nothing: {:?}", emitted.borrow());
    let snapshot = RefCell::new(Some(vec![loaded("primary-35b", "20.00")]));
    tracker.tick(&|| Ok(snapshot.borrow_mut().take().unwrap()), &|p| emitted.borrow_mut().push(serde_json::to_value(p).unwrap()));
    let out = emitted.into_inner();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0]["baseline"], true, "the first SUCCESSFUL probe is still the seed tick: {out:?}");
}

#[test]
fn a_namespaced_utility_binding_still_finds_darkmuxs_own_resident() {
    let want = super::bare_model_key("darkmux:qwen3-4b-instruct-2507");
    assert!(
        super::is_reloadable_target(
            "qwen3-4b-instruct-2507",
            "darkmux:qwen3-4b-instruct-2507",
            want,
            None
        ),
        "darkmux's own resident must be recognized however the operator spelled the binding"
    );
    assert!(!super::is_reloadable_target(
        "qwen3-4b-instruct-2507",
        "qwen3-4b-instruct-2507",
        want,
        None
    ));
}


#[test]
fn dispatch_wire_model_id_namespaces_a_plain_profile_model() {
    use darkmux_types::{Profile, ProfileModel};
    let profile = Profile {
        extras: Default::default(),
        description: None,
        default_model: None,
        models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            extras: Default::default(),
            id: "qwen3-4b-instruct-2507".into(),
            n_ctx: Some(120_000),
            capabilities: Default::default(),
            identifier: None,
        }],
        runtime: None,
        use_when: None,
    };
    assert_eq!(
        super::managed_wire_model(&profile.models[0]),
        "darkmux:qwen3-4b-instruct-2507"
    );
}

#[test]
fn dispatch_wire_model_id_passes_through_an_explicit_identifier() {
    use darkmux_types::{Profile, ProfileModel};
    let profile = Profile {
        extras: Default::default(),
        description: None,
        default_model: None,
        models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            extras: Default::default(),
            id: "qwen3-4b-instruct-2507".into(),
            n_ctx: Some(120_000),
            capabilities: Default::default(),
            identifier: Some("my-custom-alias".into()),
        }],
        runtime: None,
        use_when: None,
    };
    assert_eq!(
        super::managed_wire_model(&profile.models[0]),
        "my-custom-alias"
    );
}



/// One healthy local profile, so resolution reaches the residency and wire branch.
fn wire_id_test_registry(dir: &std::path::Path) -> std::path::PathBuf {
    let pf = dir.join("profiles.json");
    std::fs::write(
        &pf,
        r#"{"profiles":{
                "fast":{"models":[{"id":"model-a","n_ctx":32000}]}
            },
            "default_profile":"fast"}"#,
    )
    .unwrap();
    pf
}

fn wire_id_test_role() -> crate::types::Role {
    serde_json::from_str(
        r#"{"id":"r","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
    )
    .unwrap()
}

/// (#2914) The utility model is listed first in the default profile, so a resolver that forgot the
/// set-aside would put a task on it.
#[test]
#[serial]
fn resolvers_set_the_utility_model_aside_unless_the_lab_opts_in() {
    let tmp = TempDir::new().unwrap();
    let pf = tmp.path().join("profiles.json");
    std::fs::write(
        &pf,
        r#"{"profiles":{
                "leftover":{"models":[{"id":"util-4b","n_ctx":16000},{"id":"worker-35b","n_ctx":65536}]}
            },
            "internal":{"utility":{"id":"darkmux:util-4b","n_ctx":120000}},
            "default_profile":"leftover"}"#,
    )
    .unwrap();
    let no_load = |_: &darkmux_types::ProfileModel| Ok(());
    let nothing_loaded = || Ok(Vec::new());
    // Residency skipped, so the bare selection is what comes back.
    let picked = super::resolve_dispatch_model_with_hosts(&wire_id_test_role(), None, pf.to_str(), true, false, &no_load, &nothing_loaded)
        .unwrap()
        .wire_id;
    assert_eq!(picked, "worker-35b", "work never runs on the utility model");
    let lab = super::resolve_dispatch_model_with_hosts(&wire_id_test_role(), None, pf.to_str(), true, true, &no_load, &nothing_loaded)
        .unwrap()
        .wire_id;
    assert_eq!(lab, "util-4b", "the lab benchmarks a candidate utility model through a profile that lists it");
    let t = super::resolve_target(&wire_id_test_role(), None, pf.to_str(), false).unwrap().unwrap();
    assert_eq!(t.model.id, "worker-35b");
    let t = super::resolve_target(&wire_id_test_role(), None, pf.to_str(), true).unwrap().unwrap();
    assert_eq!(t.model.id, "util-4b");
}

#[test]
#[serial]
fn local_target_names_the_instance_a_dispatch_would_send_to_and_none_for_a_hosted_seat() {
    let tmp = TempDir::new().unwrap();
    let pf = tmp.path().join("profiles.json");
    std::fs::write(
        &pf,
        r#"{"profiles":{
                "work":{"models":[{"id":"worker-35b","n_ctx":65536}]},
                "aliased":{"models":[{"id":"darkmux:worker-35b","n_ctx":65536,"identifier":"my-alias"}]},
                "hosted":{"models":[{"id":"gpt-4o","n_ctx":128000,"endpoint":"hosted"}]}
            },
            "endpoints":{"hosted":{"url":"https://example.invalid/v1"}},
            "internal":{"utility":{"id":"util-4b","n_ctx":16000}},
            "default_profile":"work"}"#,
    )
    .unwrap();

    let target = super::dispatch_local_target("radio-host", None, pf.to_str()).expect("the default profile is local");
    assert_eq!(
        target,
        super::LocalTarget { identifier: "darkmux:worker-35b".to_string(), model_key: "worker-35b".to_string() }
    );
    let aliased = super::dispatch_local_target("radio-host", Some("aliased"), pf.to_str()).expect("aliased is local");
    assert_eq!(aliased, super::LocalTarget { identifier: "my-alias".to_string(), model_key: "worker-35b".to_string() });
    assert_eq!(
        super::dispatch_local_target("radio-host", Some("hosted"), pf.to_str()),
        None,
        "a hosted seat has no local instance to check"
    );
    assert_eq!(super::dispatch_local_target("no-such-role", None, pf.to_str()), None);

    let util = super::utility_local_target(pf.to_str()).expect("the binding is registered");
    assert_eq!(util, super::LocalTarget { identifier: "darkmux:util-4b".to_string(), model_key: "util-4b".to_string() });

    assert!(target.matches_recorded_model("darkmux:worker-35b"));
    assert!(target.matches_recorded_model("worker-35b"));
    assert!(!target.matches_recorded_model("darkmux:util-4b"));
    assert!(!aliased.matches_recorded_model("my-other-alias"));
    assert!(aliased.matches_recorded_model("my-alias"));
    assert!(!aliased.matches_recorded_model("darkmux:worker-35b"), "a different instance of the same key");
    assert!(!aliased.matches_recorded_model("worker-35b"), "an ambiguous bare key says less");
}

#[test]
#[serial]
fn resolver_returns_the_namespaced_identifier_for_a_real_lmstudio_dispatch() {
    let tmp = TempDir::new().unwrap();
    let pf = wire_id_test_registry(tmp.path());
    // Recorded, not stubbed away, so a regression that stops loading shows here too.
    let ensured = std::cell::RefCell::new(Vec::<String>::new());
    let wire = super::resolve_dispatch_model_with_hosts(
        &wire_id_test_role(),
        None,
        pf.to_str(),
        false,
        false,
        &|pm| {
            ensured.borrow_mut().push(pm.id.clone());
            Ok(())
        },
        // `lms ps` reports both spellings for a darkmux load, so the #408 cross-check finds its match.
        &|| Ok(vec!["model-a".to_string(), "darkmux:model-a".to_string()]),
    )
    .expect("a healthy local profile must resolve")
    .wire_id;
    assert_eq!(
        ensured.borrow().as_slice(),
        &["model-a".to_string()],
        "the residency preflight must still run for the selected model"
    );
    assert_eq!(
        wire, "darkmux:model-a",
        "the resolver's RETURN VALUE is the wire `model` id; it must be darkmux's \
         own namespaced identifier, not the bare key (#2240)"
    );
}

#[test]
#[serial]
fn resolver_stays_bare_when_residency_is_skipped_for_a_non_lmstudio_base_url() {
    let tmp = TempDir::new().unwrap();
    let pf = wire_id_test_registry(tmp.path());
    let wire = super::resolve_dispatch_model_with_hosts(
        &wire_id_test_role(),
        None,
        pf.to_str(),
        true,
        false,
        // Both effects must stay unreached: a real `lms load` of a mock's made-up id hangs in an interactive picker.
        &|pm| panic!("residency preflight must not run when it is skipped: {}", pm.id),
        &|| panic!("`lms ps` must not run when residency is skipped"),
    )
    .expect("a healthy local profile must resolve")
    .wire_id;
    assert_eq!(
        wire, "model-a",
        "a mock-server dispatch has no darkmux instance to address; the wire id \
         must stay the bare selection (#2240)"
    );
}

#[test]
fn residency_lost_detail_names_the_vanished_instance_but_not_a_typo() {
    let msg = super::residency_lost_detail(
        "darkmux:model-a",
        "LMStudio returned HTTP 400: {\"error\":\"Model 'darkmux:model-a' not found. \
         Please load it first\"}",
    )
    .expect("an absent darkmux instance must be re-worded, not passed through raw");
    assert!(msg.contains("darkmux:model-a"), "got: {msg}");
    assert!(msg.contains("lms ps"), "the remedy must be actionable: {msg}");

    assert!(super::residency_lost_detail("model-a", "Model 'model-a' not found").is_none());

    assert!(super::residency_lost_detail(
        "darkmux:model-a",
        "curl: (7) Failed to connect to localhost port 1234"
    )
    .is_none());
}


#[test]
fn a_profiles_explicit_identifier_is_still_darkmuxs_own_load() {
    assert!(
        super::is_reloadable_target("qwen3-4b", "myid", "qwen3-4b", Some("myid")),
        "a load made under the profile's declared identifier must be recognized as ours"
    );
    assert!(
        !super::is_reloadable_target("qwen3-4b", "qwen3-4b", "qwen3-4b", Some("myid")),
        "the operator's own bare copy is never a target, opt-out or not"
    );
    assert!(!super::is_reloadable_target("qwen3-4b", "otherid", "qwen3-4b", Some("myid")));
    assert!(super::is_reloadable_target("qwen3-4b", "darkmux:qwen3-4b", "qwen3-4b", None));
    assert!(!super::is_reloadable_target("qwen3-4b", "myid", "qwen3-4b", None));
}

#[test]
fn normalizing_the_key_does_not_change_the_minted_identifier() {
    let from_bare =
        darkmux_gestalt::namespaced_identifier(super::bare_model_key("qwen3-4b"), None);
    let from_namespaced =
        darkmux_gestalt::namespaced_identifier(super::bare_model_key("darkmux:qwen3-4b"), None);
    assert_eq!(from_bare, "darkmux:qwen3-4b");
    assert_eq!(from_bare, from_namespaced);
    assert!(darkmux_profiles::ownership::is_darkmux_owned(&from_namespaced));
}


#[test]
fn envelope_trajectory_path_is_translated_to_the_host_view() {
    let host_out = std::path::Path::new("/var/folders/xx/T/darkmux-out-analyst-123");
    let runtime_stdout = r#"{"result":"stop","final_assistant":"hi","trajectory_path":"/darkmux-out/.darkmux-runtime/trajectory.jsonl"}"#;

    let out = super::rewrite_container_paths_for_host(runtime_stdout.to_string(), host_out);
    let v: serde_json::Value = serde_json::from_str(&out).expect("still valid JSON");

    assert_eq!(
        v["trajectory_path"],
        "/var/folders/xx/T/darkmux-out-analyst-123/.darkmux-runtime/trajectory.jsonl",
        "the caller must receive a path it can open, not the container's view"
    );
    assert_eq!(v["result"], "stop", "unrelated fields are untouched");
    assert_eq!(v["final_assistant"], "hi");
}

#[test]
fn a_host_shaped_path_is_left_alone() {
    let host_out = std::path::Path::new("/var/folders/xx/T/out");
    let already = r#"{"trajectory_path":"/var/folders/xx/T/out/.darkmux-runtime/trajectory.jsonl"}"#;
    let out = super::rewrite_container_paths_for_host(already.to_string(), host_out);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["trajectory_path"],
        "/var/folders/xx/T/out/.darkmux-runtime/trajectory.jsonl",
        "translation must be idempotent — only the container prefix is rewritten"
    );
}

#[test]
fn non_json_stdout_passes_through_untouched() {
    let host_out = std::path::Path::new("/var/folders/xx/T/out");
    for raw in [
        "just some model output",
        "",
        "{ not valid json at all",
    ] {
        assert_eq!(
            super::rewrite_container_paths_for_host(raw.to_string(), host_out),
            raw,
            "non-envelope stdout must pass through verbatim: {raw:?}"
        );
    }
}

#[test]
fn an_envelope_without_a_trajectory_path_is_unchanged() {
    let host_out = std::path::Path::new("/var/folders/xx/T/out");
    let remote = r#"{"result":"stop","final_assistant":"hi","metrics":{"turns":1}}"#;
    let out = super::rewrite_container_paths_for_host(remote.to_string(), host_out);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        v.get("trajectory_path").is_none(),
        "must not invent a field the producer did not emit: {out}"
    );
}


fn test_bounds() -> darkmux_flow::payload::RuntimeBounds {
    use darkmux_flow::payload::{Knob, KnobSource};
    let knob = |v: u64| Knob { value: Some(v.into()), source: KnobSource::Config, configured_value: None };
    darkmux_flow::payload::RuntimeBounds {
        max_tokens_per_call: knob(4000),
        inactivity_timeout_seconds: knob(600),
        max_turns: knob(30),
        max_tokens: knob(8000),
        reasoning_checkpoint_interval_tokens: None,
        turn_delay_ms: None,
        feedback_injection: None,
        detection_degeneracy_policy: None,
        thermal_pacing_enabled: None,
        battery_pause_enabled: None,
        battery_pause_floor_pct: None,
    }
}

fn a_cycle_detection() -> TelemetryDetectorPayload {
    TelemetryDetectorPayload::new(
        DetectorKind::Cycle,
        DetectorSeverity::Warn,
        "`read` called 3× in the last 5 tool calls".to_string(),
    )
}

fn summary_with(detections: Vec<TelemetryDetectorPayload>) -> super::TrajectorySummary {
    super::TrajectorySummary {
        detections,
        ..Default::default()
    }
}

#[test]
fn only_a_warn_policy_finding_produces_a_degeneracy_warning() {
    let cp = |policy: &str, would: bool| {
        serde_json::json!({"type":"dispatch.checkpoint","seq":4,"tail_ratio":0.12,"policy":policy,"would_conclude":would})
    };
    let gate = |policy: &str, degenerate: bool| {
        serde_json::json!({"type":"dispatch.gate.observation","seq":5,"tail_ratio":0.2,"policy":policy,"degenerate":degenerate})
    };
    let w = dw("dispatch.checkpoint", cp("warn", true)).expect("a warn finding warns");
    assert!(w.line.contains("turn 4") && w.line.contains("not concluded") && w.line.contains("policy = warn"), "{}", w.line);
    assert_eq!(serde_json::to_value(&w.payload).unwrap()["source"], "checkpoint");
    assert_eq!(serde_json::to_value(&w.payload).unwrap()["acted"], false);
    let g = dw("dispatch.gate.observation", gate("warn", true)).expect("a warn gate finding warns");
    assert_eq!(serde_json::to_value(&g.payload).unwrap()["source"], "stream_gate");
    for policy in ["record", "conclude", "observe", "enforce", "off"] {
        assert!(dw("dispatch.checkpoint", cp(policy, true)).is_none(), "{policy}");
        assert!(dw("dispatch.gate.observation", gate(policy, true)).is_none(), "{policy}");
    }
    assert!(dw("dispatch.checkpoint", cp("warn", false)).is_none(), "no finding, no warning");
    assert!(dw("dispatch.gate.observation", gate("warn", false)).is_none());
    assert!(dw("dispatch.turn", cp("warn", true)).is_none());
}

#[test]
fn degeneracy_warnings_reach_the_envelope() {
    let mut summary = summary_with(vec![]);
    summary.degeneracy_warnings = 2;
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &summary,
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["degeneracy_warnings"], 2, "{out}");
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &summary_with(vec![]),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v.get("degeneracy_warnings").is_none(), "{out}");
}

#[test]
fn a_detection_reaches_the_envelope() {
    let det = a_cycle_detection();
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &summary_with(vec![det.clone()]),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["detections"][0], serde_json::to_value(&det).unwrap(), "the firing must reach the caller: {out}");
    assert_eq!(v["result"], "stop", "existing fields survive");
}

#[test]
fn a_clean_run_reports_an_empty_array_not_an_absent_field() {
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &summary_with(vec![]),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v["detections"].is_array(), "must be present: {out}");
    assert_eq!(v["detections"].as_array().unwrap().len(), 0);
}

/// A value `resolved_runtime_bounds` never produces, so only the argument itself can pass.
#[test]
fn bounds_argument_survives_into_the_envelope() {
    let mut distinctive_bounds = test_bounds();
    distinctive_bounds.max_tokens_per_call.value = Some(4321_u64.into());
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &summary_with(vec![]),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        distinctive_bounds.clone(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["bounds"],
        serde_json::to_value(&distinctive_bounds).unwrap(),
        "the bounds argument must reach the envelope verbatim under the \"bounds\" key: {out}"
    );
    assert_eq!(v["bounds"]["max_tokens_per_call"]["value"], 4321, "{out}");
}

#[test]
fn the_typed_envelope_fields_print_their_pinned_bytes() {
    let mut detection = a_cycle_detection();
    detection.turn_seq = Some(4);
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &summary_with(vec![detection]),
        &super::reduce_host_stats(&worked_samples()),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let field = |k: &str| serde_json::to_string(&v[k]).unwrap();
    assert_eq!(field("detections"), r#"[{"kind":"cycle","severity":"warn","detail":"`read` called 3× in the last 5 tool calls","turn_seq":4}]"#);
    assert_eq!(field("bounds"), r#"{"max_tokens_per_call":{"value":4000,"source":"config"},"inactivity_timeout_seconds":{"value":600,"source":"config"},"max_turns":{"value":30,"source":"config"},"max_tokens":{"value":8000,"source":"config"}}"#);
    assert_eq!(field("host_window"), r#"{"thermal_worst_state":null,"above_nominal_ms":null,"min_cpu_speed_limit_pct":null,"thermal_serious_episodes":null,"thermal_duty_delay_ms":null,"simulated_host_source":null,"power_mw_total":null,"energy_mwh":null,"samples":5,"span_ms":8000}"#);
}

#[test]
fn the_enriched_envelope_names_the_runtimes_keys_then_the_hosts() {
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop","final_assistant":"hi","trajectory_path":"/t","failed_tool_invocations":[]}"#.to_string(),
        "m",
        &summary_with(vec![]),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let at = |key: &str| out.find(&format!("\"{key}\":")).unwrap_or_else(|| panic!("no {key} in {out}"));
    let order = ["result", "final_assistant", "trajectory_path", "failed_tool_invocations", "metrics", "detections", "bounds"];
    assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "keys out of order: {out}");
}

#[test]
fn a_stdout_that_is_not_an_envelope_is_returned_untouched() {
    for text in ["plain text", "[1,2]", "{ not json", ""] {
        let out = super::enrich_envelope_with_summary(
            text.to_string(),
            "m",
            &summary_with(vec![]),
            &super::HostStats::default(),
            &no_extras(),
            no_findings_dir(),
            test_bounds(),
            None,
            None,
        );
        assert_eq!(out, text);
    }
}

#[test]
fn direct_tokens_carry_exactly_the_direct_token_keys() {
    let none = serde_json::to_value(crate::dispatch_envelope::DirectTokens::of(&darkmux_trajectory::UsageCounts::default())).unwrap();
    let keys: Vec<&str> = none.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["prompt_tokens", "completion_tokens", "total_tokens", "reasoning_tokens", "cached_tokens"]);
    assert!(none.as_object().unwrap().values().all(|v| v.is_null()), "{none}");
    let counts = darkmux_trajectory::UsageCounts { prompt: Some(3), completion: Some(4), total: None, reasoning: Some(1), cached: None, cache_write: None };
    let some = serde_json::to_value(crate::dispatch_envelope::DirectTokens::of(&counts)).unwrap();
    assert_eq!(some["prompt_tokens"], 3);
    assert_eq!(some["total_tokens"], 7, "the one total rule: prompt + completion when the provider sent none");
    assert!(some["cached_tokens"].is_null(), "{some}");
}

fn summary_over_ratios(ratios: &[f64], concluded: u32) -> super::TrajectorySummary {
    let mut s = super::TrajectorySummary::default();
    for (i, r) in ratios.iter().enumerate() {
        // Drive the real fold: a hand-built one passed against a mutation that kept the last value, not the minimum.
        let verdict = if (i as u32) < concluded { "conclude" } else { "continue" };
        s.fold.apply(&ev(serde_json::json!({
            "type": "dispatch.checkpoint", "seq": i, "tail_ratio": r, "verdict": verdict,
        })));
    }
    s
}

fn checkpoint_block(s: &super::TrajectorySummary) -> serde_json::Value {
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        s,
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    serde_json::from_str::<serde_json::Value>(&out).unwrap()["checkpoints"].clone()
}

#[test]
fn checkpoints_are_reduced_not_streamed() {
    let v = checkpoint_block(&summary_over_ratios(&[0.9, 0.2928, 0.8], 1));
    assert_eq!(v["total"], 3);
    assert_eq!(v["concluded"], 1);
    assert!(
        (v["min_tail_ratio"].as_f64().unwrap() - 0.2928).abs() < 1e-9,
        "the worst moment is the trust gate and must survive: {v}"
    );
}

#[test]
fn a_run_that_degenerated_and_recovered_does_not_look_healthy() {
    let bad = summary_over_ratios(
        &[1.0, 0.98, 0.64, 0.46, 0.36, 0.30, 0.25, 0.193, 0.99, 0.99, 0.95, 1.0],
        1,
    );
    let good = summary_over_ratios(&[0.99, 0.98, 0.99, 0.976], 0);

    let (b, g) = (checkpoint_block(&bad), checkpoint_block(&good));
    let (bmin, gmin) = (b["min_tail_ratio"].as_f64().unwrap(), g["min_tail_ratio"].as_f64().unwrap());
    assert!(
        bmin < gmin,
        "the degenerate run must not out-rank the clean one: {bmin} vs {gmin}"
    );
    assert!(bmin < 0.25, "its worst checkpoint tripped the gate: {bmin}");
    let (bmean, gmean) = (
        b["mean_tail_ratio"].as_f64().unwrap(),
        g["mean_tail_ratio"].as_f64().unwrap(),
    );
    assert!(
        bmean < gmean - 0.2,
        "mean says how MUCH of the run was compromised: {bmean} vs {gmean}"
    );
}

#[test]
fn mean_separates_a_brief_excursion_from_a_chronically_bad_run() {
    let brief = checkpoint_block(&summary_over_ratios(&[0.19, 0.99, 0.99, 0.99], 1));
    let chronic = checkpoint_block(&summary_over_ratios(&[0.19, 0.22, 0.26, 0.21], 1));
    assert_eq!(
        brief["min_tail_ratio"].as_f64().unwrap(),
        chronic["min_tail_ratio"].as_f64().unwrap(),
        "precondition: identical minima"
    );
    assert!(
        brief["mean_tail_ratio"].as_f64().unwrap()
            > chronic["mean_tail_ratio"].as_f64().unwrap() + 0.5,
        "the mean must tell them apart: {brief} vs {chronic}"
    );
}

#[test]
fn a_dispatch_that_never_checkpointed_omits_the_block() {
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v.get("checkpoints").is_none(), "no boundary hit, no block: {out}");
}

#[test]
fn the_envelope_metrics_are_the_fold_of_the_trajectory() {
    let mut s = super::TrajectorySummary::default();
    for line in [
        serde_json::json!({"type":"dispatch.start","ts":1000,"model":"m"}),
        // Resumed from a checkpoint at turn 3, so this run's calls are turns 4 and 5.
        serde_json::json!({"type":"model.completed","seq":4,"finish_reason":"length","usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":120}}),
        serde_json::json!({"type":"model.completed","seq":4,"finish_reason":"tool_calls","usage":{"prompt_tokens":150,"completion_tokens":5}}),
        serde_json::json!({"type":"runtime.rest","seq":4,"ms":400}),
        serde_json::json!({"type":"model.completed","seq":5,"finish_reason":"stop","usage":null}),
        serde_json::json!({"type":"compaction","generation":1}),
        serde_json::json!({"type":"dispatch.complete","ts":9000,"result":"stop","wall_ms":7777,"turn_delay_effective_ms":400}),
    ] {
        s.fold.apply(&ev(line));
    }
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop","metrics":{"turns":99,"prompt_tokens":0}}"#.to_string(),
        "darkmux:m",
        &s,
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let m = serde_json::from_str::<serde_json::Value>(&out).unwrap()["metrics"].clone();
    assert_eq!(m["model"], "darkmux:m");
    assert_eq!(m["turns"], 2, "two logical turns, three calls; the stdout's 99 is gone: {m}");
    assert_eq!((m["prompt_tokens"].clone(), m["completion_tokens"].clone()), (serde_json::json!(250), serde_json::json!(15)));
    assert_eq!(m["total_tokens"], 275, "the provider's 120, then 150 + 5 for the call without a total");
    assert_eq!((m["rest_ms"].clone(), m["rests"].clone()), (serde_json::json!(400), serde_json::json!(1)));
    assert_eq!(m["wall_ms"], 7777, "the runtime's own clock");
    assert_eq!(m["turn_delay_effective_ms"], 400);
    assert!(m.get("cumulative_turns").is_none() && m.get("cumulative_compactions").is_none(), "no second tally: {m}");
}

#[test]
fn non_envelope_stdout_is_untouched_by_enrichment() {
    let s = summary_with(vec![a_cycle_detection()]);
    for raw in ["plain model output", "", "{ not json"] {
        assert_eq!(
            super::enrich_envelope_with_summary(
        raw.to_string(),
        "m",
        &s,
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    ),
            raw,
            "the non-json path must pass through verbatim: {raw:?}"
        );
    }
}


/// Hand-worked: a steady 2000 ms cadence, and a trailing sample above 80 with no successor, which adds no duty.
fn worked_samples() -> Vec<super::HostSampleAt> {
    vec![
        super::HostSampleAt { at_ms: 0, cpu: Some(50), mem: Some(60), gpu: Some(70) },
        super::HostSampleAt { at_ms: 2000, cpu: Some(90), mem: Some(65), gpu: Some(85) },
        super::HostSampleAt { at_ms: 4000, cpu: Some(95), mem: Some(68), gpu: Some(90) },
        super::HostSampleAt { at_ms: 6000, cpu: Some(40), mem: Some(62), gpu: Some(30) },
        super::HostSampleAt { at_ms: 8000, cpu: Some(85), mem: Some(78), gpu: Some(95) },
    ]
}

#[test]
fn the_reduction_yields_the_exact_hand_worked_numbers() {
    let stats = super::reduce_host_stats(&worked_samples());

    assert_eq!(stats.samples, 5);
    assert_eq!(stats.sample_interval_ms, Some(2000), "8000ms span / 4 gaps");

    // cpu [50, 90, 95, 40, 85]: peak 95, mean 72.0, p95 95; two gaps start above 80, the trailing 85 has none.
    assert_eq!(stats.cpu.peak_pct, Some(95));
    assert_eq!(stats.cpu.mean_pct, Some(72.0));
    assert_eq!(stats.cpu.p95_pct, Some(95));
    assert_eq!(stats.cpu.above_80_ms, 4000, "trailing above-80 sample must not count: {stats:?}");

    // mem never crosses 80, and its mean of 66.6 proves one-decimal rounding, not truncation.
    assert_eq!(stats.mem.peak_pct, Some(78));
    assert_eq!(stats.mem.mean_pct, Some(66.6));
    assert_eq!(stats.mem.p95_pct, Some(78));
    assert_eq!(stats.mem.above_80_ms, 0);

    assert_eq!(stats.gpu.peak_pct, Some(95));
    assert_eq!(stats.gpu.mean_pct, Some(74.0));
    assert_eq!(stats.gpu.p95_pct, Some(95));
    assert_eq!(stats.gpu.above_80_ms, 4000);
}

#[test]
fn mean_rounds_to_one_decimal_not_a_truncated_integer() {
    // 4 / 3 = 1.333...: a floored reduction would read 1.
    let m = super::reduce_metric(&[(0, 1), (1, 1), (2, 2)]);
    assert_eq!(m.mean_pct, Some(1.3));
}

#[test]
fn an_empty_metric_reduces_to_all_none_not_zero() {
    let m = super::reduce_metric(&[]);
    assert_eq!(m.peak_pct, None);
    assert_eq!(m.mean_pct, None);
    assert_eq!(m.p95_pct, None);
    assert_eq!(m.above_80_ms, 0);
}

#[test]
fn a_single_sample_has_no_measured_interval() {
    let stats = super::reduce_host_stats(&[super::HostSampleAt {
        at_ms: 0,
        cpu: Some(50),
        mem: Some(50),
        gpu: Some(50),
    }]);
    assert_eq!(stats.samples, 1);
    assert_eq!(stats.sample_interval_ms, None);
    assert_eq!(stats.cpu.peak_pct, Some(50));
    assert_eq!(stats.cpu.mean_pct, Some(50.0));
    assert_eq!(stats.cpu.p95_pct, Some(50));
}

#[test]
fn host_stats_reach_the_envelope_nested_by_metric_only() {
    let stats = super::reduce_host_stats(&worked_samples());
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &stats,
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["host"]["cpu"]["peak_pct"], 95);
    assert_eq!(v["host"]["cpu"]["mean_pct"], 72.0);
    assert_eq!(v["host"]["cpu"]["p95_pct"], 95);
    assert_eq!(v["host"]["cpu"]["above_80_ms"], 4000);
    assert_eq!(v["host"]["mem"]["peak_pct"], 78);
    assert_eq!(v["host"]["gpu"]["peak_pct"], 95);
    assert_eq!(v["host"]["samples"], 5);
    assert_eq!(v["host"]["sample_interval_ms"], 2000);
    assert!(v["host"].get("peak_cpu_pct").is_none(), "no top-level alias: {out}");
    assert!(v["host"].get("peak_mem_pct").is_none(), "no top-level alias: {out}");
}

#[test]
fn power_thermal_and_energy_reach_the_envelope_without_disturbing_the_2107_shape() {
    use crate::host_probe::{HostExtraAt, PowerSample, ThermalSample};
    let extras = crate::host_probe::reduce_host_extras(
        &[
            HostExtraAt {
                at_ms: 0,
                power: Some(PowerSample::rails(1000.0, 100.0, 0.0)),
                thermal: Some(ThermalSample { state: "nominal".into(), cpu_speed_limit_pct: 100 }),
            },
            HostExtraAt {
                at_ms: 3_600_000,
                power: Some(PowerSample::rails(3000.0, 100.0, 0.0)),
                thermal: Some(ThermalSample { state: "serious".into(), cpu_speed_limit_pct: 62 }),
            },
        ],
        None,
    );
    let stats = super::reduce_host_stats(&worked_samples());
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &stats,
        &extras,
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["host"]["power"]["cpu"]["peak_mw"], 3000);
    assert_eq!(v["host"]["power"]["cpu"]["mean_mw"], 2000.0);
    assert_eq!(v["host"]["power"]["gpu"]["mean_mw"], 100.0);
    assert_eq!(v["host"]["power"]["total"]["peak_mw"], 3100);
    assert_eq!(v["host"]["thermal"]["worst_state"], "serious");
    assert_eq!(v["host"]["thermal"]["min_cpu_speed_limit_pct"], 62);
    // 1100 mW held for one hour is 1100 mWh (left-Riemann: the first sample's power holds until the second).
    let e = v["host"]["energy_mwh"].as_f64().expect("energy");
    assert!((e - 1100.0).abs() < 0.001, "got {e}: {out}");

    let without = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &stats,
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let w: serde_json::Value = serde_json::from_str(&without).unwrap();
    for key in ["cpu", "mem", "gpu", "samples", "sample_interval_ms"] {
        assert_eq!(v["host"][key], w["host"][key], "#2108 must not move `host.{key}`");
    }
}

#[test]
fn a_host_without_power_or_thermal_sources_omits_those_blocks() {
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &super::reduce_host_stats(&worked_samples()),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v["host"]["cpu"]["peak_pct"].is_number(), "the #2107 block still lands");
    for key in ["power", "thermal", "energy_mwh"] {
        assert!(
            v["host"].get(key).is_none(),
            "`host.{key}` must be absent (not measured), never zeroed: {out}"
        );
    }
}

#[test]
fn an_unsampled_run_omits_the_host_block_rather_than_reporting_zero() {
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        v.get("host").is_none(),
        "unsampled must be absent, never a zeroed block that reads as measured: {out}"
    );
}


fn no_extras() -> crate::host_probe::HostExtras {
    crate::host_probe::HostExtras::default()
}

fn no_findings_dir() -> &'static std::path::Path {
    std::path::Path::new("/nonexistent/darkmux-out-test")
}

fn out_dir_with_findings(lines: &[&str]) -> tempfile::TempDir {
    let td = tempfile::tempdir().expect("tempdir");
    let rt = td.path().join(".darkmux-runtime");
    std::fs::create_dir_all(&rt).expect("mkdir");
    std::fs::write(rt.join("findings.jsonl"), lines.join("\n") + "\n").expect("write");
    td
}

#[test]
fn the_envelope_reports_how_many_findings_the_crawl_recorded() {
    let td = out_dir_with_findings(&[
        r#"{"file":"lib.rs","line":147}"#,
        r#"{"file":"lib.rs","line":416}"#,
        r#"{"file":"lib.rs","line":424}"#,
    ]);
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &super::HostStats::default(),
        &no_extras(),
        td.path(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["findings"]["count"], 3, "the caller's next action turns on this: {out}");
    assert!(
        v["findings"]["path"].as_str().unwrap().ends_with("findings.jsonl"),
        "a count with no way to read them is half an answer: {out}"
    );
    assert_eq!(v["result"], "stop", "existing fields survive");
}

#[test]
fn a_trailing_newline_is_not_a_finding() {
    let td = out_dir_with_findings(&[r#"{"file":"lib.rs","line":147}"#]);
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &super::HostStats::default(),
        &no_extras(),
        td.path(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["findings"]["count"], 1, "records, not lines: {out}");
}

#[test]
fn no_findings_file_means_the_channel_was_never_used_not_that_nothing_was_found() {
    let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        v.get("findings").is_none(),
        "absence is the signal; a zeroed block would erase it: {out}"
    );
}


    #[test]
    fn placeholder_model_ids_are_recognized() {
        assert!(is_placeholder_model_id("<your-worker-model-id>"));
        assert!(is_placeholder_model_id("<anything>"));
        assert!(!is_placeholder_model_id("qwen/qwen3.6-35b-a3b"));
        assert!(!is_placeholder_model_id("<not-closed"));
        assert!(!is_placeholder_model_id(""));
    }

    #[test]
    fn placeholder_model_error_names_the_profile_the_file_and_the_fix() {
        let msg = placeholder_model_error("balanced", "<your-worker-model-id>", std::path::Path::new("/home/x/.darkmux/profiles.json"));
        assert!(msg.contains("`balanced`"), "{msg}");
        assert!(msg.contains("/home/x/.darkmux/profiles.json"), "{msg}");
        assert!(msg.contains("lms ls"), "{msg}");
        assert!(msg.contains("darkmux init"), "{msg}");
    }

    #[test]
    fn a_missing_lms_binary_is_not_blamed_on_ram() {
        use darkmux_gestalt::HostError;
        let err = map_load_result(
            Err(HostError::CommandFailed { detail: "`/nonexistent/lms` was not found".into() }),
            "qwen3-4b",
            32000,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("was not found"), "{err}");
        assert!(!err.to_lowercase().contains("insufficient ram"), "a spawn failure is not a RAM problem: {err}");
    }

    #[test]
    fn an_unknown_model_error_says_how_to_get_one() {
        use darkmux_gestalt::HostError;
        let err = map_load_result(Err(HostError::UnknownModel { model_key: "nobody/7b".into() }), "nobody/7b", 32000)
            .unwrap_err()
            .to_string();
        assert!(err.contains("nobody/7b"), "{err}");
        assert!(err.contains("lms ls"), "{err}");
        assert!(err.to_lowercase().contains("download"), "{err}");
    }

    #[test]
    fn a_connection_refusal_names_the_url_and_the_server_to_start() {
        let msg = describe_curl_failure("http://127.0.0.1:1234/v1/chat/completions", 7, "curl: (7) Failed to connect");
        assert!(msg.contains("http://127.0.0.1:1234"), "{msg}");
        assert!(msg.contains("LM Studio"), "{msg}");
        assert!(msg.contains("lms server start"), "{msg}");
        assert!(!msg.contains("hosted"), "a local URL is not a hosted endpoint: {msg}");
        let other = describe_curl_failure("https://api.example.com/v1/chat/completions", 22, "curl: (22) 401");
        assert!(other.contains("exit 22") && other.contains("401"), "{other}");
        assert!(!other.contains("lms server start"), "an HTTP error is not a connection refusal: {other}");
    }


    #[test]
    #[serial]
    fn run_tailer_kills_registered_children_on_interrupt_and_returns_promptly() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        // No Docker: a real `sleep 100` child is registered through the same `child_registry::register` the spawn
        // site calls.
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::child_registry::reset_for_test();

        let mut fake_dispatch_child = std::process::Command::new("sleep")
            .arg("100")
            .spawn()
            .expect("spawning a real OS child (sleep) for this test");
        let fake_pid = fake_dispatch_child.id();
        darkmux_types::child_registry::register(fake_pid);

        // Fired before the tailer starts, so its first poll already sees it.
        darkmux_types::interrupt::simulate_sigterm_for_test();
        assert!(darkmux_types::interrupt::is_set(), "the simulated SIGTERM must set the flag");

        let out_dir = TempDir::new().unwrap();
        let inactivity_deadline = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600)));
        let started = Instant::now();
        let _summary = run_tailer(
            out_dir.path().to_path_buf(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "coder".to_string(),
            "test-model".to_string(),
            None, // (#2265) profile
            None, // (#2265) finding_sites
            None,
            None,
            // Never set: only the interrupt check may end this loop, so a broken check hangs rather than passes.
            Arc::new(AtomicBool::new(false)),
            inactivity_deadline,
            600,
            None, // (#2794) compactor_model
            None,
            None,
            None, // (#2902) endpoint
            None, // (#2902 step 5) endpoint id
            None, // (#3035) dispatch cap
            None, // (#2902 step 1b) compactor endpoint
            None, // (#2928) live sender
            DispatchStop::new(docker_sandbox("test-container")),
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "the tailer must observe the interrupt and return well within 5s, took {elapsed:?}"
        );

        // Killed by a signal, not a normal exit, which would prove nothing about this path.
        let status = fake_dispatch_child.wait().expect("the killed child must be reapable");
        assert!(
            !status.success(),
            "a `sleep 100` that exits within this test's wall-clock must have been KILLED, not \
             finished naturally"
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.signal(),
                Some(darkmux_types::child_registry::SIGKILL),
                "must die by SIGKILL — the signal `kill_all` sends"
            );
        }

        darkmux_types::child_registry::deregister(fake_pid);
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::child_registry::reset_for_test();
    }

    // (#2131) Killing the `docker run` client's pid does not stop the container (measured live).
    #[test]
    #[serial]
    fn kill_dispatch_sandbox_invokes_docker_kill_with_the_exact_container_name() {
        let dir = TempDir::new().unwrap();
        let record_path = dir.path().join("invoked-with.txt");
        let fake_docker_path = dir.path().join("docker");
        std::fs::write(
            &fake_docker_path,
            format!("#!/bin/sh\necho \"$@\" > {}\n", record_path.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_docker_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_docker_path, perms).unwrap();
        }

        let prev_path = std::env::var("PATH").ok();
        // SAFETY: serialized via #[serial].
        unsafe {
            std::env::set_var(
                "PATH",
                format!("{}:{}", dir.path().display(), prev_path.clone().unwrap_or_default()),
            );
        }

        kill_dispatch_sandbox(&docker_sandbox("darkmux-test-container-2131"));

        // SAFETY: serialized via #[serial].
        unsafe {
            match &prev_path {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
        }

        let recorded = std::fs::read_to_string(&record_path)
            .expect("kill_dispatch_sandbox must have invoked the fake `docker` on PATH");
        assert_eq!(
            recorded.trim(),
            "kill darkmux-test-container-2131",
            "must call `docker kill <exact container name>`, not some other subcommand or a \
             different name"
        );
    }


    fn docker_sandbox(name: &str) -> darkmux_sandbox::SandboxHandle {
        darkmux_sandbox::SandboxHandle { backend: darkmux_sandbox::BackendKind::Docker, id: name.to_string() }
    }

    /// (#2233) No Docker CLI or daemon here: a script on `PATH` stands in for `docker` and records its argv.
    fn install_fake_docker(dir: &TempDir) -> (std::path::PathBuf, Option<String>) {
        let record_path = dir.path().join("invoked-with.txt");
        let fake_docker_path = dir.path().join("docker");
        std::fs::write(
            &fake_docker_path,
            format!("#!/bin/sh\necho \"$@\" >> {}\n", record_path.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_docker_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_docker_path, perms).unwrap();
        }
        // (#2976) Exec once first: macOS's first exec of a fresh executable took 2.4 s to 32 s on a loaded host.
        std::process::Command::new(&fake_docker_path).arg("warm-up").status().unwrap();
        std::fs::remove_file(&record_path).unwrap();
        let prev_path = std::env::var("PATH").ok();
        // SAFETY: every caller is `#[serial]`.
        unsafe {
            std::env::set_var(
                "PATH",
                format!("{}:{}", dir.path().display(), prev_path.clone().unwrap_or_default()),
            );
        }
        (record_path, prev_path)
    }

    fn restore_path(prev_path: Option<String>) {
        // SAFETY: every caller is `#[serial]`.
        unsafe {
            match prev_path {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    #[test]
    #[serial]
    fn a_dispatch_is_stopped_in_the_sandbox_it_started_in() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);
        let name = "darkmux-test-3112-started-in-docker";
        let started = docker_sandbox(name);
        let stop = DispatchStop::new(started.clone());
        let guard = ContainerKillGuard::new(started.clone());
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        // SAFETY: serialized via #[serial].
        unsafe { std::env::set_var("DARKMUX_SANDBOX", "seatbelt") };
        let calls = || std::fs::read_to_string(&record_path).unwrap_or_default().lines().count();
        stop.kill_container();
        let after_stop = calls();
        kill_dispatch_sandbox(&started);
        let after_teardown = calls();
        let _ = probe_container_liveness(&started);
        let after_probe = calls();
        let _ = kill_container_persistently(&started, TEST_BACKOFF);
        let after_watchdog = calls();
        drop(guard);
        let after_guard = calls();
        // SAFETY: serialized via #[serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SANDBOX", v),
                None => std::env::remove_var("DARKMUX_SANDBOX"),
            }
        }
        restore_path(prev_path);
        assert_eq!(after_stop, 1, "the local stop kills in the spawn-time backend");
        assert_eq!(after_teardown, 2, "the teardown kills in the spawn-time backend");
        assert_eq!(after_probe, 3, "the liveness probe asks the spawn-time backend");
        assert_eq!(after_watchdog, after_probe + 1, "the watchdog's persistent kill lands at once in the spawn-time backend");
        assert_eq!(after_guard, after_watchdog + 1, "the kill guard kills in the spawn-time backend");
        let recorded = std::fs::read_to_string(&record_path).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        let kill = format!("kill {name}");
        for (at, why) in [(0, "local stop"), (1, "teardown"), (3, "watchdog"), (4, "kill guard")] {
            assert_eq!(lines[at], kill, "the {why} sends `docker kill` to the container: {recorded}");
        }
        assert!(lines[2].starts_with("ps ") && lines[2].contains(name), "the probe lists it in Docker: {recorded}");
    }

    #[test]
    #[serial]
    fn container_kill_guard_armed_kills_the_container_on_drop() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);

        {
            let _guard = ContainerKillGuard::new(docker_sandbox("darkmux-test-container-2233-armed"));
            // Dropped here with no disarm, as an early `?` return out of the stdin block would leave it.
        }

        restore_path(prev_path);

        let recorded = std::fs::read_to_string(&record_path)
            .expect("an armed guard's Drop must have invoked the fake `docker` on PATH");
        assert_eq!(
            recorded.trim(),
            "kill darkmux-test-container-2233-armed",
            "the guard must stop the container by its deterministic name"
        );
    }

    #[test]
    #[serial]
    fn container_kill_guard_disarmed_does_not_kill_on_drop() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);

        {
            let mut guard =
                ContainerKillGuard::new(docker_sandbox("darkmux-test-container-2233-disarmed"));
            guard.disarm();
        }

        restore_path(prev_path);

        assert!(
            !record_path.exists(),
            "a disarmed guard must not shell out to docker at all — it recorded: {}",
            std::fs::read_to_string(&record_path).unwrap_or_default()
        );
    }

    #[test]
    #[serial]
    fn container_kill_guard_fires_on_panic_unwind() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);

        // Silence the expected panic backtrace so test output stays clean.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(|| {
            let _guard = ContainerKillGuard::new(docker_sandbox("darkmux-test-container-2233-panic"));
            panic!("simulated mid-dispatch panic between spawn and hand-off");
        });
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the closure should have panicked");

        restore_path(prev_path);

        let recorded = std::fs::read_to_string(&record_path)
            .expect("the guard's Drop must run on unwind and invoke the fake `docker`");
        assert_eq!(recorded.trim(), "kill darkmux-test-container-2233-panic");
    }

    /// What the kill guard asks docker to do after a child that prints `stderr` and exits `code`, settled
    /// after the wait or on an early return.
    fn kills_after(stderr: &str, code: i32, early: bool) -> Option<String> {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s\n' "$1" >&2; exit "$2""#, "sh", stderr, &code.to_string()])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut guard = ContainerKillGuard::new(docker_sandbox("darkmux-t-3972"));
            if early {
                guard.settle_early(&mut child);
            } else {
                let out = child.wait_with_output().unwrap();
                guard.settle(&out.status, &String::from_utf8_lossy(&out.stderr));
            }
            assert_eq!(guard.owned().is_some(), guard.armed);
        }
        restore_path(prev_path);
        std::fs::read_to_string(&record_path).ok().map(|s| s.trim().to_string())
    }

    /// Why: #3972.
    #[test]
    #[serial]
    fn a_dispatch_refused_for_a_taken_name_never_kills_the_sandbox_that_holds_it() {
        let taken = "docker: Error response from daemon: Conflict. The container name \"/darkmux-t-3972\" is already in \
                     use by container \"0f1e\". You have to remove (or rename) that container to be able to reuse that name.";
        for early in [false, true] {
            assert_eq!(kills_after(taken, 125, early), None, "early return: {early}");
        }
    }

    /// `docker run` exits 125 too when it loses a container that is still running. Why: #3972.
    #[test]
    #[serial]
    fn a_container_docker_lost_track_of_is_still_killed() {
        for early in [false, true] {
            let killed = kills_after("error waiting for container: unexpected EOF", 125, early);
            assert_eq!(killed.as_deref(), Some("kill darkmux-t-3972"), "early return: {early}");
        }
    }

    // `dispatch()` cannot be driven in-process, so the guard's call sites are pinned in its source.
    #[test]
    fn every_end_of_a_dispatch_settles_its_kill_guard() {
        let src = include_str!("dispatch_internal.rs");
        assert_eq!(src.matches("container_kill_guard.settle(&output.status,").count(), 1, "after the wait");
        assert_eq!(src.matches("container_kill_guard.settle_early(").count(), 2, "the two early returns");
        assert_eq!(src.matches("threads.teardown(launched.container_kill_guard.owned())").count(), 1, "a stop asked for mid-run");
    }

    #[test]
    fn stop_flag_guard_sets_the_flag_on_normal_drop() {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let _guard = StopFlagGuard(Arc::clone(&flag));
        }
        assert!(
            flag.load(Ordering::SeqCst),
            "the guard must set the flag on an ordinary (non-panicking) drop"
        );
    }

    #[test]
    #[serial]
    fn stop_flag_guard_fires_on_panic_unwind() {
        // `#[serial]`: it swaps the process-global panic hook, which a sibling test could restore mid-flight.
        let flag = Arc::new(AtomicBool::new(false));

        // Silence the expected panic backtrace so test output stays clean.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let guard_flag = Arc::clone(&flag);
        let result = std::panic::catch_unwind(move || {
            let _guard = StopFlagGuard(guard_flag);
            panic!("simulated panic after the guarded thread has spawned");
        });
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the closure should have panicked");

        assert!(
            flag.load(Ordering::SeqCst),
            "the guard's Drop must run on unwind and set the flag — a real \
             guarded thread polls this exact flag and would otherwise \
             never learn the dispatch is gone"
        );
    }


    #[test]
    #[serial]
    fn spawn_guarded_tailer_wiring_survives_a_real_thread_spawn() {
        // `#[serial]`: process-global panic hook. No Docker: `run_tailer` only reads a local `out_dir`.
        let dir = TempDir::new().unwrap();
        let out_dir = dir.path().to_path_buf();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let inactivity_deadline = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600)));

        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let handle_holder: Arc<Mutex<Option<thread::JoinHandle<TrajectorySummary>>>> =
            Arc::new(Mutex::new(None));
        let handle_holder_for_closure = Arc::clone(&handle_holder);
        let stop_flag_for_closure = Arc::clone(&stop_flag);
        let inactivity_deadline_for_closure = Arc::clone(&inactivity_deadline);
        let result = std::panic::catch_unwind(move || {
            let (_guard, handle) = spawn_guarded_tailer(
                &stop_flag_for_closure,
                out_dir,
                crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
                "test-role".to_string(),
                "test-model".to_string(),
                None, // (#2265) profile
                None, // (#2265) finding_sites
                None,
                None,
                inactivity_deadline_for_closure,
                600,
                None,
                None, // (#2794) compactor_model
                None,
                None, // (#2902) endpoint
                None, // (#2902 step 5) endpoint id
                None, // (#3035) dispatch cap
                None, // (#2902 step 1b) compactor endpoint
                None, // (#2928) live sender
                DispatchStop::new(docker_sandbox("test-container")),
            );
            *handle_holder_for_closure.lock().unwrap() = Some(handle);
            panic!("simulated panic between the tailer's spawn and dispatch()'s own stores");
        });
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the closure should have panicked");

        assert!(
            stop_flag.load(Ordering::SeqCst),
            "spawn_guarded_tailer's own guard must fire on unwind and set the flag"
        );

        // Bounded wait, not a bare `join()`: without the guard the tailer polls forever and a join would hang the suite.
        let handle = handle_holder.lock().unwrap().take().expect("handle was captured before the panic");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            handle.is_finished(),
            "the real tailer thread spawned by spawn_guarded_tailer must have exited \
             within 3s of the panic — if it is still running, the guard construction \
             inside spawn_guarded_tailer is not actually wired to the thread it spawned"
        );
        let summary = handle.join().expect("the tailer thread itself must not have panicked");
        let _ = summary; // just proving it returned, not inspecting its contents
    }


    #[test]
    #[serial]
    fn spawn_guarded_sampler_wiring_survives_a_real_thread_spawn() {
        // `#[serial]`: process-global panic hook. The sampler's first `stop_flag` check precedes any `lms` or
        // host-probe work, so no Docker or LM Studio is needed.
        let dir = TempDir::new().unwrap();
        let host_out = dir.path().to_path_buf();
        let sampler_stop = Arc::new(AtomicBool::new(false));

        // A local alias, so clippy's `type_complexity` lint stays quiet.
        type SamplerHandleSlot = Arc<
            Mutex<Option<thread::JoinHandle<(HostStats, HostExtras, crate::thermal_governor::ThermalLadderSummary)>>>,
        >;

        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let handle_holder: SamplerHandleSlot = Arc::new(Mutex::new(None));
        let handle_holder_for_closure = Arc::clone(&handle_holder);
        let sampler_stop_for_closure = Arc::clone(&sampler_stop);
        let host_out_for_closure = host_out.clone();
        let result = std::panic::catch_unwind(move || {
            let (_guard, handle) = spawn_guarded_sampler(
                &sampler_stop_for_closure,
                "test-role".to_string(),
                crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
                "test-model".to_string(),
                None,
                None,
                None,
                host_out_for_closure,
                None,
                crate::thermal_governor::ThermalGovernorConfig::from_env().unwrap(),
                None, // (#2902 step 5) no endpoint budget
                DispatchStop::new(docker_sandbox("test-container")),
                true,
            );
            *handle_holder_for_closure.lock().unwrap() = Some(handle);
            panic!("simulated panic between the sampler's spawn and dispatch()'s own stores");
        });
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the closure should have panicked");

        assert!(
            sampler_stop.load(Ordering::SeqCst),
            "spawn_guarded_sampler's own guard must fire on unwind and set the flag"
        );

        // Bounded wait, not a bare `join()`: without the guard the sampler runs forever and a join would hang the suite.
        let handle = handle_holder
            .lock()
            .unwrap()
            .take()
            .expect("handle was captured before the panic");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            handle.is_finished(),
            "the real sampler thread spawned by spawn_guarded_sampler must have exited \
             within 3s of the panic — if it is still running, the guard construction \
             inside spawn_guarded_sampler is not actually wired to the thread it spawned"
        );
        let _ = handle.join().expect("the sampler thread itself must not have panicked");
    }


    #[test]
    #[serial]
    fn spawn_guarded_watchdog_wiring_survives_a_real_thread_spawn() {
        // (#2976) No wall-clock race: once the guard fired, the deadline is expired, so the thread always exits and
        // the cause it reports is the claim. The fake `docker` confirms any kill at once.
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);

        let inactivity_deadline =
            Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600)));
        let watchdog_done = Arc::new(AtomicBool::new(false));
        let watchdog_abandoned = Arc::new(AtomicBool::new(false));
        let timeout_fired = Arc::new(AtomicBool::new(false));
        let kill_disposition = Arc::new(AtomicU8::new(KillDisposition::Unconfirmed.code()));

        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let handle_holder: Arc<Mutex<Option<thread::JoinHandle<WatchdogWake>>>> = Arc::new(Mutex::new(None));
        let handle_holder_for_closure = Arc::clone(&handle_holder);
        let watchdog_abandoned_for_closure = Arc::clone(&watchdog_abandoned);
        let inactivity_deadline_for_closure = Arc::clone(&inactivity_deadline);
        let watchdog_done_for_closure = Arc::clone(&watchdog_done);
        let timeout_fired_for_closure = Arc::clone(&timeout_fired);
        let kill_disposition_for_closure = Arc::clone(&kill_disposition);
        let result = std::panic::catch_unwind(move || {
            let (_guard, handle) = spawn_guarded_watchdog(
                &watchdog_abandoned_for_closure,
                docker_sandbox("darkmux-test-container-2641-watchdog"),
                inactivity_deadline_for_closure,
                watchdog_done_for_closure,
                timeout_fired_for_closure,
                kill_disposition_for_closure,
                600,
            );
            *handle_holder_for_closure.lock().unwrap() = Some(handle);
            panic!("simulated panic between the watchdog's spawn and dispatch()'s own stores");
        });
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the closure should have panicked");

        assert!(
            watchdog_abandoned.load(Ordering::SeqCst),
            "spawn_guarded_watchdog's own guard must fire on unwind and set the flag"
        );
        assert!(
            !watchdog_done.load(Ordering::SeqCst),
            "the guard must NOT set watchdog_done — that flag means 'proven over, skip \
             the kill', which a panic never proves (MUST FIX 2)"
        );

        *inactivity_deadline.lock().unwrap() = Instant::now();

        // The bound is a hang guard, not the claim: it only has to outlast the fake `docker kill` on a loaded host.
        let handle = handle_holder
            .lock()
            .unwrap()
            .take()
            .expect("handle was captured before the panic");
        let hang_bound = Instant::now() + Duration::from_secs(60);
        while !handle.is_finished() && Instant::now() < hang_bound {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            handle.is_finished(),
            "the watchdog thread was still running 60s after its deadline expired: it is \
             stuck in its kill, not waiting on the deadline"
        );
        let wake = handle.join().expect("the watchdog thread itself must not have panicked");
        assert_eq!(
            wake,
            WatchdogWake::Abandoned,
            "the watchdog must wake because the guard fired, not because the inactivity \
             deadline passed: `DeadlineExpired` means the abandonment check inside \
             run_watchdog / spawn_guarded_watchdog is not actually wired"
        );
        assert!(
            !timeout_fired.load(Ordering::SeqCst),
            "an abandonment is not an inactivity timeout and must not be reported as one"
        );

        restore_path(prev_path);

        let recorded = std::fs::read_to_string(&record_path).expect(
            "an abandoned watchdog must still shell out to the fake `docker` — this is the \
             persistent kill MUST FIX 2 requires, not a suppressed one",
        );
        assert_eq!(
            recorded.trim(),
            "kill darkmux-test-container-2641-watchdog",
            "the watchdog's persistent kill must target the exact container name, same as \
             every other kill call site"
        );
    }



    fn install_failing_docker(
        dir: &TempDir,
        ps_stdout: &str,
        ps_exit: u8,
    ) -> (std::path::PathBuf, Option<String>) {
        let record_path = dir.path().join("invoked-with.txt");
        let fake_docker_path = dir.path().join("docker");
        std::fs::write(
            &fake_docker_path,
            format!(
                "#!/bin/sh\n\
                 echo \"$@\" >> {record}\n\
                 case \"$1\" in\n\
                 ps) printf '%s' '{ps_stdout}'; exit {ps_exit} ;;\n\
                 *) echo 'Error response from daemon: dockerd is busy' >&2; exit 1 ;;\n\
                 esac\n",
                record = record_path.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_docker_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_docker_path, perms).unwrap();
        }
        let prev_path = std::env::var("PATH").ok();
        // SAFETY: every caller is `#[serial]`.
        unsafe {
            std::env::set_var(
                "PATH",
                format!("{}:{}", dir.path().display(), prev_path.clone().unwrap_or_default()),
            );
        }
        (record_path, prev_path)
    }

    /// (#2232) Docker 29.1.3 for a container that does not exist, measured live: `ps` exits 0 empty, `kill` exits 1,
    /// `rm -f` exits 0 empty (a real removal echoes the name).
    fn install_absent_container_docker(dir: &TempDir) -> (std::path::PathBuf, Option<String>) {
        let record_path = dir.path().join("invoked-with.txt");
        let fake_docker_path = dir.path().join("docker");
        std::fs::write(
            &fake_docker_path,
            format!(
                "#!/bin/sh\n\
                 echo \"$@\" >> {record}\n\
                 case \"$1\" in\n\
                 ps) exit 0 ;;\n\
                 kill) echo 'Error response from daemon: cannot kill container: no such \
                 container' >&2; exit 1 ;;\n\
                 rm) echo 'Error response from daemon: No such container' >&2; exit 0 ;;\n\
                 *) exit 1 ;;\n\
                 esac\n",
                record = record_path.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_docker_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_docker_path, perms).unwrap();
        }
        let prev_path = std::env::var("PATH").ok();
        // SAFETY: every caller is `#[serial]`.
        unsafe {
            std::env::set_var(
                "PATH",
                format!("{}:{}", dir.path().display(), prev_path.clone().unwrap_or_default()),
            );
        }
        (record_path, prev_path)
    }

    fn install_docker_with_ps_sequence(
        dir: &TempDir,
        first: &str,
        rest: &str,
    ) -> (std::path::PathBuf, Option<String>) {
        let record_path = dir.path().join("invoked-with.txt");
        let probe_count_path = dir.path().join("ps-calls.txt");
        let fake_docker_path = dir.path().join("docker");
        std::fs::write(
            &fake_docker_path,
            format!(
                "#!/bin/sh\n\
                 echo \"$@\" >> {record}\n\
                 case \"$1\" in\n\
                 ps) if [ -f {counter} ]; then printf '%s' '{rest}'; \
                 else echo seen > {counter}; printf '%s' '{first}'; fi; exit 0 ;;\n\
                 *) echo 'Error response from daemon: dockerd is busy' >&2; exit 1 ;;\n\
                 esac\n",
                record = record_path.display(),
                counter = probe_count_path.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_docker_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_docker_path, perms).unwrap();
        }
        let prev_path = std::env::var("PATH").ok();
        // SAFETY: every caller is `#[serial]`.
        unsafe {
            std::env::set_var(
                "PATH",
                format!("{}:{}", dir.path().display(), prev_path.clone().unwrap_or_default()),
            );
        }
        (record_path, prev_path)
    }

    /// 1 ms base backoff: these pin the retry behavior, not the production cadence.
    const TEST_BACKOFF: std::time::Duration = std::time::Duration::from_millis(1);

    #[test]
    #[serial]
    fn kill_container_persistently_retries_and_escalates_when_every_kill_fails() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) =
            install_failing_docker(&dir, "darkmux-test-container-2232-hung\n", 0);

        let outcome = kill_container_persistently(&docker_sandbox("darkmux-test-container-2232-hung"), TEST_BACKOFF);

        restore_path(prev_path);

        let recorded = std::fs::read_to_string(&record_path)
            .expect("the persistent kill must have invoked the fake `docker` on PATH");
        let kills: Vec<&str> = recorded
            .lines()
            .filter(|l| l.starts_with("kill ") || l.starts_with("rm "))
            .collect();
        assert!(
            kills.len() > 1,
            "a failing kill must be RETRIED, not attempted once and abandoned — docker was \
             invoked with: {recorded:?}"
        );
        assert_eq!(
            kills,
            vec![
                "kill darkmux-test-container-2232-hung",
                "kill darkmux-test-container-2232-hung",
                "rm -f darkmux-test-container-2232-hung",
                "rm -f darkmux-test-container-2232-hung",
                "rm -f darkmux-test-container-2232-hung",
            ],
            "the retries must ESCALATE from `docker kill` to `docker rm -f` rather than \
             repeating one verb that is already failing"
        );
        let probes: Vec<&str> = recorded.lines().filter(|l| l.starts_with("ps ")).collect();
        assert!(!probes.is_empty(), "the probe ran: {recorded:?}");
        for probe in probes {
            assert_eq!(probe, "ps --filter name=^darkmux-test-container-2232-hung$ --format {{.Names}}");
        }
        assert_eq!(
            outcome,
            KillOutcome::Unconfirmed {
                attempts: 5,
                last_error: "Error response from daemon: dockerd is busy".to_string(),
            },
            "exhausting the attempts must report an UNCONFIRMED kill carrying docker's own \
             last error, not a silent success"
        );
    }

    #[test]
    #[serial]
    fn kill_container_persistently_gives_up_loudly_not_silently() {
        let gave_up = KillOutcome::Unconfirmed {
            attempts: 5,
            last_error: "Error response from daemon: dockerd is busy".to_string(),
        };
        let warning = gave_up
            .warning(&docker_sandbox("darkmux-test-container-2232-hung"))
            .expect("giving up must produce an operator-facing warning, never silence");
        assert!(
            warning.contains("darkmux-test-container-2232-hung"),
            "the warning must name the container the operator has to deal with: {warning}"
        );
        assert!(
            warning.contains('5'),
            "the warning must say how many attempts were made: {warning}"
        );
        assert!(
            warning.contains("dockerd is busy"),
            "the warning must carry docker's own last error: {warning}"
        );
        assert!(
            warning.to_lowercase().contains("still be running"),
            "the warning must state the consequence — the container may still be alive: \
             {warning}"
        );
        assert_eq!(
            KillOutcome::Confirmed { attempts: 1 }.warning(&docker_sandbox("darkmux-test-container-2232-hung")),
            None,
            "a confirmed kill must NOT warn"
        );
    }

    #[test]
    #[serial]
    fn kill_container_persistently_stops_once_the_container_is_confirmed_gone() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) =
            install_docker_with_ps_sequence(&dir, "darkmux-test-container-2232-gone\n", "");

        let outcome = kill_container_persistently(&docker_sandbox("darkmux-test-container-2232-gone"), TEST_BACKOFF);

        restore_path(prev_path);

        assert_eq!(
            outcome,
            KillOutcome::Confirmed { attempts: 2 },
            "a container SEEN running and then seen gone is confirmed stopped — stop retrying"
        );
        let recorded = std::fs::read_to_string(&record_path).unwrap();
        let kills = recorded.lines().filter(|l| l.starts_with("kill ") || l.starts_with("rm "));
        assert_eq!(
            kills.count(),
            2,
            "two kill attempts: the first probe saw it alive, the second settled it: {recorded:?}"
        );
    }

    #[test]
    #[serial]
    fn kill_container_persistently_fails_closed_when_the_liveness_check_is_unavailable() {
        let dir = TempDir::new().unwrap();
        let (_record_path, prev_path) = install_failing_docker(&dir, "", 1);

        let outcome =
            kill_container_persistently(&docker_sandbox("darkmux-test-container-2232-nodaemon"), TEST_BACKOFF);

        restore_path(prev_path);

        assert!(
            matches!(outcome, KillOutcome::Unconfirmed { attempts: 5, .. }),
            "a FAILED liveness check must not be read as `the container is gone` — it must \
             keep trying and then admit it could not confirm: {outcome:?}"
        );
    }

    #[test]
    #[serial]
    fn kill_container_persistently_does_not_retry_a_kill_that_worked() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);

        let outcome = kill_container_persistently(&docker_sandbox("darkmux-test-container-2232-ok"), TEST_BACKOFF);

        restore_path(prev_path);

        assert_eq!(outcome, KillOutcome::Confirmed { attempts: 1 });
        let recorded = std::fs::read_to_string(&record_path).unwrap();
        assert_eq!(
            recorded.trim(),
            "kill darkmux-test-container-2232-ok",
            "one successful `docker kill` and nothing else: {recorded:?}"
        );
    }

    #[test]
    #[serial]
    fn kill_container_persistently_does_not_confirm_a_container_it_never_saw() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_absent_container_docker(&dir);

        let outcome = kill_container_persistently(&docker_sandbox("darkmux-dispatch-absent-2232"), TEST_BACKOFF);

        restore_path(prev_path);
        let recorded = std::fs::read_to_string(&record_path).unwrap_or_default();

        assert!(
            !matches!(outcome, KillOutcome::Confirmed { .. }),
            "a container the watchdog NEVER SAW must not be reported as confirmed stopped — \
             that retires the watchdog over a container that may be seconds from starting. \
             Got {outcome:?}; docker was invoked with: {recorded:?}"
        );
        let attempts: Vec<&str> = recorded
            .lines()
            .filter(|l| l.starts_with("kill ") || l.starts_with("rm "))
            .collect();
        assert_eq!(
            attempts.len(),
            CONTAINER_KILL_MAX_ATTEMPTS as usize,
            "never having seen the container is not evidence to settle on — the budget must be \
             burned instead: {recorded:?}"
        );
        assert_eq!(
            outcome,
            KillOutcome::Absent { attempts: CONTAINER_KILL_MAX_ATTEMPTS },
            "…and the state must be its own, distinguishable from both a confirmed stop and a \
             container that may still be running"
        );

        let marker = inactivity_timeout_stderr(
            &docker_sandbox("darkmux-dispatch-absent-2232"),
            600,
            builtin_budget_source(),
            outcome.disposition(),
            "boom",
        );
        assert!(
            !marker.contains("was killed by the watchdog"),
            "nothing was killed — the marker must not say one was: {marker}"
        );
        assert!(
            !marker.to_lowercase().contains("still be running and holding"),
            "the alarm is for a container we saw and could not stop, not one we never saw: \
             {marker}"
        );
        assert!(marker.contains("boom"), "the original stderr must be preserved: {marker}");

        let warning = outcome
            .warning(&docker_sandbox("darkmux-dispatch-absent-2232"))
            .expect("a watchdog that found nothing to kill must still say so, never go silent");
        assert!(
            warning.contains("darkmux-dispatch-absent-2232"),
            "the warning must name the container: {warning}"
        );
        assert!(
            !warning.to_lowercase().contains("still be running and holding"),
            "…without the alarming wording reserved for an unconfirmed kill: {warning}"
        );
    }

    #[test]
    #[serial]
    fn kill_container_persistently_stays_alarmed_when_docker_never_answered() {
        let dir = TempDir::new().unwrap();
        let (_record_path, prev_path) = install_failing_docker(&dir, "", 1);

        let outcome = kill_container_persistently(&docker_sandbox("darkmux-test-container-2232-mute"), TEST_BACKOFF);

        restore_path(prev_path);

        assert!(
            matches!(outcome, KillOutcome::Unconfirmed { .. }),
            "an unreachable daemon is not evidence of absence: {outcome:?}"
        );
        let warning = outcome.warning(&docker_sandbox("darkmux-test-container-2232-mute")).unwrap();
        assert!(
            warning.to_lowercase().contains("still be running"),
            "…so the alarm must survive: {warning}"
        );
    }

    #[test]
    #[serial]
    fn a_silent_failure_names_the_step_that_failed() {
        let dir = TempDir::new().unwrap();
        let fake = dir.path().join("docker");
        std::fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prev_path = std::env::var("PATH").ok();
        unsafe { std::env::set_var("PATH", format!("{}:{}", dir.path().display(), prev_path.clone().unwrap_or_default())) };
        let outcome = kill_container_persistently(&docker_sandbox("darkmux-test-container-3581-silent"), TEST_BACKOFF);
        restore_path(prev_path);
        let KillOutcome::Unconfirmed { last_error, .. } = &outcome else { panic!("{outcome:?}") };
        assert_eq!(last_error, "`docker rm -f darkmux-test-container-3581-silent` exited without a message (exit status: 1)");
    }

    fn builtin_budget_source() -> crate::dispatch_internal::InactivityBudgetSource {
        crate::dispatch_internal::InactivityBudgetSource::Resolved(
            darkmux_types::config_access::Source::BuiltIn,
        )
    }

    #[test]
    fn inactivity_timeout_stderr_names_the_knob_that_set_the_budget() {
        let from_cli = inactivity_timeout_stderr(
            &docker_sandbox("darkmux-test-container-2480"),
            45,
            crate::dispatch_internal::InactivityBudgetSource::Cli,
            KillDisposition::Confirmed,
            "boom",
        );
        assert!(
            from_cli.contains("`--timeout`"),
            "a --timeout-set budget must send the operator back to --timeout: {from_cli}"
        );
        assert!(
            from_cli.contains("outranks"),
            "…and say why raising the env var would not have helped: {from_cli}"
        );

        let from_env = inactivity_timeout_stderr(
            &docker_sandbox("darkmux-test-container-2480"),
            1200,
            crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::Env,
            ),
            KillDisposition::Confirmed,
            "boom",
        );
        assert!(
            from_env.contains("came from DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            "an env-set budget must name the env var as the SOURCE, not merely as a \
             remedy: {from_env}"
        );

        let from_config = inactivity_timeout_stderr(
            &docker_sandbox("darkmux-test-container-2480"),
            900,
            crate::dispatch_internal::InactivityBudgetSource::Resolved(
                darkmux_types::config_access::Source::Config,
            ),
            KillDisposition::Confirmed,
            "boom",
        );
        assert!(
            from_config.contains("config.runtime.inactivity_timeout_seconds"),
            "a config-set budget must name the config field: {from_config}"
        );
    }

    #[test]
    fn inactivity_timeout_stderr_admits_when_the_container_was_not_confirmed_stopped() {
        let confirmed = inactivity_timeout_stderr(
            &docker_sandbox("darkmux-test-container-2232-x"),
            600,
            builtin_budget_source(),
            KillDisposition::Confirmed,
            "boom",
        );
        assert!(confirmed.contains(super::INACTIVITY_TIMEOUT_MARKER));
        assert!(confirmed.contains("boom"), "the original stderr must be preserved");
        assert!(
            !confirmed.to_lowercase().contains("could not confirm"),
            "a confirmed kill must not carry the warning: {confirmed}"
        );

        let unconfirmed = inactivity_timeout_stderr(
            &docker_sandbox("darkmux-test-container-2232-x"),
            600,
            builtin_budget_source(),
            KillDisposition::Unconfirmed,
            "boom",
        );
        assert!(unconfirmed.contains(super::INACTIVITY_TIMEOUT_MARKER));
        assert!(unconfirmed.contains("boom"), "the original stderr must be preserved");
        assert!(
            unconfirmed.to_lowercase().contains("could not confirm"),
            "an unconfirmed kill must say so in the operator-visible stderr: {unconfirmed}"
        );
        assert!(
            unconfirmed.contains("darkmux-test-container-2232-x"),
            "…and name the container to check: {unconfirmed}"
        );

        let absent = inactivity_timeout_stderr(
            &docker_sandbox("darkmux-test-container-2232-x"),
            600,
            builtin_budget_source(),
            KillDisposition::Absent,
            "boom",
        );
        assert!(absent.contains(super::INACTIVITY_TIMEOUT_MARKER));
        assert!(absent.contains("boom"), "the original stderr must be preserved");
        assert!(
            !absent.contains("was killed by the watchdog"),
            "a container that was never found was not killed: {absent}"
        );
        assert!(
            !absent.to_lowercase().contains("still be running and holding"),
            "…and does not warrant the unconfirmed-kill alarm either: {absent}"
        );
    }

    #[test]
    #[serial]
    fn watchdog_finalize_kill_publishes_absent_and_warns_when_no_container_was_found() {
        let dir = TempDir::new().unwrap();
        let (_record_path, prev_path) = install_absent_container_docker(&dir);

        // Seeded with `Confirmed`, the value a hardcoded store would leave, so a pass proves the outcome was stored.
        let disposition = super::AtomicU8::new(KillDisposition::Confirmed.code());
        let warning = watchdog_finalize_kill(
            &docker_sandbox("darkmux-dispatch-finalize-absent-2232"),
            TEST_BACKOFF,
            &disposition,
        );

        restore_path(prev_path);

        assert_eq!(
            KillDisposition::from_code(disposition.load(super::Ordering::SeqCst)),
            KillDisposition::Absent,
            "the watchdog must publish what the kill ESTABLISHED — a hardcoded `Confirmed` here \
             makes the timeout marker claim a kill that never happened"
        );
        let warning = warning.expect(
            "a watchdog that found nothing to kill must hand its caller a warning, never \
             silence — giving up quietly is the failure mode #2232 is about",
        );
        assert!(
            warning.contains("darkmux-dispatch-finalize-absent-2232"),
            "the warning must name the container the operator has to deal with: {warning}"
        );
    }

    #[test]
    #[serial]
    fn watchdog_finalize_kill_warns_about_an_on_host_sandbox_in_its_own_words() {
        let sandbox = darkmux_sandbox::SandboxHandle {
            backend: darkmux_sandbox::BackendKind::Seatbelt,
            id: "darkmux-dispatch-finalize-on-host-3581".into(),
        };
        let disposition = AtomicU8::new(0);
        let warning = watchdog_finalize_kill(&sandbox, TEST_BACKOFF, &disposition)
            .expect("a sandbox that was never seen is not a confirmed kill");
        assert!(warning.contains("the `seatbelt` sandbox `darkmux-dispatch-finalize-on-host-3581`"), "{warning}");
        assert!(!warning.contains("container") && !warning.contains("docker"), "{warning}");
    }

    #[test]
    #[serial]
    fn watchdog_finalize_kill_publishes_confirmed_and_stays_quiet_on_a_healthy_kill() {
        let dir = TempDir::new().unwrap();
        let (record_path, prev_path) = install_fake_docker(&dir);

        // Seeded with `Unconfirmed`, the production initial value, so a pass proves the store ran.
        let disposition = super::AtomicU8::new(KillDisposition::Unconfirmed.code());
        let warning =
            watchdog_finalize_kill(&docker_sandbox("darkmux-dispatch-finalize-ok-2232"), TEST_BACKOFF, &disposition);

        restore_path(prev_path);

        assert_eq!(
            KillDisposition::from_code(disposition.load(super::Ordering::SeqCst)),
            KillDisposition::Confirmed,
            "a confirmed kill must be published as one, or the marker under-claims forever"
        );
        assert_eq!(
            warning, None,
            "a confirmed kill must NOT warn — the warning has to stay rare to be read: \
             {warning:?}"
        );
        let recorded = std::fs::read_to_string(&record_path).unwrap();
        assert_eq!(
            recorded.trim(),
            "kill darkmux-dispatch-finalize-ok-2232",
            "and it must still cost exactly one `docker kill`: {recorded:?}"
        );
    }

    #[test]
    fn kill_disposition_survives_the_atomic_round_trip() {
        for d in
            [KillDisposition::Confirmed, KillDisposition::Absent, KillDisposition::Unconfirmed]
        {
            assert_eq!(KillDisposition::from_code(d.code()), d, "round trip for {d:?}");
        }
        assert_eq!(KillDisposition::from_code(0), KillDisposition::Confirmed, "0 is Confirmed");
        // (#2232) Fails closed: no unknown byte decays into `Confirmed`, the only disposition that licenses a kill claim.
        assert_eq!(
            KillDisposition::from_code(7),
            KillDisposition::Unconfirmed,
            "an unexpected code must not be read as a confirmed kill"
        );
    }


    #[serial]
    #[test]
    fn build_machine_scoped_telemetry_record_carries_full_payload_and_interval_no_session_fields() {
        use crate::host_probe::{
            build_machine_scoped_telemetry_record, BatterySample, CpuCluster, HostSampleFull, PowerSample,
            ThermalSample,
        };
        let sample = HostSampleFull {
            cost_ms: 7,
            cpu_pct: Some(42),
            cpu_clusters: Some(vec![CpuCluster {
                name: "Super".into(),
                cores: 6,
                pct: Some(30),
                mhz: Some(4200),
            }]),
            mem_pct: Some(55),
            gpu_pct: Some(12),
            gpu_mhz: Some(500),
            gpu_mem_bytes: Some(1_000_000),
            thermal: Some(ThermalSample { state: "fair".into(), cpu_speed_limit_pct: 90 }),
            power: Some(PowerSample::rails(800.0, 100.0, 0.0)),
            sensors: None,
            battery: Some(BatterySample {
                charge_pct: 64,
                on_ac: false,
                charging: false,
                state: darkmux_flow::payload::ChargeState::Discharging,
                minutes_to_empty: Some(121),
            }),
        };
        let rec = build_machine_scoped_telemetry_record(&sample, 12_345, 5000);
        assert_eq!(rec.action, darkmux_flow::FlowAction::MachineTelemetry);
        assert!(matches!(rec.category, darkmux_flow::Category::Machinery));
        assert_eq!(rec.source, Some(darkmux_flow::FlowSource::Host));
        assert!(rec.mission_id.is_none(), "machine-scoped: no mission context");
        assert!(rec.phase_id.is_none(), "machine-scoped: no phase context");
        assert!(rec.session_id.is_none(), "machine-scoped: no session_id");
        assert!(rec.model.is_none(), "machine-scoped: no model");
        let payload = rec.payload_json();
        assert_eq!(payload["cpu_pct"], 42);
        assert_eq!(payload["mem_pct"], 55);
        assert_eq!(payload["gpu_pct"], 12);
        assert_eq!(payload["gpu_mhz"], 500);
        assert_eq!(payload["sampler_cost_ms"], 7);
        assert_eq!(payload["sampled_at_ms"], 12345);
        assert_eq!(payload["interval_ms"], 5000, "the EFFECTIVE emission cadence rides the payload");
        assert_eq!(payload["thermal"]["state"], "fair");
        assert_eq!(payload["thermal"]["cpu_speed_limit_pct"], 90);
        assert_eq!(payload["power_mw"]["total"], 900);
        assert_eq!(payload["cpu_clusters"][0]["name"], "Super");
        // (#2705) Health is deliberately absent: it rides its own hourly `machine.battery_health` record.
        assert_eq!(payload["battery"]["charge_pct"], 64);
        assert_eq!(payload["battery"]["on_ac"], false);
        assert_eq!(payload["battery"]["minutes_to_empty"], 121);
        assert!(
            payload.get("battery_health").is_none(),
            "health must not ride the 2s telemetry cadence: {payload}"
        );
        assert!(payload.get("context").is_none(), "no record_context merge — this record has no dispatch to key to");
        assert!(
            payload.get("simulated_host_source").is_none(),
            "a real-hardware reading must carry no simulation marker at all: {payload}"
        );
    }


    /// Through the `_with` split: the process-wide provenance is a `OnceLock` that resolves `Real` in every test
    /// process.
    #[test]
    fn machine_scoped_telemetry_stamps_the_scenario_when_the_readings_are_scripted() {
        use crate::host_probe::{build_machine_scoped_telemetry_record_with, HostSampleFull, ThermalSample};
        use crate::host_source::Provenance;
        let sample = HostSampleFull {
            thermal: Some(ThermalSample { state: "critical".into(), cpu_speed_limit_pct: 30 }),
            ..Default::default()
        };
        let scripted = Provenance::Scripted {
            path: "/tmp/critical-breaker.jsonl".to_string(),
            frames: 4,
            span_ms: 90_000,
        };
        let rec = build_machine_scoped_telemetry_record_with(&sample, 12_345, 5000, &scripted);
        let payload = rec.payload_json();
        assert_eq!(
            payload["thermal"]["state"], "critical",
            "the fiction rides the record — which is precisely why it must be marked"
        );
        assert_eq!(
            payload["simulated_host_source"], "/tmp/critical-breaker.jsonl",
            "a scripted machine.telemetry record must name the scenario that produced it: {payload}"
        );

        let real = build_machine_scoped_telemetry_record_with(&sample, 12_345, 5000, &Provenance::Real);
        let real_payload = real.payload_json();
        assert!(
            real_payload.get("simulated_host_source").is_none(),
            "real readings must be stamped with nothing at all, not with a null: {real_payload}"
        );

        let unavailable = build_machine_scoped_telemetry_record_with(
            &sample,
            12_345,
            5000,
            &Provenance::ScriptedUnavailable {
                path: "/nope.jsonl".to_string(),
                error: "No such file".to_string(),
            },
        );
        assert!(
            unavailable.payload_json().get("simulated_host_source").is_none(),
            "nothing is simulated when the scenario failed to load, so nothing may be stamped"
        );
    }

    #[serial_test::serial]
    #[test]
    fn machine_scoped_telemetry_states_the_declared_fleet_mode() {
        use crate::host_probe::{build_machine_scoped_telemetry_record_with, HostSampleFull};
        use crate::host_source::Provenance;
        let cfg = darkmux_types::config::DarkmuxConfig {
            fleet: Some(darkmux_types::config::FleetConfig {
                mode: Some("hub".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let _g = darkmux_types::config_access::set_config_for_test(cfg);
        let rec = build_machine_scoped_telemetry_record_with(&HostSampleFull::default(), 1, 5000, &Provenance::Real);
        assert_eq!(rec.payload_json()["fleet_mode"], "hub");
    }


    #[test]
    fn the_tailers_dispatch_rest_stamps_the_scenario_and_still_forwards_reason_and_state() {
        use crate::host_source::Provenance;
        let event = serde_json::json!({
            "type": "runtime.rest", "seq": 4, "ms": 30_000,
            "reason": "thermal", "state": "critical",
        });
        let scripted = Provenance::Scripted {
            path: "/tmp/critical-breaker.jsonl".to_string(),
            frames: 4,
            span_ms: 90_000,
        };
        let darkmux_trajectory::TrajectoryEvent::Rest(rest) = ev(event) else { panic!("a rest") };
        let p = serde_json::to_value(super::runtime_rest_payload(&rest, 45_000, 3, &scripted)).unwrap();
        assert_eq!(p["ms"], 30_000);
        assert_eq!(p["turn"], 4);
        assert_eq!(p["rest_ms"], 45_000);
        assert_eq!(p["rests"], 3);
        assert_eq!(p["reason"], "thermal");
        assert_eq!(p["state"], "critical");
        assert_eq!(
            p["simulated_host_source"], "/tmp/critical-breaker.jsonl",
            "a rest taken on scripted readings must say so: {p}"
        );

        let plain = serde_json::json!({ "type": "runtime.rest", "seq": 1, "ms": 500 });
        let darkmux_trajectory::TrajectoryEvent::Rest(plain) = ev(plain) else { panic!("a rest") };
        let p = serde_json::to_value(super::runtime_rest_payload(&plain, 500, 1, &Provenance::Real)).unwrap();
        assert_eq!(p["reason"], "turn_delay");
        assert!(p.get("state").is_none(), "no pace-file state on a plain turn delay: {p}");
        assert!(
            p.get("simulated_host_source").is_none(),
            "a real rest carries no marker at all: {p}"
        );
    }


    #[test]
    fn host_derived_payload_names_the_scenario_and_leaves_a_real_reading_unmarked() {
        use crate::host_source::Provenance;
        let scripted = Provenance::Scripted {
            path: "/tmp/critical-breaker.jsonl".to_string(),
            frames: 4,
            span_ms: 90_000,
        };
        let critical = |state: &str| {
            darkmux_flow::Payload::ThermalStopUnresolved(ThermalStopUnresolvedPayload {
                stop_written: false,
                cause: "no_stop_file".to_string(),
                reason: "no STOP file".to_string(),
                state: state.to_string(),
                simulated_host_source: None,
                step_id: None,
                context: None,
            })
        };
        let p = serde_json::to_value(super::host_derived_payload(critical("critical"), &scripted)).unwrap();
        assert_eq!(p["state"], "critical", "the reading still rides the record");
        assert_eq!(
            p["simulated_host_source"], "/tmp/critical-breaker.jsonl",
            "a record built on scripted readings must name the scenario behind it: {p}"
        );

        let real = serde_json::to_value(super::host_derived_payload(critical("critical"), &Provenance::Real)).unwrap();
        assert!(
            real.get("simulated_host_source").is_none(),
            "real readings must be stamped with nothing at all, not with a null: {real}"
        );

        let unavailable = serde_json::to_value(super::host_derived_payload(
            critical("critical"),
            &Provenance::ScriptedUnavailable {
                path: "/nope.jsonl".to_string(),
                error: "No such file".to_string(),
            },
        ))
        .unwrap();
        assert!(
            unavailable.get("simulated_host_source").is_none(),
            "nothing is simulated when the scenario failed to load, so nothing may be stamped"
        );
    }

    #[test]
    fn thermal_stop_unresolved_carries_the_state_and_names_a_scripted_source() {
        use crate::host_source::Provenance;
        let scripted = Provenance::Scripted {
            path: "/tmp/critical-breaker.jsonl".to_string(),
            frames: 4,
            span_ms: 90_000,
        };
        let p = serde_json::to_value(super::thermal_stop_unresolved_payload("missing_context", "no crawl id", "critical", &scripted)).unwrap();
        assert_eq!(p["stop_written"], false);
        assert_eq!(p["cause"], "missing_context");
        assert_eq!(p["reason"], "no crawl id");
        assert_eq!(p["state"], "critical", "the host reading rides the record");
        assert_eq!(
            p["simulated_host_source"], "/tmp/critical-breaker.jsonl",
            "a fabricated `critical` must not read as a real one: {p}"
        );

        let real = serde_json::to_value(super::thermal_stop_unresolved_payload("missing_context", "no crawl id", "critical", &Provenance::Real)).unwrap();
        assert!(
            real.get("simulated_host_source").is_none(),
            "real readings must be stamped with nothing, not with a null: {real}"
        );
    }

    #[test]
    fn battery_pause_unsupported_carries_the_charge_and_names_a_scripted_source() {
        use crate::host_source::Provenance;
        let scripted = Provenance::Scripted {
            path: "/tmp/battery-floor.jsonl".to_string(),
            frames: 2,
            span_ms: 4_000,
        };
        let p = serde_json::to_value(super::battery_pause_unsupported_payload(5, 50, &scripted)).unwrap();
        assert_eq!(p["charge_pct"], 5, "the host reading rides the record");
        assert_eq!(p["floor_pct"], 50);
        assert_eq!(p["paused"], false);
        assert_eq!(p["reason"], crate::power_policy::PACE_REASON);
        assert_eq!(p["policy_field"], crate::power_policy::INFLIGHT_POLICY_FIELD);
        assert!(
            p["detail"].as_str().expect("detail is a string").contains("cannot be resumed"),
            "the record still says WHY it did not pause: {p}"
        );
        assert_eq!(
            p["simulated_host_source"], "/tmp/battery-floor.jsonl",
            "a fabricated low battery must not read as a real one: {p}"
        );

        let real = serde_json::to_value(super::battery_pause_unsupported_payload(5, 50, &Provenance::Real)).unwrap();
        assert!(
            real.get("simulated_host_source").is_none(),
            "real readings must be stamped with nothing, not with a null: {real}"
        );
    }

    #[test]
    fn the_tier5_records_name_the_engine_servers_it_stopped() {
        use darkmux_profiles::ownership::{EjectFailure as Fail, EjectSummary, EjectedServer, ServerEjectSummary};
        let server = |e: &str| EjectedServer { endpoint: e.into(), model: format!("m/{e}"), pid: 42, without_lock: false };
        let servers = ServerEjectSummary {
            stopped: vec![server("tf"), EjectedServer { without_lock: true, ..server("loading") }],
            skipped: vec![server("gone")],
            failed: vec![Fail { identifier: "fl".into(), error: "did not stop".into() }],
            ..Default::default()
        };
        let lms = Ok(EjectSummary { ejected: Vec::new(), user_loaded_count: 0, failed: Vec::new() });
        let records = super::tier5_records(lms, &servers, true);
        let json: Vec<serde_json::Value> = records.iter().map(|p| serde_json::to_value(p).unwrap()).collect();
        let actions: Vec<String> = records.iter().map(|p| p.action().as_str().to_string()).collect();
        assert_eq!(actions, vec!["thermal.tier5_eject", "thermal.tier5_eject_failed"]);
        assert_eq!(
            json[0]["stopped_servers"],
            serde_json::json!([
                {"endpoint": "tf", "model": "m/tf", "pid": 42},
                {"endpoint": "loading", "model": "m/loading", "pid": 42, "without_lock": true}
            ]),
            "{}",
            json[0]
        );
        assert_eq!(json[0]["skipped_servers"], serde_json::json!([{"endpoint": "gone", "model": "m/gone", "pid": 42}]), "{}", json[0]);
        assert_eq!(json[1]["failed_servers"], serde_json::json!([{"identifier": "fl", "error": "did not stop"}]), "{}", json[1]);
        let unlisted = super::tier5_records(Err(anyhow::anyhow!("lms unreachable")), &servers, false);
        let only: Vec<serde_json::Value> = unlisted.iter().map(|p| serde_json::to_value(p).unwrap()).collect();
        assert_eq!(only.len(), 1);
        assert_eq!(only[0]["error"], "lms unreachable");
        assert_eq!(only[0]["stopped_servers"][0]["endpoint"], "tf", "{}", only[0]);
        assert_eq!(only[0]["skipped_servers"][0]["endpoint"], "gone", "{}", only[0]);
    }

    /// `tier5_eject_on_critical` shells out to `lms`, so its emitter wrapper is driven with a collecting closure.
    #[test]
    fn the_tier5_emitter_stamps_every_record_that_passes_through_it() {
        use crate::host_source::Provenance;
        use std::sync::Mutex;
        let collected: Mutex<Vec<(String, serde_json::Value)>> = Mutex::new(Vec::new());
        let sink = |payload: darkmux_flow::Payload| {
            collected
                .lock()
                .expect("not poisoned")
                .push((payload.action().to_string(), serde_json::to_value(&payload).unwrap()));
        };
        let scripted = Provenance::Scripted {
            path: "/tmp/critical-breaker.jsonl".to_string(),
            frames: 1,
            span_ms: 2_000,
        };
        let eject = || {
            darkmux_flow::Payload::ThermalTier5Eject(ThermalTier5EjectPayload {
                reached_checkpoint_boundary: true,
                ejected: Vec::new(),
                user_loaded_count: 0,
                stopped_servers: None,
                skipped_servers: None,
                simulated_host_source: None,
                step_id: None,
                context: None,
            })
        };
        let emit = super::stamping_emitter(&sink, &scripted);
        emit(eject());
        emit(darkmux_flow::Payload::ThermalTier5EjectFailed(ThermalTier5EjectFailedPayload {
            reached_checkpoint_boundary: false,
            failed: None,
            ejected_count: None,
            error: Some("lms unreachable".to_string()),
            failed_servers: None,
            stopped_servers: None,
            skipped_servers: None,
            simulated_host_source: None,
            step_id: None,
            context: None,
        }));

        let seen = collected.lock().expect("not poisoned");
        assert_eq!(seen.len(), 2, "the wrapper must forward every record, not swallow any");
        for (action, payload) in seen.iter() {
            assert_eq!(
                payload["simulated_host_source"], "/tmp/critical-breaker.jsonl",
                "{action} fires ONLY on a literal `critical`, so a scenario file makes it eject \
                 real residents — the record must say the cause was fabricated: {payload}"
            );
        }
        assert_eq!(seen[0].1["user_loaded_count"], 0);
        assert_eq!(seen[1].1["error"], "lms unreachable");
        drop(seen);

        let collected_real: Mutex<Vec<(String, serde_json::Value)>> = Mutex::new(Vec::new());
        let sink_real = |payload: darkmux_flow::Payload| {
            collected_real
                .lock()
                .expect("not poisoned")
                .push((payload.action().to_string(), serde_json::to_value(&payload).unwrap()));
        };
        super::stamping_emitter(&sink_real, &Provenance::Real)(eject());
        let seen = collected_real.lock().expect("not poisoned");
        assert!(
            seen[0].1.get("simulated_host_source").is_none(),
            "a real thermal trip carries no marker at all: {:?}",
            seen[0].1
        );
    }

    /// A source check: the call sites run on a live dispatch's sampler thread. Builders by name, since a count
    /// could be met by a decoy call beside a bare emit.
    #[test]
    fn every_host_derived_record_in_this_module_is_built_by_a_stamping_builder() {
        let src = include_str!("dispatch_internal.rs");
        for (builder, expected, what) in [
            ("thermal_stop_unresolved_payload(", 2, "1 emission site (the breaker and the tier-4 hold share it) + its definition"),
            ("battery_pause_unsupported_payload(", 2, "1 emission site + its definition"),
        ] {
            let n = src.matches(builder).count();
            assert_eq!(
                n, expected,
                "expected {expected} occurrences of `{builder}` ({what}), found {n}. An inline \
                 `json!` at one of these sites is the #2779 defect returning: the record ships \
                 unstamped and the behavioral test above still passes, because it never sees the \
                 call site."
            );
        }
        // The tier5 wrapper is a shadowing binding, not a builder call, so it is pinned by its exact line.
        assert!(
            src.contains("let emit = stamping_emitter(emit, crate::host_source::provenance());"),
            "tier5_eject_on_critical must shadow its `emit` parameter with the stamping wrapper —              without it all three of its records emit unstamped, and the behavioral test above              still passes because it drives the wrapper directly"
        );
    }


    /// A source check: the warning prints from a live dispatch's sampler thread, off a `OnceLock` that resolves
    /// `Real` in any test process.
    #[test]
    fn the_dispatch_prints_the_simulated_source_warning_at_sampler_start() {
        let src = include_str!("dispatch_internal.rs");
        assert!(
            src.contains("crate::host_source::provenance().warning()"),
            "run_telemetry_sampler must render the sampler-start warning off \
             host_source::provenance().warning(), so doctor and the dispatch cannot disagree \
             about what is driving the readings"
        );
    }


    #[test]
    fn dispatch_side_sampler_never_builds_telemetry_process_records() {
        let src = include_str!("dispatch_internal.rs");
        assert!(
            !src.contains("\"telemetry.process\""),
            "the retired telemetry.process action string must not appear in dispatch_internal.rs"
        );
    }


    #[test]
    fn host_window_reaches_the_envelope_with_the_flattened_summary_shape() {
        use crate::host_probe::{HostExtraAt, PowerSample, ThermalSample};
        let extras = crate::host_probe::reduce_host_extras(
            &[
                HostExtraAt {
                    at_ms: 0,
                    power: Some(PowerSample::rails(1000.0, 100.0, 0.0)),
                    thermal: Some(ThermalSample { state: "nominal".into(), cpu_speed_limit_pct: 100 }),
                },
                HostExtraAt {
                    at_ms: 8000,
                    power: Some(PowerSample::rails(3000.0, 100.0, 0.0)),
                    thermal: Some(ThermalSample { state: "serious".into(), cpu_speed_limit_pct: 62 }),
                },
            ],
            Some(2000),
        );
        let stats = super::reduce_host_stats(&worked_samples());
        let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &stats,
        &extras,
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["host_window"]["thermal_worst_state"], "serious");
        assert_eq!(v["host_window"]["min_cpu_speed_limit_pct"], 62);
        // Left-Riemann duty: a gap counts only when its starting sample is non-nominal, so nominal to serious adds 0.
        assert_eq!(v["host_window"]["above_nominal_ms"], 0);
        assert_eq!(v["host_window"]["samples"], 5);
        assert_eq!(v["host_window"]["span_ms"], 8000, "2000ms interval * 4 gaps across 5 samples");
        let total = &v["host_window"]["power_mw_total"];
        // Mean 2100.0; the nearest-rank p95 of two readings is the larger, 3100.
        assert_eq!(total["mean"], 2100.0);
        assert_eq!(total["p95"], 3100);
        assert_eq!(total["max"], 3100);
    }

    #[test]
    fn the_thermal_ladder_numbers_reach_the_envelope_distinctly() {
        let stats = super::reduce_host_stats(&worked_samples());
        let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &stats,
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        Some(crate::thermal_governor::ThermalLadderSummary {
                serious_episodes: 3,
                current_duty_delay_ms: 120_000,
            }),
            None,
    );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["host_window"]["thermal_serious_episodes"], 3,
            "the episode count must reach the envelope: {v}"
        );
        assert_eq!(
            v["host_window"]["thermal_duty_delay_ms"], 120_000,
            "the live ratcheted delay must reach the envelope: {v}"
        );
    }

    #[test]
    fn the_thermal_ladder_numbers_reach_the_flow_record_distinctly() {
        let stats = super::reduce_host_stats(&worked_samples());
        let payload = serde_json::to_value(super::build_dispatch_complete_payload(
            1000,
            "stdout-body",
            "",
            0,
            &super::TrajectorySummary::default(),
            None,
            &stats,
            &no_extras(),
            None,
            Some(crate::thermal_governor::ThermalLadderSummary {
                serious_episodes: 7,
                current_duty_delay_ms: 240_000,
            }),
            None,
        )).unwrap();
        assert_eq!(payload["host_window"]["thermal_serious_episodes"], 7, "{payload}");
        assert_eq!(payload["host_window"]["thermal_duty_delay_ms"], 240_000, "{payload}");
    }

    #[test]
    fn a_lost_thermal_ladder_reads_as_null_not_zero() {
        let stats = super::reduce_host_stats(&worked_samples());
        let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &stats,
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["host_window"]["thermal_serious_episodes"].is_null(), "{v}");
        assert!(v["host_window"]["thermal_duty_delay_ms"].is_null(), "{v}");
    }

    #[test]
    fn an_unsampled_run_omits_host_window_too() {
        let out = super::enrich_envelope_with_summary(
        r#"{"result":"stop"}"#.to_string(),
        "m",
        &super::TrajectorySummary::default(),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v.get("host_window").is_none(), "unsampled must omit host_window, never zero it");
    }


    #[test]
    fn build_dispatch_complete_payload_carries_host_window_on_success() {
        use crate::host_probe::{HostExtraAt, PowerSample, ThermalSample};
        let extras = crate::host_probe::reduce_host_extras(
            &[
                HostExtraAt {
                    at_ms: 0,
                    power: Some(PowerSample::rails(1000.0, 100.0, 0.0)),
                    thermal: Some(ThermalSample { state: "nominal".into(), cpu_speed_limit_pct: 100 }),
                },
                HostExtraAt {
                    at_ms: 8000,
                    power: Some(PowerSample::rails(3000.0, 100.0, 0.0)),
                    thermal: Some(ThermalSample { state: "serious".into(), cpu_speed_limit_pct: 62 }),
                },
            ],
            Some(2000),
        );
        let stats = super::reduce_host_stats(&worked_samples());
        let payload = serde_json::to_value(super::build_dispatch_complete_payload(
            1000,
            "stdout-body",
            "",
            0,
            &super::TrajectorySummary::default(),
            None,
            &stats,
            &extras,
            None,
            None,
            None,
        )).unwrap();
        assert_eq!(
            payload["host_window"]["thermal_worst_state"], "serious",
            "the FLOW RECORD payload must carry host_window, not just the envelope: {payload}"
        );
        assert_eq!(payload["host_window"]["min_cpu_speed_limit_pct"], 62);
        assert_eq!(payload["host_window"]["samples"], 5);
        assert_eq!(payload["wall_ms"], 1000);
        assert_eq!(payload["result_class"], "ok");
        assert!(payload["reasoning_tokens"].is_null());
        assert!(payload["cached_tokens"].is_null());
    }

    #[test]
    fn build_dispatch_complete_payload_carries_reasoning_and_cached_tokens_when_present() {
        let stats = super::reduce_host_stats(&[]);
        let mut summary = super::TrajectorySummary::default();
        // Resumed from a checkpoint at turn 7, so this run's one call is turn 8.
        summary.fold.apply(&ev(serde_json::json!({
            "type": "model.completed", "seq": 8, "finish_reason": "stop",
            "usage": { "prompt_tokens": 100, "completion_tokens": 600, "reasoning_tokens": 500, "cached_tokens": 20 },
        })));
        let payload = serde_json::to_value(super::build_dispatch_complete_payload(
            1000,
            "stdout-body",
            "",
            0,
            &summary,
            None,
            &stats,
            &no_extras(),
            None,
            None,
            None,
        )).unwrap();
        assert_eq!(payload["prompt_tokens"], 100);
        assert_eq!(payload["completion_tokens"], 600);
        assert_eq!(payload["reasoning_tokens"], 500);
        assert_eq!(payload["cached_tokens"], 20);
        assert_eq!(payload["total_turns"], 1);
        for retired in [
            "cumulative_turns",
            "cumulative_compactions",
            "cumulative_prompt_tokens",
            "cumulative_completion_tokens",
        ] {
            assert!(payload.get(retired).is_none(), "{retired} was a second tally: {payload}");
        }
    }

    #[test]
    fn a_dispatch_ended_mid_run_closes_as_an_error_naming_it_with_the_turns_it_finished() {
        let mut summary = super::TrajectorySummary::default();
        for seq in 1..=5 {
            summary.fold.apply(&ev(serde_json::json!({
                "type": "model.completed", "seq": seq, "finish_reason": "tool_calls",
                "usage": { "prompt_tokens": 10, "completion_tokens": 2 },
            })));
        }
        let err = "darkmux-runtime container dispatch interrupted by an operator signal \
                   (SIGINT/SIGTERM/SIGHUP): the container `c` was killed mid-run";
        let (payload, level) = super::ended_mid_run_terminal(err, 4200, &summary, None, None, None);
        assert_eq!(payload.action(), darkmux_flow::FlowAction::DispatchError, "never a completion");
        assert!(matches!(level, darkmux_flow::Level::Error), "{level:?}");
        let payload = serde_json::to_value(payload).unwrap();
        assert_eq!(payload["error"], err, "{payload}");
        assert_eq!(payload["result_class"], "error", "{payload}");
        assert_eq!(payload["total_turns"], 5, "the turns it finished: {payload}");
        assert_eq!(payload["prompt_tokens"], 50, "{payload}");
        assert_eq!(payload["wall_ms"], 4200, "{payload}");
        for absent in ["exit_code", "stdout_chars", "stderr_chars", "stderr_excerpt", "host_window"] {
            assert!(payload.get(absent).is_none_or(|v| v.is_null()), "the container did not finish: {absent} in {payload}");
        }
    }

    /// Source-pinned: both exits need a live container.
    #[test]
    fn both_mid_run_exits_close_their_bookend_with_the_ended_terminal() {
        let full = include_str!("dispatch_internal.rs");
        let src = &full[..full.rfind("mod tests;").unwrap()];
        let ended = &src[src.find("\nfn close_with_error(").unwrap()..];
        let ended = &ended[..ended.find("\n}\n").unwrap()];
        assert!(ended.contains("let err = run.workspace_cleanup.named_in(err);"), "{ended}");
        assert!(ended.contains("ended_mid_run_terminal("), "{ended}");
        assert!(ended.contains("bookend.close(crate::dispatch::build_dispatch_record(\n        level,"), "{ended}");
        for start in [
            "if run_was_killed(&local_stop, output.status.success()) {",
            "let err = anyhow::Error::from(e).context(\"waiting for darkmux-runtime container\");",
        ] {
            let branch = &src[src.find(start).unwrap_or_else(|| panic!("{start}"))..];
            let exit = branch[branch.find("return Err(").unwrap()..].lines().next().unwrap();
            assert!(exit.starts_with("return Err(close_with_error(") && exit.ends_with("err, Some(&trajectory_summary)));"), "{exit}");
        }
    }

    /// Through the real tailer, so neither test reads a hand-built summary that could encode the answer.
    fn complete_payload_after_turns(session: &str, events: &[&str]) -> serde_json::Value {
        let tmp = TempDir::new().unwrap();
        let mut state = super::TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session(session),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        for e in events {
            state.handle_event(e);
        }
        let stats = super::reduce_host_stats(&[]);
        serde_json::to_value(super::build_dispatch_complete_payload(
            1000,
            "",
            "",
            0,
            &state.summary,
            None,
            &stats,
            &no_extras(),
            None,
            None,
            None,
        ))
        .unwrap()
    }

    /// The first turn is a recorded shape (#1444: prompt 9970, completion 128, total 11598); the second reports
    /// no total.
    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record()
    fn build_dispatch_complete_payload_total_tokens_prefers_the_provider_total() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let events = [
            r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","usage":{"prompt_tokens":9970,"completion_tokens":128,"total_tokens":11598}}"#,
            r#"{"type":"model.completed","seq":2,"finish_reason":"stop","usage":{"prompt_tokens":100,"completion_tokens":50}}"#,
        ];
        let payload = complete_payload_after_turns("sess-2903-provider", &events);
        let per_turn_sum: u64 = events
            .iter()
            .map(|e| {
                super::turn_tokens_payload(&mc(serde_json::from_str(e).unwrap()), "coder", "m", "ep", None).total_tokens.unwrap()
            })
            .sum();
        assert_eq!(per_turn_sum, 11598 + 150);
        assert_eq!(payload["total_tokens"], 11598 + 150, "provider total must win over prompt+completion");
        assert_eq!(payload["total_tokens"].as_u64().unwrap(), per_turn_sum, "complete and per-turn records must agree");
        assert_eq!(payload["prompt_tokens"], 9970 + 100);
        assert_eq!(payload["completion_tokens"], 128 + 50);
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record()
    fn build_dispatch_complete_payload_total_tokens_falls_back_to_the_sum() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let payload = complete_payload_after_turns(
            "sess-2903-fallback",
            &[
                r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","usage":{"prompt_tokens":31000,"completion_tokens":1200}}"#,
                r#"{"type":"model.completed","seq":2,"finish_reason":"stop","usage":{"prompt_tokens":400,"completion_tokens":20}}"#,
            ],
        );
        assert_eq!(payload["total_tokens"], 31000 + 1200 + 400 + 20);
    }

    #[test]
    fn build_dispatch_complete_payload_carries_host_window_on_the_error_path_too() {
        use crate::host_probe::{HostExtraAt, PowerSample, ThermalSample};
        let extras = crate::host_probe::reduce_host_extras(
            &[
                HostExtraAt {
                    at_ms: 0,
                    power: Some(PowerSample::rails(500.0, 50.0, 0.0)),
                    thermal: Some(ThermalSample { state: "fair".into(), cpu_speed_limit_pct: 90 }),
                },
                HostExtraAt {
                    at_ms: 2000,
                    power: Some(PowerSample::rails(600.0, 60.0, 0.0)),
                    thermal: Some(ThermalSample { state: "critical".into(), cpu_speed_limit_pct: 40 }),
                },
            ],
            Some(2000),
        );
        let stats = super::reduce_host_stats(&worked_samples());
        let payload = serde_json::to_value(super::build_dispatch_complete_payload(
            500,
            "",
            "boom: container crashed",
            137,
            &super::TrajectorySummary::default(),
            Some("azure/gpt-x"),
            &stats,
            &extras,
            None,
            None,
            None,
        )).unwrap();
        assert_eq!(payload["result_class"], "error");
        assert_eq!(payload["endpoint"], "azure/gpt-x");
        assert_eq!(
            payload["host_window"]["thermal_worst_state"], "critical",
            "the ERROR payload must carry host_window too, not just the success path: {payload}"
        );
        assert!(
            payload["stderr_excerpt"].is_string(),
            "error path must carry a stderr excerpt: {payload}"
        );
    }

    #[test]
    fn build_dispatch_complete_payload_omits_host_window_when_unsampled() {
        let payload = super::build_dispatch_complete_payload(
            10,
            "",
            "",
            0,
            &super::TrajectorySummary::default(),
            None,
            &super::HostStats::default(),
            &no_extras(),
            None,
            None,
            None,
        );
        assert!(
            payload.host_window.is_none(),
            "unsampled must omit host_window on the FLOW RECORD too, never zero it"
        );
    
}

    #[serial]
    #[test]
    fn dispatch_start_payload_carries_tools_requested_or_null() {
        let none = serde_json::to_value(dispatch_start_payload(
            "darkmux-runtime:latest",
            "msg",
            "sys",
            std::path::Path::new("/tmp/ws"),
            false,
            None,
            None,
            None,
            &[],
            &Default::default(),
        ).unwrap()).unwrap();
        assert!(none["tools_requested"].is_null(), "{}", none);
        let names = vec!["read".to_string(), "search".to_string(), "bash".to_string(), "create_finding".to_string()];
        let some = serde_json::to_value(dispatch_start_payload(
            "darkmux-runtime:latest",
            "msg",
            "sys",
            std::path::Path::new("/tmp/ws"),
            false,
            None,
            None,
            Some(&names),
            &[],
            &Default::default(),
        ).unwrap()).unwrap();
        assert_eq!(some["tools_requested"], serde_json::json!(["read", "search", "bash", "create_finding"]));
    }

    #[test]
    fn allowed_tools_crawler_palette_names_create_finding_last() {
        let p = palette(&["read", "exec", "create_finding"], &["edit", "write", "process"]);
        let result = compute_runtime_allowed_tools(&p).expect("non-empty palette → Some");
        assert_eq!(result, vec!["read", "search", "bash", "create_finding"]);
    }

    // (#2268) `loader::builtin_role` reads only the embedded JSON; `load_roles()` would merge
    // the operator's user tier first.
    #[test]
    fn the_builtin_crawler_manifest_reaches_the_runtime_with_create_finding() {
        let crawler = crate::loader::builtin_role("crawler")
            .expect("the embedded crawler manifest parses")
            .expect("the crawler role is a builtin");
        let result = compute_runtime_allowed_tools(&crawler.tool_palette).expect("crawler declares a palette");
        assert_eq!(result, vec!["read", "search", "bash", "create_finding"], "palette: {:?}", crawler.tool_palette);
    }




/// The verbatim `lms ps --json` row for the resident in the failing run.
fn ps_row_2318() -> darkmux_types::LoadedModel {
    darkmux_types::LoadedModel {
        identifier: "darkmux:qwen/qwen3.8-27b".to_string(),
        model: "qwen/qwen3.8-27b".to_string(),
        status: "idle".to_string(),
        size: "16.08 GB".to_string(),
        context: 262144,
        queued: None,
    }
}

fn pm_2318() -> darkmux_types::ProfileModel {
    darkmux_types::ProfileModel {
        id: "qwen/qwen3.8-27b".to_string(),
        n_ctx: Some(262144),
        ..Default::default()
    }
}

#[test]
fn slash_bearing_resident_is_recognized() {
    let row = ps_row_2318();
    assert!(darkmux_gestalt::is_darkmux_owned(&row.identifier));
    assert_eq!(
        darkmux_gestalt::namespaced_identifier("qwen/qwen3.8-27b", None),
        row.identifier
    );
    assert!(crate::dispatch_internal::is_reloadable_target(
        &row.model,
        &row.identifier,
        "qwen/qwen3.8-27b",
        None
    ));
    assert!(crate::dispatch_internal::is_reloadable_target(
        "qwen3.6-35b-a3b-turboquant-mlx",
        "darkmux:qwen3.6-35b-a3b-turboquant-mlx",
        "qwen3.6-35b-a3b-turboquant-mlx",
        None
    ));
}

#[test]
fn planner_reuses_a_slash_bearing_resident() {
    let row = ps_row_2318();
    let resident = darkmux_gestalt::ResidentFact {
        identifier: row.identifier.clone(),
        model_key: row.model.clone(),
        ctx: row.context,
        est_bytes: Some(16_081_678_492),
        parallel: 0,
    };
    let placement = darkmux_gestalt::Placement {
        model_key: "qwen/qwen3.8-27b".to_string(),
        identifier: darkmux_gestalt::namespaced_identifier("qwen/qwen3.8-27b", None),
        min_ctx: 262_144,
        seat: "step:2318".to_string(),
    };
    assert_eq!(
        darkmux_gestalt::decide_residency(&[resident], &placement),
        darkmux_gestalt::ResidencyDecision::Reuse {
            identifier: "darkmux:qwen/qwen3.8-27b".to_string(),
            resident_ctx: 262_144,
        }
    );
}

#[test]
fn identifier_already_resident_classifies_the_real_refusal() {
    assert!(crate::dispatch_internal::identifier_already_resident(
        "`lms load` exited with exit status: 1: Error: A model with identifier \
         darkmux:qwen/qwen3.8-27b already exists."
    ));
    assert!(!crate::dispatch_internal::identifier_already_resident(
        "`lms load` exited with exit status: 1: Error: insufficient memory"
    ));
    assert!(!crate::dispatch_internal::identifier_already_resident(
        "model `qwen/qwen3.8-27b` was not found by LMStudio"
    ));
}

#[test]
#[serial_test::serial]
fn concurrent_siblings_issue_exactly_one_load() {
    use std::sync::{Arc, Mutex};
    let resident: Arc<Mutex<Vec<darkmux_types::LoadedModel>>> = Arc::new(Mutex::new(Vec::new()));
    let loads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pm = pm_2318();
    std::thread::scope(|scope| {
        for _ in 0..6 {
            let resident = Arc::clone(&resident);
            let loads = Arc::clone(&loads);
            let pm = pm.clone();
            scope.spawn(move || {
                crate::dispatch_internal::ensure_model_resident(
                    &pm,
                    &|| resident.lock().unwrap().clone(),
                    &|_| Ok(()),
                    &|_key, identifier, _n_ctx| {
                        loads.lock().unwrap().push(identifier.to_string());
                        // The host admits the first load of an identifier and refuses every later one, as LM Studio did.
                        let mut held = resident.lock().unwrap();
                        if held.iter().any(|m: &darkmux_types::LoadedModel| m.identifier == identifier) {
                            anyhow::bail!(
                                "`lms load` exited with exit status: 1: Error: A model with \
                                 identifier {identifier} already exists."
                            );
                        }
                        // A real load is not instantaneous; the window it opens is the whole bug.
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        held.push(ps_row_2318());
                        Ok(())
                    },
                )
                .expect("every sibling must reach a resident model");
            });
        }
    });
    assert_eq!(
        loads.lock().unwrap().as_slice(),
        &["darkmux:qwen/qwen3.8-27b".to_string()],
        "six concurrent siblings must ATTEMPT exactly ONE load of the shared identifier"
    );
}

#[test]
#[serial_test::serial]
fn already_resident_refusal_recovers_by_reusing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = AtomicUsize::new(0);
    let out = crate::dispatch_internal::ensure_model_resident(
        &pm_2318(),
        &|| {
            // First read: absent (what our thread saw). Later reads: present.
            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                Vec::new()
            } else {
                vec![ps_row_2318()]
            }
        },
        &|_| Ok(()),
        &|_key, identifier, _n_ctx| {
            anyhow::bail!(
                "`lms load` exited with exit status: 1: Error: A model with identifier \
                 {identifier} already exists."
            )
        },
    );
    assert!(out.is_ok(), "expected reuse, got {:?}", out.err().map(|e| format!("{e:#}")));
}

#[test]
#[serial_test::serial]
fn reload_tolerates_a_stale_instance_that_vanished_before_the_unload() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut small = ps_row_2318();
    small.context = 4096;
    let loads = AtomicUsize::new(0);
    let out = crate::dispatch_internal::ensure_model_resident(
        &pm_2318(),
        &|| vec![small.clone()],
        &|id| {
            Err(anyhow::Error::new(darkmux_gestalt::HostError::NotResident {
                identifier: id.to_string(),
            }))
        },
        &|_key, _identifier, _n_ctx| {
            loads.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    assert!(out.is_ok(), "expected the reload to proceed, got {:?}", out.err().map(|e| format!("{e:#}")));
    assert_eq!(loads.load(Ordering::SeqCst), 1, "the load must still run after a benign unload");
}

#[test]
#[serial_test::serial]
fn reload_still_fails_when_the_unload_genuinely_fails() {
    let mut small = ps_row_2318();
    small.context = 4096;
    let out = crate::dispatch_internal::ensure_model_resident(
        &pm_2318(),
        &|| vec![small.clone()],
        &|_| anyhow::bail!("lms unload failed: device busy"),
        &|_key, _identifier, _n_ctx| Ok(()),
    );
    let err = format!("{:#}", out.expect_err("a stuck unload must fail the preflight"));
    assert!(err.contains("device busy"), "got: {err}");
}

#[test]
#[serial_test::serial]
fn already_resident_refusal_at_a_smaller_ctx_still_errors() {
    // The first read is absent, so the re-probe after the refused load returns the small resident; a closure
    // that always returns empty would take the `None` arm instead.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut small = ps_row_2318();
    small.context = 4096;
    let reads = AtomicUsize::new(0);
    let out = crate::dispatch_internal::ensure_model_resident(
        &pm_2318(),
        &|| {
            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                Vec::new()
            } else {
                vec![small.clone()]
            }
        },
        &|_| Ok(()),
        &|_key, identifier, _n_ctx| {
            anyhow::bail!(
                "`lms load` exited with exit status: 1: Error: A model with identifier \
                 {identifier} already exists."
            )
        },
    );
    let err = format!("{:#}", out.expect_err("a refused load with no usable resident must error"));
    assert!(err.contains("#2318"), "message must name this class, got: {err}");
    assert!(!err.contains("#1139"), "must stop citing #1139 for this case, got: {err}");
    // Naming both numbers proves this arm ran: only it has a resident whose context it can report.
    assert!(err.contains("4096"), "message must name the resident's context, got: {err}");
    assert!(err.contains("262144"), "message must name the declared n_ctx, got: {err}");
}

fn refuse_taken(identifier: &str) -> anyhow::Result<()> {
    anyhow::bail!("`lms load` exited with exit status: 1: Error: A model with identifier {identifier} already exists.")
}

#[test]
#[serial_test::serial]
fn a_variant_id_second_dispatch_reuses_its_own_load() {
    let pm = darkmux_types::ProfileModel {
        id: "qwen/qwen3.8-27b@4bit".to_string(),
        n_ctx: Some(262144),
        ..Default::default()
    };
    let row = resident("darkmux:qwen/qwen3.8-27b@4bit", "qwen/qwen3.8-27b", 262144);
    let loads = std::sync::atomic::AtomicUsize::new(0);
    let out = crate::dispatch_internal::ensure_model_resident(&pm, &|| vec![row.clone()], &|_| Ok(()), &|_, id, _| {
        loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        refuse_taken(id)
    });
    assert!(out.is_ok(), "expected reuse, got {:?}", out.err().map(|e| format!("{e:#}")));
    assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 0, "no load for a resident darkmux instance");
}

fn taken_opt_out_error(held: darkmux_types::LoadedModel) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let pm = darkmux_types::ProfileModel {
        id: "qwen".to_string(),
        n_ctx: Some(32768),
        identifier: Some("my-qwen".to_string()),
        ..Default::default()
    };
    let reads = AtomicUsize::new(0);
    let out = crate::dispatch_internal::ensure_model_resident(
        &pm,
        &|| if reads.fetch_add(1, Ordering::SeqCst) == 0 { Vec::new() } else { vec![held.clone()] },
        &|_| Ok(()),
        &|_, id, _| refuse_taken(id),
    );
    format!("{:#}", out.expect_err("a refused load with no usable resident must error"))
}

#[test]
#[serial_test::serial]
fn an_identifier_taken_remedy_never_points_eject_at_a_bare_identifier() {
    for held in [resident("my-qwen", "qwen", 4096), resident("my-qwen", "phi-4", 262144)] {
        let err = taken_opt_out_error(held);
        assert!(!err.contains("machine eject"), "eject cannot reach `my-qwen`: {err}");
        assert!(err.contains("lms unload my-qwen"), "names the command that frees it: {err}");
        assert!(err.contains("darkmux:"), "offers a namespaced identifier: {err}");
    }
}

#[test]
#[serial_test::serial]
fn an_identifier_taken_remedy_names_the_other_model_holding_it() {
    let err = taken_opt_out_error(resident("my-qwen", "phi-4", 262144));
    assert!(err.contains("phi-4"), "names the model holding the identifier: {err}");
    assert!(!err.contains("listed no resident"), "the probe did list it: {err}");
}

#[test]
fn an_identifier_taken_remedy_keeps_eject_for_a_darkmux_identifier() {
    let hint = crate::dispatch_internal::free_identifier_hint("darkmux:qwen");
    assert!(hint.contains("darkmux machine eject"), "{hint}");
}

    #[test]
    #[serial_test::serial]
    fn a_compaction_record_names_the_compactor_not_the_specialist() {
        // Pin both tiers: the record path follows `DARKMUX_FLOWS_DIR` when set, whatever `DARKMUX_HOME` says.
        let home = tempfile::tempdir().unwrap();
        let flows_dir = tempfile::tempdir().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }

        let tmp = tempfile::tempdir().unwrap();
        let traj_path = tmp.path().join("trajectory.jsonl");
        let shared = Arc::new(Mutex::new(Instant::now()));
        let mut state = TailerState::new(
            traj_path.clone(),
            crate::test_session("test-session"), darkmux_types::execution_id::ExecutionId::mint(),
            "coder".into(),
            "darkmux:qwen3.6-35b-a3b".into(),
            Arc::clone(&shared),
            600,
        )
        .with_compactor_model(Some("darkmux:qwen3-4b-instruct-2507".into()));

        let mut f = std::fs::File::create(&traj_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"compaction","seq":1,"generation":1,"before_messages":40,"after_messages":7,"summary_chars":1500,"tokens_before":38446,"tokens_after":18155}}"#
        )
        .unwrap();
        drop(f);
        state.poll_and_emit();

        let flows = flows_dir.path().to_path_buf();
        let mut found = None;
        if let Ok(entries) = std::fs::read_dir(&flows) {
            for e in entries.flatten() {
                for line in std::fs::read_to_string(e.path()).unwrap_or_default().lines() {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    if v.get("action").and_then(|a| a.as_str()) == Some("dispatch.compaction") {
                        found = Some(v);
                    }
                }
            }
        }
        unsafe {
            match prev {
                Some(p) => std::env::set_var("DARKMUX_HOME", p),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(p) => std::env::set_var("DARKMUX_FLOWS_DIR", p),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        let rec = found.expect("a dispatch.compaction record must be emitted");
        let payload = rec.get("payload").cloned().unwrap_or(serde_json::Value::Null);
        assert_eq!(
            payload.get("compactor_model").and_then(|v| v.as_str()),
            Some("darkmux:qwen3-4b-instruct-2507"),
            "the record must name the UTILITY model that performed the compaction: {rec}"
        );
        assert_eq!(
            payload.get("parent_model").and_then(|v| v.as_str()),
            Some("darkmux:qwen3.6-35b-a3b"),
            "and must still carry the parent execution's model, so nothing is lost: {rec}"
        );
        assert_ne!(
            payload.get("compactor_model"),
            payload.get("parent_model"),
            "the whole point is that these are two different models"
        );
    }


    #[test]
    #[serial]
    fn a_turn_record_carries_the_turns_summed_generation_time() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-gen"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        // Turn 1: an 8.0 s stream cut at the per-call cap, then a 6.2 s stream that ends the turn.
        state.handle_event(r#"{"type":"model.streaming.start","seq":1,"ts":1000}"#);
        state.handle_event(r#"{"type":"model.streaming.end","seq":1,"ts":9000}"#);
        state.handle_event(r#"{"type":"model.completed","seq":1,"finish_reason":"length","usage":{"completion_tokens":32000}}"#);
        state.handle_event(r#"{"type":"model.streaming.start","seq":1,"ts":10000}"#);
        state.handle_event(r#"{"type":"model.streaming.end","seq":1,"ts":16200}"#);
        state.handle_event(r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","usage":{"completion_tokens":900}}"#);
        // Turn 2: one 1.3 s stream.
        state.handle_event(r#"{"type":"model.streaming.start","seq":2,"ts":20000}"#);
        state.handle_event(r#"{"type":"model.streaming.end","seq":2,"ts":21300}"#);
        state.handle_event(r#"{"type":"model.completed","seq":2,"finish_reason":"stop","usage":{"completion_tokens":64}}"#);
        // Turn 3: no stream events at all (an older runtime), so no field.
        state.handle_event(r#"{"type":"model.completed","seq":3,"finish_reason":"stop","usage":{"completion_tokens":5}}"#);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-gen"));
        let turns: Vec<&serde_json::Value> =
            records.iter().filter(|v| v["action"] == "dispatch.turn").collect();
        assert_eq!(turns.len(), 3, "one record per logical turn; got {turns:?}");
        assert_eq!(turns[0]["payload"]["turn_seq"], 1);
        assert_eq!(turns[0]["payload"]["generation_ms"], 14200, "8.0 s + 6.2 s");
        assert_eq!(turns[1]["payload"]["generation_ms"], 1300);
        assert!(
            turns[2]["payload"].get("generation_ms").is_none(),
            "no streams recorded is absent, not a zero; got {:?}",
            turns[2]
        );
    }

    #[test]
    #[serial]
    fn a_salvaged_turn_gets_its_turn_record_naming_the_running_calls() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-salvage"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        // Turn 1: a continuation whose cut-off call is discarded, then the salvaged call that runs `read` and drops a
        // truncated `edit`.
        state.handle_event(r#"{"type":"model.completed","seq":1,"finish_reason":"length","calls_planned":true,"tool_calls":[{"name":"read","arguments_chars":9,"path":"a.rs","runs":false}],"usage":{"completion_tokens":32000}}"#);
        state.handle_event(r#"{"type":"model.completed","seq":1,"finish_reason":"length","calls_planned":true,"tool_calls":[{"name":"read","arguments_chars":20,"path":"src/lib.rs"},{"name":"edit","arguments_chars":7,"runs":false}],"usage":{"completion_tokens":8000}}"#);
        state.handle_event(r#"{"type":"model.completed","seq":2,"finish_reason":"stop","usage":{"completion_tokens":64}}"#);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-salvage"));
        let turns: Vec<&serde_json::Value> =
            records.iter().filter(|v| v["action"] == "dispatch.turn").collect();
        assert_eq!(turns.len(), 2, "one record per logical turn, the salvaged one included; got {turns:?}");
        let salvaged = &turns[0]["payload"];
        assert_eq!(salvaged["turn_seq"], 1);
        assert_eq!(salvaged["finish_reason"], "length", "the raw reason is kept");
        assert_eq!(salvaged["tool_names"], serde_json::json!(["read"]), "only the call that runs");
        assert_eq!(salvaged["tool_paths"], serde_json::json!(["src/lib.rs"]));
        assert_eq!(turns[1]["payload"]["turn_seq"], 2);
    }

    #[test]
    #[serial]
    fn a_turns_model_time_never_leaks_into_another_turn() {
        let tmp = TempDir::new().unwrap();
        // SAFETY: serialized via `#[serial]`; no concurrent env reader.
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-leak"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        );
        // A start for seq 4 closed by an end naming seq 5: counts for neither.
        state.handle_event(r#"{"type":"model.streaming.start","seq":4,"ts":1000}"#);
        state.handle_event(r#"{"type":"model.streaming.end","seq":5,"ts":3000}"#);
        state.handle_event(r#"{"type":"model.completed","seq":5,"finish_reason":"stop","usage":{"completion_tokens":1}}"#);
        // Seq 6: 2.0 s, reported once; the same seq completing again carries nothing.
        state.handle_event(r#"{"type":"model.streaming.start","seq":6,"ts":10000}"#);
        state.handle_event(r#"{"type":"model.streaming.end","seq":6,"ts":12000}"#);
        state.handle_event(r#"{"type":"model.completed","seq":6,"finish_reason":"stop","usage":{"completion_tokens":1}}"#);
        state.handle_event(r#"{"type":"model.completed","seq":6,"finish_reason":"stop","usage":{"completion_tokens":1}}"#);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-leak"));
        let times: Vec<(serde_json::Value, Option<serde_json::Value>)> = records
            .iter()
            .filter(|v| v["action"] == "dispatch.turn")
            .map(|v| (v["payload"]["turn_seq"].clone(), v["payload"].get("generation_ms").cloned()))
            .collect();
        assert_eq!(
            times,
            vec![
                (serde_json::json!(5), None),
                (serde_json::json!(6), Some(serde_json::json!(2000))),
                (serde_json::json!(6), None),
            ],
            "got {times:?}"
        );
    }


    #[test]
    #[serial]
    fn usage_conformance_container_turn() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-usage-turn"),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        )
        .with_endpoint(Some("http://h:1234/v1".into()));
        state.handle_event(
            r#"{"type":"model.completed","seq":2,"finish_reason":"stop","usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":130}}"#,
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-usage-turn"));
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::Turn, "container turn");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "darkmux:qwen3.6");
        assert_eq!(p["endpoint"], "http://h:1234/v1");
        assert_eq!(p["turn_seq"], 2);
        assert_eq!(p["total_tokens"], 130);
        assert_eq!(p["token_source"], "provider");
        assert!(p.get("reported_model").is_none(), "the event named no model: {p}");
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record(); DARKMUX_FLOWS_DIR tempdir
    fn usage_conformance_container_turn_stamps_the_endpoint_id() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-usage-epid"),
            "coder".into(),
            "gpt-hosted".into(),
        )
        .with_endpoint(Some("azure:gpt-hosted".into()))
        .with_endpoint_id(Some("azure".into()));
        state.handle_event(
            r#"{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}"#,
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let records = drain_flow_records_for_session(tmp.path(), &crate::test_session("sess-usage-epid"));
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::Turn, "container turn (named)");
        assert_eq!(rec["payload"]["endpoint_id"], "azure", "{rec}");
    }

    #[test]
    #[serial]
    fn container_turns_settle_into_the_dispatch_cap_and_warn_once_at_the_crossing() {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let cap = std::sync::Mutex::new(crate::dispatch_budget::DispatchBudget::new(Some(10), darkmux_types::BudgetPolicy::Warn));
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session("sess-dispatch-cap"),
            "coder".into(),
            "m".into(),
        )
        .with_dispatch_cap(Some(cap));
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        crate::budget::with_test_env(env.clone(), || {
            state.handle_event(
                r#"{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}"#,
            );
            assert!(env.actions().is_empty(), "6 of 10: no breach yet: {:?}", env.actions());
            state.handle_event(r#"{"type":"model.completed","seq":2,"finish_reason":"stop"}"#);
            state.handle_event(
                r#"{"type":"model.completed","seq":3,"finish_reason":"stop","usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}"#,
            );
        });
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn], "one warning, at the crossing");
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!((w["spent"].as_u64(), w["limit"].as_u64()), (Some(32_006), Some(10)), "the turn with no usage costs the runtime's default cap (#3991): {w}");
    }

    #[test]
    fn the_tailer_endpoint_id_is_the_hosted_brains_registry_id() {
        let mut pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", None, serde_json::json!({"url": "https://h.example/v1"}));
        pm.endpoint.as_mut().unwrap().source = darkmux_types::EndpointSource::Inline;
        let inline = crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap();
        assert_eq!(tailer_endpoint_id(Some(&inline)), None, "an endpoint with no registry id has none");
        pm.endpoint.as_mut().unwrap().source = darkmux_types::EndpointSource::Named("azure".into());
        let named = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        assert_eq!(tailer_endpoint_id(Some(&named)).as_deref(), Some("azure"));
        assert_eq!(tailer_endpoint_id(None), None, "a local brain");
    }

    /// Top-level comma-separated arguments of the call whose `(` is at `open`; comments already stripped.
    fn call_args(src: &str, open: usize) -> Vec<String> {
        let (mut depth, mut cur, mut out) = (0i32, String::new(), Vec::new());
        for ch in src[open..].chars() {
            match ch {
                '(' | '[' | '{' => {
                    depth += 1;
                    if depth == 1 {
                        continue;
                    }
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        if !cur.trim().is_empty() {
                            out.push(cur.trim().to_string());
                        }
                        return out;
                    }
                }
                ',' if depth == 1 => {
                    out.push(cur.trim().to_string());
                    cur.clear();
                    continue;
                }
                _ => {}
            }
            cur.push(ch);
        }
        out
    }

    #[test]
    fn dispatch_passes_the_endpoint_id_to_the_tailer() {
        let src: String = include_str!("dispatch_internal.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let sig = src.find("fn spawn_guarded_tailer(").expect("signature") + "fn spawn_guarded_tailer".len();
        let params: Vec<String> =
            call_args(&src, sig).iter().map(|p| p.split(':').next().unwrap().trim().to_string()).collect();
        let at = params.iter().position(|p| p == "endpoint_id").expect("an endpoint_id parameter");
        let call = src.find("spawn_guarded_tailer(\n        &stop_flag,").expect("dispatch()'s call") + "spawn_guarded_tailer".len();
        let args = call_args(&src, call);
        assert_eq!(args.len(), params.len(), "{args:#?}");
        assert_eq!(args[at], "tailer_endpoint_id(limits_pm)", "{args:#?}");
        assert_eq!(args[at + 1], "dispatch_cap_for(limits_pm)?", "the dispatch cap rides beside the endpoint id: {args:#?}");
    }

    #[test]
    #[serial]
    fn dispatch_unmanaged_stamps_the_endpoint_id_and_settles_the_reply() {
        let (base_url, rx) = one_shot_http_mock(
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":6,"completion_tokens":3,"total_tokens":9}}"#,
        );
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_REDIS_URL"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            std::env::remove_var("DARKMUX_REDIS_URL");
        }
        let session = format!("budget-epid-remote-{}", std::process::id());
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&session);
        opts.phase_id = None;
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "gpt-remote",
            None,
            serde_json::json!({"url": base_url, "limits": {"tokens_per_dispatch": 5}}),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let result = crate::budget::with_test_env(env.clone(), || {
            dispatch_unmanaged(
                &opts, &darkmux_types::execution_id::ExecutionId::mint(),
                "system prompt",
                &Default::default(),
                &crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap(), true,
            )
        });
        let records = drain_flow_records_for_session(flows_dir.path(), &crate::test_session(&session));
        unsafe {
            for (k, v) in keys.iter().zip(prev) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        result.expect("the mock answers");
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the endpoint was called");
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::SingleShot, "dispatch_unmanaged (named)");
        assert_eq!(rec["payload"]["endpoint_id"], "azure", "{rec}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn]);
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!((w["scope"].as_str(), w["spent"].as_u64(), w["limit"].as_u64()), (Some("dispatch"), Some(9), Some(5)), "{w}");
    }

    #[test]
    #[serial]
    fn dispatch_local_single_shot_settles_a_managed_endpoints_dispatch_cap() {
        let (base_url, rx) = one_shot_http_mock(
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":6,"completion_tokens":3,"total_tokens":9}}"#,
        );
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_REDIS_URL"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            std::env::remove_var("DARKMUX_REDIS_URL");
        }
        let pf = home.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"local":{"models":[{"id":"m","n_ctx":8192,"endpoint":"lms"}]}},
                "endpoints":{"lms":{"managed":"lmstudio","limits":{"tokens_per_dispatch":5}}},
                "default_profile":"local"}"#,
        )
        .unwrap();
        let session = format!("budget-managed-local-{}", std::process::id());
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&session);
        opts.phase_id = None;
        opts.config_path = Some(pf.to_str().unwrap().to_string());
        opts.model_base_url_override = Some(base_url);
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let result = crate::budget::with_test_env(env.clone(), || dispatch_local_single_shot(opts));
        let records = drain_flow_records_for_session(flows_dir.path(), &crate::test_session(&session));
        unsafe {
            for (k, v) in keys.iter().zip(prev) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        result.expect("the mock answers");
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the endpoint was called");
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::SingleShot, "local single-shot (managed)");
        assert_eq!(rec["payload"]["endpoint_id"], "lms", "{rec}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn]);
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!((w["spent"].as_u64(), w["limit"].as_u64()), (Some(9), Some(5)), "{w}");
    }

    #[test]
    #[serial]
    fn a_managed_single_shot_that_reports_no_usage_is_charged_the_granted_cap() {
        let (base_url, _rx) = one_shot_http_mock(r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_REDIS_URL"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            std::env::remove_var("DARKMUX_REDIS_URL");
        }
        let pf = home.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"local":{"models":[{"id":"m","n_ctx":8192,"endpoint":"lms"}]}},
                "endpoints":{"lms":{"managed":"lmstudio","limits":{"tokens_per_dispatch":5}}},
                "default_profile":"local"}"#,
        )
        .unwrap();
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&format!("budget-nousage-{}", std::process::id()));
        opts.phase_id = None;
        opts.config_path = Some(pf.to_str().unwrap().to_string());
        opts.model_base_url_override = Some(base_url);
        opts.max_completion_tokens = Some(300);
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let result = crate::budget::with_test_env(env.clone(), || dispatch_local_single_shot(opts));
        unsafe {
            for (k, v) in keys.iter().zip(prev) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        result.expect("the mock answers");
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert!(w["spent"].as_u64().unwrap() > 300, "the granted cap plus the prompt, never 0: {w}");
    }

    #[test]
    #[serial]
    fn dispatch_unmanaged_failure_terminal_carries_error_wall_and_endpoint() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/chat/completions");
            then.status(500).body("upstream exploded");
        });
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_REDIS_URL"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            std::env::remove_var("DARKMUX_REDIS_URL");
        }
        let session = format!("remote-error-terminal-{}", std::process::id());
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&session);
        opts.phase_id = None;
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "gpt-remote",
            None,
            serde_json::json!({"url": format!("{}/v1", server.base_url())}),
        );
        let result = dispatch_unmanaged(
            &opts,
            &darkmux_types::execution_id::ExecutionId::mint(),
            "system prompt",
            &Default::default(),
            &crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap(), true,
        );
        let records = drain_flow_records_for_session(flows_dir.path(), &crate::test_session(&session));
        unsafe {
            for (k, v) in keys.iter().zip(prev) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        let err = result.expect_err("a 500 fails the dispatch");
        let terminals: Vec<&serde_json::Value> = records.iter().filter(|r| r["action"] == "dispatch.error").collect();
        assert_eq!(terminals.len(), 1, "exactly one error terminal: {records:#?}");
        let p = &terminals[0]["payload"];
        assert_eq!(p["error"], err.to_string(), "the terminal carries the error the caller got: {p}");
        assert!(p["error"].as_str().is_some_and(|e| !e.is_empty() && e != "aborted"), "{p}");
        assert!(p["wall_ms"].is_u64(), "the call's wall time is recorded: {p}");
        let start = records.iter().find(|r| r["action"] == "dispatch.start").expect("a start bookend");
        assert!(p["endpoint"].as_str().is_some_and(|e| e.contains("127.0.0.1")), "{p}");
        assert_eq!(p["endpoint"], start["payload"]["endpoint"], "the terminal names the endpoint the start named");
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum CapEntry {
        Unmanaged,
        /// `dispatch()`, routed to the hosted one-call path.
        Dispatch,
        /// `dispatch_local_single_shot` (radio's answering seat) on a local model.
        RadioLocal,
        /// `dispatch_local_single_shot` on a profile that routes it hosted.
        RadioHosted,
    }

    struct CapRun {
        result: Result<DispatchResult>,
        records: Vec<serde_json::Value>,
        env: std::rc::Rc<crate::budget::tests::FakeEnv>,
    }

    /// Every hosted endpoint carries a 5-token `tokens_per_dispatch`, so a settle shows as a warn.
    fn single_shot_against(body: &'static str, entry: CapEntry, cap: Option<u32>, lab: bool, remote: bool) -> CapRun {
        let (base_url, _rx) = one_shot_http_mock(body);
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_REDIS_URL"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            std::env::remove_var("DARKMUX_REDIS_URL");
        }
        let session = format!("single-shot-cap-{entry:?}-{}", std::process::id());
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string(); // built-in, tool-less
        opts.session = crate::test_session(&session);
        opts.phase_id = None;
        opts.max_completion_tokens = cap;
        opts.lab_inputs = lab.then_some(crate::dispatch::LabInputs::Builtin);
        opts.remote_origin = remote.then(|| "peer".to_string());
        let pf = home.path().join("profiles.json");
        let registry = match entry {
            CapEntry::RadioLocal => r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8192,"endpoint":"lms"}]}},
                "endpoints":{"lms":{"managed":"lmstudio"}},"default_profile":"p"}"#
                .to_string(),
            _ => format!(
                r#"{{"profiles":{{"p":{{"models":[{{"id":"gpt-remote","n_ctx":100000,"endpoint":"mock"}}]}}}},
                "endpoints":{{"mock":{{"url":"{base_url}","limits":{{"tokens_per_dispatch":5}}}}}},"default_profile":"p"}}"#
            ),
        };
        std::fs::write(&pf, registry).unwrap();
        opts.config_path = Some(pf.to_str().unwrap().to_string());
        if entry == CapEntry::RadioLocal {
            opts.model_base_url_override = Some(base_url.clone());
        }
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let result = crate::budget::with_test_env(env.clone(), || match entry {
            CapEntry::Unmanaged => {
                let pm = darkmux_types::ProfileModel::hosted_for_test(
                    "gpt-remote",
                    None,
                    serde_json::json!({"url": base_url, "limits": {"tokens_per_dispatch": 5}}),
                );
                let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
                dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &target, true)
            }
            CapEntry::Dispatch => crate::dispatch::dispatch(opts),
            CapEntry::RadioLocal | CapEntry::RadioHosted => dispatch_local_single_shot(opts),
        });
        let records = drain_flow_records_for_session(flows_dir.path(), &crate::test_session(&session));
        unsafe {
            for (k, v) in keys.iter().zip(prev) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        CapRun { result, records, env }
    }

    const CAP_HIT_EMPTY: &str = r#"{"choices":[{"message":{"content":"","reasoning":"thinking..."},"finish_reason":"length"}],"usage":{"prompt_tokens":900,"completion_tokens":4096,"total_tokens":4996}}"#;

    fn assert_failed_at_cap(run: CapRun, what: &str) -> String {
        let msg = run.result.expect_err(&format!("{what}: an empty answer at the cap fails the dispatch")).to_string();
        let actions: Vec<&str> = run.records.iter().filter_map(|r| r["action"].as_str()).collect();
        assert!(!actions.contains(&"dispatch.complete"), "{what}: {actions:?}");
        let terminals: Vec<&serde_json::Value> = run.records.iter().filter(|r| r["action"] == "dispatch.error").collect();
        assert_eq!(terminals.len(), 1, "{what}: exactly one error terminal: {actions:?}");
        assert_eq!(terminals[0]["payload"]["error"], msg, "{what}: the terminal carries the error the caller got");
        let rec = crate::usage::assert_one_usage_record(&run.records, crate::usage::CallKind::SingleShot, what);
        assert_eq!(rec["payload"]["completion_tokens"], 4096, "{what}: {rec}");
        let w = run.env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!(w["spent"].as_u64(), Some(4996), "{what}: the spent call still settles its budget: {w}");
        msg
    }

    fn assert_completed(run: &CapRun, what: &str) {
        if let Err(e) = &run.result {
            panic!("{what}: {e}");
        }
        assert!(run.records.iter().any(|r| r["action"] == "dispatch.complete"), "{what}");
        assert!(!run.records.iter().any(|r| r["action"] == "dispatch.error"), "{what}");
    }

    #[test]
    #[serial]
    fn a_hosted_single_shot_that_hits_its_cap_with_no_answer_fails_naming_the_cap() {
        for (entry, cap, cap_text) in
            [(CapEntry::Unmanaged, None, "4096"), (CapEntry::Unmanaged, Some(2000), "2000"), (CapEntry::Dispatch, Some(2000), "2000")]
        {
            let what = format!("{entry:?} cap={cap:?}");
            let msg = assert_failed_at_cap(single_shot_against(CAP_HIT_EMPTY, entry, cap, false, false), &what);
            assert!(msg.contains(&format!("cap of {cap_text} tokens")), "{what}: names the cap it hit: {msg}");
            assert!(
                msg.contains("`max_completion_tokens` in the mission step's config") && msg.contains("--max-completion-tokens"),
                "{what}: names both remedies: {msg}"
            );
        }
    }

    #[test]
    #[serial]
    fn a_cap_hit_on_a_dispatch_for_another_machine_names_the_default_it_ran_at() {
        let msg = assert_failed_at_cap(single_shot_against(CAP_HIT_EMPTY, CapEntry::Unmanaged, None, false, true), "remote");
        assert!(msg.contains("sent from another machine runs at the default cap"), "{msg}");
        assert!(!msg.contains("mission step's config"), "{msg}");
    }

    #[test]
    #[serial]
    fn a_lab_single_shot_that_hits_its_cap_still_completes_for_grading() {
        let run = single_shot_against(CAP_HIT_EMPTY, CapEntry::Dispatch, None, true, false);
        assert_completed(&run, "lab");
        let out = run.result.unwrap();
        let env: serde_json::Value = serde_json::from_str(&out.stdout).expect("the hosted envelope");
        assert_eq!((env["metrics"]["finish_reason"].as_str(), env["final_assistant"].as_str()), (Some("length"), Some("")), "{env}");
    }

    #[test]
    #[serial]
    fn radios_single_shot_leaves_an_empty_answer_at_the_cap_to_radio() {
        for entry in [CapEntry::RadioLocal, CapEntry::RadioHosted] {
            assert_completed(&single_shot_against(CAP_HIT_EMPTY, entry, None, false, false), &format!("{entry:?}"));
        }
    }

    #[test]
    #[serial]
    fn a_single_shot_cut_off_with_an_answer_or_empty_by_choice_still_completes() {
        const CUT_OFF: &str = r#"{"choices":[{"message":{"content":"partial answer"},"finish_reason":"length"}],"usage":{"total_tokens":10}}"#;
        const EMPTY_STOP: &str = r#"{"choices":[{"message":{"content":""},"finish_reason":"stop"}],"usage":{"total_tokens":10}}"#;
        for body in [CUT_OFF, EMPTY_STOP] {
            assert_completed(&single_shot_against(body, CapEntry::Unmanaged, None, false, false), body);
        }
    }

    #[test]
    #[serial]
    fn dispatch_unmanaged_settles_the_cap_plus_the_prompt_when_the_prompt_count_is_unreported() {
        let (base_url, rx) = one_shot_http_mock(
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"completion_tokens":3}}"#,
        );
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let keys = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR", "DARKMUX_REDIS_URL"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            std::env::remove_var("DARKMUX_REDIS_URL");
        }
        let session = format!("budget-unmetered-remote-{}", std::process::id());
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&session);
        opts.phase_id = None;
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "gpt-remote",
            None,
            serde_json::json!({"url": base_url, "limits": {"tokens_per_dispatch": 5}}),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let result = crate::budget::with_test_env(env.clone(), || {
            dispatch_unmanaged(
                &opts, &darkmux_types::execution_id::ExecutionId::mint(),
                "system prompt",
                &Default::default(),
                &crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap(), true,
            )
        });
        let records = drain_flow_records_for_session(flows_dir.path(), &crate::test_session(&session));
        unsafe {
            for (k, v) in keys.iter().zip(prev) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        result.expect("the mock answers");
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the endpoint was called");
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::SingleShot, "dispatch_unmanaged (named)");
        assert!(rec["payload"].get("total_tokens").is_none(), "{rec}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn]);
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!((w["scope"].as_str(), w["limit"].as_u64()), (Some("dispatch"), Some(5)), "{w}");
        let spent = w["spent"].as_u64().unwrap();
        let sent_prompt = darkmux_trajectory::estimate_tokens("system prompt") as u64;
        assert!(spent >= 4096 + sent_prompt, "the cap bounds only the completion; the prompt sent counts too: {w}");
    }

    fn tail_events_for_usage(
        session: &str,
        events: &[&str],
    ) -> (Vec<serde_json::Value>, TrajectorySummary) {
        let tmp = TempDir::new().unwrap();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }
        let mut state = TailerState::new_for_test(
            tmp.path().join("trajectory.jsonl"),
            crate::test_session(session),
            "coder".into(),
            "darkmux:qwen3.6".into(),
        )
        // A hosted brain: the turns go to the hosted label, while the compactor always calls LM Studio.
        .with_endpoint(Some("azure:gpt-hosted".into()))
        .with_compactor_endpoint(Some("http://h:1234/v1".into()))
        .with_compactor_model(Some("darkmux:compactor-4b".into()));
        for e in events {
            state.handle_event(e);
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        (drain_flow_records_for_session(tmp.path(), &crate::test_session(session)), state.summary.clone())
    }

    #[test]
    #[serial]
    fn usage_conformance_compaction_call() {
        let (records, summary) = tail_events_for_usage(
            "sess-usage-compaction",
            &[r#"{"type":"compaction.call","generation":2,"requested_model":"darkmux:compactor-4b","reported_model":"compactor-4b","usage":{"prompt_tokens":500,"completion_tokens":80,"total_tokens":580,"reasoning_tokens":null,"cached_tokens":null}}"#],
        );
        let rec = crate::usage::assert_one_usage_record(
            &records,
            crate::usage::CallKind::Compaction,
            "compaction call",
        );
        assert_eq!(rec["handle"], "compactor", "the sub-execution's own role: {rec}");
        assert_eq!(rec["model"], "darkmux:compactor-4b", "the compactor's model: {rec}");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "darkmux:compactor-4b");
        assert_eq!(p["reported_model"], "compactor-4b");
        assert_eq!(p["endpoint"], "http://h:1234/v1");
        assert!(p.get("endpoint_id").is_none(), "an LM Studio compactor names no `endpoints` id (#3207): {p}");
        assert!(
            p.get("remote").is_none(),
            "a usage record states facts; it never classifies local/cloud: {p}"
        );
        assert_eq!(p["generation"], 2);
        assert_eq!(p["total_tokens"], 580);
        assert_eq!(p["token_source"], "provider");
        assert!(p.get("reasoning_tokens").is_none(), "unreported, omitted: {p}");
        assert_eq!(p["parent_role_id"], "coder");
        assert_eq!(p["parent_model"], "darkmux:qwen3.6");
        assert!(p.get("turn_seq").is_none(), "a compactor call is not a turn: {p}");
        assert!(
            !records.iter().any(|r| r["action"] == "dispatch.turn"),
            "no turn record for a compactor call"
        );
        assert_eq!(summary.fold.turns(), 0, "a compactor call is not a turn");
        assert_eq!(
            (summary.fold.tokens.prompt, summary.fold.tokens.completion, summary.fold.tokens.total),
            (0, 0, 0),
            "never blended into the specialist's own totals"
        );
    }

    #[test]
    #[serial]
    fn a_compaction_on_an_unmanaged_utility_endpoint_names_it_on_its_usage_record() {
        let tmp = TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(out_dir.join(".darkmux-runtime")).unwrap();
        std::fs::write(
            out_dir.join(".darkmux-runtime").join("trajectory.jsonl"),
            r#"{"type":"compaction.call","generation":1,"requested_model":"mlx-util","reported_model":"mlx-util","usage":{"prompt_tokens":500,"completion_tokens":80,"total_tokens":580,"reasoning_tokens":null,"cached_tokens":null}}"#.to_string() + "\n",
        )
        .unwrap();
        let flows = tmp.path().join("flows");
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::set_var("DARKMUX_FLOWS_DIR", &flows);
        }
        let stop = Arc::new(AtomicBool::new(true));
        let (_guard, handle) = spawn_guarded_tailer(
            &stop,
            out_dir,
            crate::test_session("sess-unmanaged-compactor"),
            darkmux_types::execution_id::ExecutionId::mint(),
            "coder".to_string(),
            "darkmux:m".to_string(),
            None,
            None,
            None,
            None,
            Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600))),
            600,
            None,
            Some("mlx-util".to_string()),
            None,
            None,
            None,
            None,
            Some(CompactorEndpoint { label: "openai:127.0.0.1:8080/mlx-util".into(), id: Some("mlx-local".into()) }),
            None,
            DispatchStop::new(docker_sandbox("test-container")),
        );
        handle.join().expect("tailer thread");
        let records = drain_flow_records_for_session(&flows, &crate::test_session("sess-unmanaged-compactor"));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::Compaction, "unmanaged compaction call");
        assert_eq!(rec["payload"]["endpoint"], "openai:127.0.0.1:8080/mlx-util", "{rec}");
        assert_eq!(rec["payload"]["endpoint_id"], "mlx-local", "{rec}");
        assert_eq!(rec["payload"]["requested_model"], "mlx-util", "the bare id: {rec}");
    }

    #[test]
    #[serial]
    fn compaction_start_becomes_one_utility_start_for_the_served_execution() {
        let (records, summary) = tail_events_for_usage(
            "sess-utility-start",
            &[
                r#"{"type":"compaction.start","generation":3,"ts":1790000000100,"requested_model":"darkmux:compactor-4b"}"#,
                r#"{"type":"compaction.call","generation":3,"ts":1790000004600,"requested_model":"darkmux:compactor-4b","usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}}"#,
            ],
        );
        let starts: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| r["action"] == "utility.start")
            .collect();
        assert_eq!(starts.len(), 1, "{records:#?}");
        let st = starts[0];
        assert_eq!(st["handle"], "compactor", "{st}");
        assert_eq!(st["model"], "darkmux:compactor-4b", "{st}");
        assert_eq!(st["session_id"], crate::test_session("sess-utility-start").wire(), "a compaction serves its execution: {st}");
        assert_eq!(st["source"], "utility", "{st}");
        let p = &st["payload"];
        assert_eq!(p["job"], "compaction", "{p}");
        assert_eq!(p["model"], "darkmux:compactor-4b", "{p}");
        assert_eq!(p["serves"], crate::test_session("sess-utility-start").wire(), "{p}");
        assert_eq!(p["stall_after_ms"], 600_000, "the dispatch's inactivity window: {p}");
        assert_eq!(p["generation"], 3, "{p}");
        let start_at = records.iter().position(|r| r["action"] == "utility.start").unwrap();
        let usage_at = records.iter().position(|r| r["action"] == "telemetry.tokens").unwrap();
        assert!(start_at < usage_at, "the start precedes the call's usage record");
        assert_eq!(records[usage_at]["payload"]["job"], "compaction", "the end names the same job");
        assert_eq!(p["job_id"], format!("{}:compaction:1", crate::test_session("sess-utility-start")), "{p}");
        assert_eq!(records[usage_at]["payload"]["job_id"], p["job_id"]);
        assert_eq!(p["started_at_ms"], 1_790_000_000_100u64, "{p}");
        assert_eq!(records[usage_at]["payload"]["ended_at_ms"], 1_790_000_004_600u64);
        assert_eq!(records[usage_at]["payload"]["duration_ms"], 4_500);
        assert_eq!(summary.fold.turns(), 0);
        assert_eq!(summary.fold.compactions(), 0, "a start is not an installed compaction");
    }

    #[test]
    #[serial]
    fn a_compaction_is_its_own_execution_apart_from_the_specialists() {
        let (records, summary) = tail_events_for_usage(
            "sess-sub-exec",
            &[
                r#"{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{"prompt_tokens":1000,"completion_tokens":50,"total_tokens":1050}}"#,
                r#"{"type":"compaction.start","generation":1,"ts":1790000000100,"requested_model":"darkmux:compactor-4b"}"#,
                r#"{"type":"compaction.call","generation":1,"ts":1790000004600,"requested_model":"darkmux:compactor-4b","usage":{"prompt_tokens":500,"completion_tokens":80,"total_tokens":580}}"#,
                r#"{"type":"compaction.start","generation":2,"ts":1790000009100,"requested_model":"darkmux:compactor-4b"}"#,
                r#"{"type":"compaction.call","generation":2,"ts":1790000010100,"requested_model":"darkmux:compactor-4b","usage":{"prompt_tokens":7,"completion_tokens":1,"total_tokens":8}}"#,
            ],
        );
        let exec = |r: &serde_json::Value| r["execution_id"].as_str().unwrap_or_default().to_string();
        let of_handle = |h: &str, action: &str| -> Vec<&serde_json::Value> {
            records.iter().filter(|r| r["handle"] == h && r["action"] == action).collect()
        };
        let turn = of_handle("coder", "telemetry.tokens");
        assert_eq!(turn.len(), 1, "{records:#?}");
        let specialist = exec(turn[0]);
        assert!(!specialist.is_empty());
        let starts = of_handle("compactor", "utility.start");
        let calls = of_handle("compactor", "telemetry.tokens");
        assert_eq!((starts.len(), calls.len()), (2, 2), "{records:#?}");
        for (i, (st, call)) in starts.iter().zip(&calls).enumerate() {
            assert_eq!(exec(st), exec(call), "attempt {i}: the start and its call are one execution");
            assert_ne!(exec(st), specialist, "attempt {i}: a compaction is not the specialist's execution");
            assert_eq!(st["model"], "darkmux:compactor-4b");
        }
        assert_ne!(exec(starts[0]), exec(starts[1]), "each attempt is its own execution");
        let mut distinct: std::collections::BTreeSet<String> = records
            .iter()
            .filter(|r| r["action"] == "telemetry.tokens" || r["action"] == "utility.start")
            .map(exec)
            .collect();
        distinct.remove("");
        assert_eq!(distinct.len(), 3, "the specialist plus two compaction executions: {distinct:?}");
        let specialist_tokens: u64 = records
            .iter()
            .filter(|r| r["action"] == "telemetry.tokens" && exec(r) == specialist)
            .map(|r| r["payload"]["total_tokens"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(specialist_tokens, 1050, "the compactor's 588 tokens are not summed into the specialist's execution");
        assert_eq!(summary.fold.tokens.total, 1050);
    }

    #[test]
    #[serial]
    fn each_compaction_attempt_gets_its_own_job_id() {
        let (records, _) = tail_events_for_usage(
            "sess-two-attempts",
            &[
                r#"{"type":"compaction.start","generation":2}"#,
                r#"{"type":"compaction.call","generation":2,"usage":null}"#,
                r#"{"type":"compaction.start","generation":2}"#,
                r#"{"type":"compaction.call","generation":2,"usage":null}"#,
            ],
        );
        let ids: Vec<String> = records.iter().map(|r| r["payload"]["job_id"].as_str().unwrap_or("").to_string()).collect();
        assert_eq!(
            ids,
            {
                let sid = crate::test_session("sess-two-attempts");
                vec![
                    format!("{sid}:compaction:1"),
                    format!("{sid}:compaction:1"),
                    format!("{sid}:compaction:2"),
                    format!("{sid}:compaction:2"),
                ]
            },
            "{records:#?}"
        );
    }

    #[test]
    #[serial]
    fn compaction_start_without_a_model_falls_back_to_the_tailers_compactor() {
        let (records, _) = tail_events_for_usage(
            "sess-utility-start-bare",
            &[r#"{"type":"compaction.start","generation":1}"#],
        );
        assert_eq!(records.len(), 1, "{records:#?}");
        assert_eq!(records[0]["payload"]["model"], "darkmux:compactor-4b");
    }

    #[test]
    #[serial]
    fn usage_conformance_compaction_call_without_usage_is_absent() {
        let (records, _) = tail_events_for_usage(
            "sess-usage-compaction-absent",
            &[r#"{"type":"compaction.call","generation":1,"requested_model":"darkmux:compactor-4b","usage":null}"#],
        );
        let rec = crate::usage::assert_one_usage_record(
            &records,
            crate::usage::CallKind::Compaction,
            "compaction call, no usage",
        );
        let p = &rec["payload"];
        assert_eq!(p["token_source"], "absent");
        assert!(p.get("total_tokens").is_none(), "{p}");
        assert!(p.get("reported_model").is_none(), "{p}");
    }

    #[test]
    #[serial]
    fn usage_conformance_container_turn_carries_the_reported_model() {
        let (records, _) = tail_events_for_usage(
            "sess-usage-turn-reported",
            &[r#"{"type":"model.completed","seq":1,"finish_reason":"stop","reported_model":"gpt-served","usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}"#],
        );
        let rec = crate::usage::assert_one_usage_record(
            &records,
            crate::usage::CallKind::Turn,
            "container turn, reported model",
        );
        assert_eq!(rec["payload"]["reported_model"], "gpt-served");
        assert_eq!(rec["payload"]["endpoint"], "azure:gpt-hosted");
        assert_eq!(rec["handle"], "coder", "a turn stays the specialist's");
    }

    #[test]
    #[serial]
    fn a_declared_max_tokens_dialect_reaches_the_wire_on_both_hosted_paths() {
        let (base_url, rx) = one_shot_http_mock(
            r#"{"model":"m","choices":[{"message":{"content":"ok"}}],"usage":{"total_tokens":3}}"#,
        );
        let ep: darkmux_types::ModelEndpoint =
            serde_json::from_value(serde_json::json!({ "url": base_url, "dialect": "chat-completions-max-tokens" })).unwrap();
        crate::single_shot::single_shot_chat_hosted(&crate::single_shot::HostedSingleShotRequest {
            endpoint: &ep,
            model: "vllm-model",
            system: "s",
            user: "u",
            max_tokens: 77,
            timeout_seconds: 15,
            temperature: None,
        })
        .expect("mock answers");
        let request = rx.recv().unwrap();
        assert!(request.contains("\"max_tokens\":77"), "{request}");
        assert!(!request.contains("max_completion_tokens"), "{request}");

        let (base_url, rx) = one_shot_http_mock(
            r#"{"model":"m","choices":[{"message":{"content":"ok"}}],"usage":{"total_tokens":3}}"#,
        );
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&format!("dialect-2902-{}", std::process::id()));
        opts.phase_id = None;
        opts.json = false;
        opts.max_completion_tokens = Some(55);
        let pm = darkmux_types::ProfileModel::hosted_for_test(
            "vllm-model",
            None,
            serde_json::json!({ "url": base_url, "dialect": "chat-completions-max-tokens" }),
        );
        let result = dispatch_unmanaged(
            &opts, &darkmux_types::execution_id::ExecutionId::mint(),
            "system prompt",
            &Default::default(),
            &crate::target::target_for("p".into(), Default::default(), pm).unwrap(), true,
        );
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        result.expect("dispatch_unmanaged must succeed against the mock server");
        let request = rx.recv().unwrap();
        assert!(request.contains("\"max_tokens\":55"), "{request}");
        assert!(!request.contains("max_completion_tokens"), "{request}");
    }

    #[test]
    #[serial]
    fn usage_conformance_dispatch_unmanaged() {
        let (base_url, _rx) = one_shot_http_mock(
            r#"{"model":"served-by-mock","choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":9}}"#,
        );
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let session_id = format!("usage-conformance-remote-{}", std::process::id());
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&session_id);
        opts.phase_id = None;
        opts.json = false;
        let pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", Some(100000), serde_json::json!({"url": base_url}));
        let result = dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &crate::target::target_for("p".into(), Default::default(), pm.clone()).unwrap(), true);
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        result.expect("dispatch_unmanaged must succeed against the mock server");
        let records = drain_flow_records_for_session(flows_dir.path(), &crate::test_session(&session_id));
        let rec = crate::usage::assert_one_usage_record(&records, crate::usage::CallKind::SingleShot, "dispatch_unmanaged");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "gpt-remote");
        assert_eq!(p["reported_model"], "served-by-mock");
        assert_eq!(p["endpoint"], crate::target::endpoint_route_label(pm.endpoint.as_ref().unwrap(), "gpt-remote"));
        assert_eq!(p["total_tokens"], 9, "provider total wins over 4+2");
        let complete = records.iter().find(|r| r["action"] == "dispatch.complete").unwrap();
        assert_eq!(complete["payload"]["total_tokens"], 9);
        assert_eq!(rec["mission_id"], complete["mission_id"], "same run key as the terminal");
    }

    #[test]
    fn only_a_refusal_of_the_stream_request_is_retried_unstreamed() {
        let refusal = |status: u16, body: &str| match classify_hosted_response(Some(status), body.as_bytes()) {
            Err(HostedCallError::Other(e)) => refused_stream_request(&e),
            other => panic!("expected a terminal error, got {other:?}"),
        };
        assert!(refusal(400, r#"{"error":{"message":"Unrecognized request argument supplied: stream_options"}}"#));
        assert!(!refusal(400, r#"{"error":{"message":"maximum context length exceeded"}}"#));
        assert!(!refusal(401, r#"{"error":{"message":"bad key"}}"#));
        assert!(!refusal(500, r#"{"error":{"message":"stream broke"}}"#), "a 5xx is not a refusal");
        assert!(!refusal(400, r#"{"error":{"message":"Provider returned error: upstream request failed validation"}}"#), "upstream is not stream");
        assert!(refusal(400, r#"{"error":{"message":"streaming is not supported"}}"#));
    }

    /// Why: #3994.
    #[test]
    fn a_refused_reply_cap_is_known_in_each_providers_words() {
        let refusal = |status: u16, message: &str| {
            let body = serde_json::json!({"error": {"message": message}}).to_string();
            match classify_hosted_response(Some(status), body.as_bytes()) {
                Err(HostedCallError::Other(e)) => refused_reply_cap(&e.context("lab harness"), 190_000),
                other => panic!("expected a terminal error, got {other:?}"),
            }
        };
        for message in [
            "max_tokens: 190000 > 64000, which is the maximum allowed number of output tokens for m",
            "max_tokens is too large: 190000. This model supports at most 16384 completion tokens",
            "'max_completion_tokens' is too large: 190000",
            "max_tokens must be at most 64,000, got 190,000",
            "it has a maxOutputTokens value of 190000 but the supported range is from 1 to 65537",
        ] {
            assert!(refusal(400, message), "{message}");
            assert!(!refusal(500, message), "a 5xx is not a refusal");
        }
        assert!(!refusal(400, "maximum context length is 8192 tokens, you requested 9000 in the messages"));
        assert!(!refusal(401, "bad key"));
        for about_something_else in [
            "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.",
            "max_tokens must be greater than thinking.budget_tokens",
            "max_tokens: 1900001 is not the length asked for",
            "maximum context length is 8192 tokens, you requested 190000 in the messages",
        ] {
            assert!(!refusal(400, about_something_else), "{about_something_else}");
        }
    }

    #[test]
    fn a_messages_error_event_in_a_stream_is_classified_as_its_http_twin() {
        let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"par\"}}\n\n";
        let ev = |t: &str, m: &str| format!("{start}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{t}\",\"message\":\"{m}\"}}}}\n\n").into_bytes();
        let kind = |r: &std::result::Result<serde_json::Value, HostedCallError>| match r {
            Ok(_) => "ok".to_string(),
            Err(HostedCallError::RateLimited(_)) => "rate_limited".into(),
            Err(HostedCallError::ServerShed(_)) => "shed".into(),
            Err(HostedCallError::Other(e)) => format!(
                "other:{:?}:spent={}",
                e.chain().find_map(|c| c.downcast_ref::<HostedFailureError>()).map(|f| f.kind),
                call_may_have_spent(e)
            ),
        };
        let twin = |status: u16, t: &str, m: &str| {
            finish_reply(false, true, Some(status), format!(r#"{{"type":"error","error":{{"type":"{t}","message":"{m}"}}}}"#).into_bytes())
        };
        for (status, t) in [(529, "overloaded_error"), (500, "api_error"), (429, "rate_limit_error")] {
            assert_eq!(kind(&finish_reply(true, true, Some(200), ev(t, "x"))), kind(&twin(status, t, "x")), "{t}");
        }
    }

    #[test]
    fn a_chat_error_event_with_a_string_code_is_classified_as_its_http_twin() {
        let start = "data: {\"id\":\"gen-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"}}]}\n\n";
        let ev = |code: &str| {
            format!("{start}data: {{\"id\":\"gen-1\",\"object\":\"chat.completion.chunk\",\"error\":{{\"code\":{code},\"message\":\"Provider disconnected unexpectedly\"}},\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"\"}},\"finish_reason\":\"error\"}}]}}\n\n").into_bytes()
        };
        let kind = |r: &std::result::Result<serde_json::Value, HostedCallError>| match r {
            Ok(_) => "ok".to_string(),
            Err(HostedCallError::RateLimited(_)) => "rate_limited".into(),
            Err(HostedCallError::ServerShed(_)) => "shed".into(),
            Err(HostedCallError::Other(e)) => format!(
                "other:{:?}:spent={}",
                e.chain().find_map(|c| c.downcast_ref::<HostedFailureError>()).map(|f| f.kind),
                call_may_have_spent(e)
            ),
        };
        let twin = |status: u16| {
            finish_reply(false, false, Some(status), br#"{"error":{"code":null,"message":"Provider disconnected unexpectedly"}}"#.to_vec())
        };
        for (status, code) in [
            (500, r#""server_error""#),
            (500, r#""InternalServerError""#),
            (429, r#""rate_limit_exceeded""#),
            (502, "502"),
            (400, "400"),
        ] {
            assert_eq!(kind(&finish_reply(true, false, Some(200), ev(code))), kind(&twin(status)), "{code}");
        }
    }

    #[test]
    fn a_midstream_error_naming_stream_is_not_a_stream_refusal() {
        let body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"Internal error while processing the stream\"}}\n\n";
        match finish_reply(true, true, Some(200), body.as_bytes().to_vec()) {
            Err(HostedCallError::Other(e)) => assert!(!refused_stream_request(&e), "{e:#}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_cut_off_stream_is_an_unanswered_call() {
        let cut = b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n".to_vec();
        match streamed_reply_as_chat(true, crate::direct_stream::Shape::Chat, cut.clone()) {
            Err(HostedCallError::Other(e)) => {
                assert!(call_may_have_spent(&e), "{e:#}");
                let kind = e.chain().find_map(|c| c.downcast_ref::<HostedFailureError>()).map(|f| f.kind);
                assert!(matches!(kind, Some(HostedFailure::Unanswered)), "the answer never came whole: {kind:?}");
            }
            other => panic!("expected an unanswered failure, got {other:?}"),
        }
        assert_eq!(streamed_reply_as_chat(false, crate::direct_stream::Shape::Chat, cut.clone()).ok(), Some(cut), "an unstreamed call reads its body as before");
    }

    #[test]
    fn a_streamed_call_asks_curl_not_to_buffer() {
        let cfg = std::path::Path::new("/tmp/x.curl");
        assert!(curl_args(30, cfg, true).iter().any(|a| a == "-N"));
        assert!(!curl_args(30, cfg, false).iter().any(|a| a == "-N"));
    }

    fn run_direct_dispatch(
        reply: &'static str,
        mut endpoint: serde_json::Value,
    ) -> (Result<DispatchResult>, Vec<serde_json::Value>, String) {
        let (base_url, rx) = one_shot_http_mock(reply);
        endpoint["url"] = base_url.into();
        let home = TempDir::new().unwrap();
        let flows_dir = TempDir::new().unwrap();
        let prev: Vec<_> = ["DARKMUX_HOME", "DARKMUX_FLOWS_DIR"].iter().map(|k| (*k, std::env::var_os(k))).collect();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        }
        let session_id = format!("direct-turn-{}", std::process::id());
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = "pr-reviewer".to_string();
        opts.session = crate::test_session(&session_id);
        opts.phase_id = None;
        opts.json = false;
        let pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", Some(100000), endpoint);
        let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
        let result = dispatch_unmanaged(&opts, &darkmux_types::execution_id::ExecutionId::mint(), "system prompt", &Default::default(), &target, true);
        for (k, v) in prev {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        let request = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_default();
        (result, drain_flow_records_for_session(flows_dir.path(), &crate::test_session(&session_id)), request)
    }

    fn actions(records: &[serde_json::Value]) -> Vec<String> {
        records.iter().filter_map(|r| r["action"].as_str().map(str::to_string)).collect()
    }

    #[test]
    #[serial]
    fn a_direct_dispatch_streams_and_writes_its_turn_evidence() {
        const SSE: &str = "data: {\"model\":\"served\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
            data: {\"model\":\"served\",\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n\
            data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}\n\n\
            data: [DONE]\n\n";
        let (result, records, request) = run_direct_dispatch(SSE, serde_json::json!({}));
        let result = result.expect("the streamed dispatch succeeds");
        assert_eq!(result.stdout, "Hello");
        assert!(request.contains("\"stream\":true") && request.contains("\"include_usage\":true"), "{request}");

        let seq = actions(&records);
        let pos = |a: &str| seq.iter().position(|x| x == a).unwrap_or_else(|| panic!("no {a} in {seq:?}"));
        let beats: Vec<&serde_json::Value> = records.iter().filter(|r| r["action"] == "dispatch.turn.heartbeat").collect();
        assert!(beats.len() >= 2, "an opener and a generating heartbeat: {seq:?}");
        let prompt_chars = ("system prompt".chars().count() + dispatch_preflight_probe_opts().message.chars().count()) as u64;
        assert_eq!(beats[0]["payload"]["prompt_chars"], prompt_chars);
        assert_eq!(beats[0]["payload"]["generated_chars"], 0);
        assert!(beats[1..].iter().any(|b| b["payload"]["generated_chars"].as_u64() > Some(0)), "{beats:?}");
        let turn = &records[pos("dispatch.turn")]["payload"];
        assert_eq!((turn["finish_reason"].as_str(), turn["usage"]["total_tokens"].as_u64()), (Some("stop"), Some(10)));
        assert!(turn["generation_ms"].is_u64(), "a streamed turn has its model time: {turn}");
        assert!(pos("dispatch.start") < pos("dispatch.turn.heartbeat"));
        assert!(pos("dispatch.turn") < pos("dispatch.complete"));
        let complete = &records[pos("dispatch.complete")]["payload"];
        assert_eq!(complete["total_tokens"], 10, "the reassembled reply's counts reach the terminal record");
    }

    #[test]
    #[serial]
    fn a_messages_direct_dispatch_streams_and_writes_its_turn_evidence() {
        const SSE: &str = "event: message_start\n\
            data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n\
            event: content_block_delta\n\
            data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
            event: message_delta\n\
            data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n\
            event: message_stop\n\
            data: {\"type\":\"message_stop\"}\n\n";
        let (result, records, request) = run_direct_dispatch(SSE, serde_json::json!({ "dialect": "messages" }));
        assert_eq!(result.expect("the streamed Messages dispatch succeeds").stdout, "ok");
        assert!(request.contains("\"stream\":true") && !request.contains("stream_options"), "{request}");
        let beats: Vec<&serde_json::Value> = records.iter().filter(|r| r["action"] == "dispatch.turn.heartbeat").collect();
        assert!(beats.iter().any(|b| b["payload"]["generated_chars"].as_u64() > Some(0)), "{beats:?}");
        let turn = records.iter().find(|r| r["action"] == "dispatch.turn").expect("a turn record");
        assert_eq!(turn["payload"]["finish_reason"], "stop");
        assert_eq!(turn["payload"]["usage"]["total_tokens"], 7);
        assert!(turn["payload"]["generation_ms"].is_u64(), "{turn}");
    }

    #[test]
    #[serial]
    fn a_messages_endpoint_that_ignores_stream_is_read_whole() {
        let reply = r#"{"id":"m","type":"message","role":"assistant","model":"claude","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#;
        let (result, records, _) = run_direct_dispatch(reply, serde_json::json!({ "dialect": "messages" }));
        assert_eq!(result.expect("the Messages dispatch succeeds").stdout, "ok");
        assert!(records.iter().any(|r| r["action"] == "dispatch.turn"));
    }


    fn out_dir_with_symlinked(name: &str, body: &str) -> TempDir {
        let tmp = TempDir::new().unwrap();
        let rt = tmp.path().join("out/.darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        let host = tmp.path().join(format!("host-{name}"));
        fs::write(&host, body).unwrap();
        std::os::unix::fs::symlink(&host, rt.join(name)).unwrap();
        tmp
    }

    #[test]
    fn out_dir_trajectory_refuses_a_symlinked_trajectory() {
        let tmp = out_dir_with_symlinked(
            "trajectory.jsonl",
            "{\"type\":\"compaction\",\"seq\":1,\"generation\":1,\"before_messages\":40,\"after_messages\":7,\"summary_chars\":1500}\n",
        );
        let out = tmp.path().join("out");
        assert_eq!(out_dir_trajectory(&out).compactions(), 0, "the symlinked host trajectory was folded");
        let rt = out.join(".darkmux-runtime/trajectory.jsonl");
        let body = fs::read_to_string(tmp.path().join("host-trajectory.jsonl")).unwrap();
        fs::remove_file(&rt).unwrap();
        fs::write(&rt, body).unwrap();
        assert_eq!(out_dir_trajectory(&out).compactions(), 1);
    }

    #[test]
    fn read_findings_summary_refuses_a_symlinked_findings_file() {
        let tmp = out_dir_with_symlinked("findings.jsonl", "{\"a\":1}\n{\"b\":2}\n");
        assert!(
            read_findings_summary(&tmp.path().join("out")).is_none(),
            "the symlinked host file was counted"
        );
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record()
    fn tailer_refuses_a_symlinked_trajectory_and_warns_once() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = out_dir_with_symlinked(
            "trajectory.jsonl",
            "{\"type\":\"compaction\",\"seq\":1,\"generation\":1,\"before_messages\":40,\"after_messages\":7,\"summary_chars\":1500}\n",
        );
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_c = lines.clone();
        let mut state = TailerState::new_for_test(
            tmp.path().join("out/.darkmux-runtime/trajectory.jsonl"),
            crate::test_session("sess-2869"),
            "coder".into(),
            "darkmux:m".into(),
        );
        state.warning_sink = Arc::new(move |l: &str| lines_c.lock().unwrap().push(l.to_string()));
        state.poll_and_emit();
        state.poll_and_emit();
        assert_eq!(state.summary.fold.compactions(), 0, "the tailer followed the model's symlink");
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "one warning, not one per poll: {lines:?}");
        assert!(lines[0].contains("symlink"), "{lines:?}");

        // The directory-swap case: no-follow on the file alone would read it.
        let swap = TempDir::new().unwrap();
        let out = swap.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let host_dir = swap.path().join("host-dir");
        fs::create_dir_all(&host_dir).unwrap();
        fs::write(
            host_dir.join("trajectory.jsonl"),
            "{\"type\":\"compaction\",\"seq\":1,\"generation\":1,\"before_messages\":40,\"after_messages\":7,\"summary_chars\":1500}\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&host_dir, out.join(".darkmux-runtime")).unwrap();
        let swap_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let swap_c = swap_lines.clone();
        let mut swapped = TailerState::new_for_test(
            out.join(".darkmux-runtime/trajectory.jsonl"),
            crate::test_session("sess-2869-swap"),
            "coder".into(),
            "darkmux:m".into(),
        );
        swapped.warning_sink = Arc::new(move |l: &str| swap_c.lock().unwrap().push(l.to_string()));
        swapped.poll_and_emit();
        assert_eq!(swapped.summary.fold.compactions(), 0, "the tailer followed a swapped .darkmux-runtime");
        let swap_lines = swap_lines.lock().unwrap().clone();
        assert_eq!(swap_lines.len(), 1, "{swap_lines:?}");
        assert!(swap_lines[0].contains("symlink"), "{swap_lines:?}");
    }

    #[test]
    fn resume_checkpoint_refuses_a_symlinked_checkpoint() {
        let tmp = TempDir::new().unwrap();
        let resume_from = tmp.path().join("prior-out");
        fs::create_dir_all(&resume_from).unwrap();
        let host = tmp.path().join("host-checkpoint.json");
        fs::write(&host, r#"{"schema_version":3,"messages":[],"role_id":"coder"}"#).unwrap();
        std::os::unix::fs::symlink(&host, resume_from.join(CHECKPOINT_FILENAME)).unwrap();
        let err = validate_resume_checkpoint_content(&resume_from, "coder")
            .expect_err("a symlinked checkpoint must be refused, not followed");
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    }

    #[test]
    fn a_forged_in_out_dir_origin_is_never_read() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("prior-out");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&out).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_canon = ws.canonicalize().unwrap();
        fs::write(out.join(CHECKPOINT_FILENAME), sample_checkpoint_json_for_role("coder")).unwrap();
        write_resume_origin_meta(&out, &ws_canon, true, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        fs::write(
            out.join("resume_origin.json"),
            serde_json::json!({ "workspace": ws_canon.display().to_string(), "workspace_read_only": false })
                .to_string(),
        )
        .unwrap();
        let err = validate_resume_checkpoint(&out, "coder", &ws_canon, false)
            .expect_err("a forged read-write origin must not unlock a read-write resume of a :ro run");
        assert!(format!("{err:#}").contains("MOUNT ESCALATION"), "{err:#}");
        assert!(resume_hint_from_origin(&out, "coder").contains("--workspace-read-only"));
    }

    #[test]
    fn an_old_in_out_dir_origin_alone_is_refused_with_a_start_fresh_message() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("prior-out");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&out).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let ws_canon = ws.canonicalize().unwrap();
        fs::write(out.join(CHECKPOINT_FILENAME), sample_checkpoint_json_for_role("coder")).unwrap();
        fs::write(
            out.join("resume_origin.json"),
            serde_json::json!({ "workspace": ws_canon.display().to_string(), "workspace_read_only": false })
                .to_string(),
        )
        .unwrap();
        let err = validate_resume_checkpoint(&out, "coder", &ws_canon, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("RESUME ORIGIN UNKNOWN") && msg.contains("Start the dispatch fresh"), "{msg}");
        assert!(!resume_hint_from_origin(&out, "coder").contains("darkmux dispatch"));
    }

    #[test]
    fn the_origin_record_lives_beside_the_out_dir_not_in_it() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        write_resume_origin_meta(&out, tmp.path(), false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        let p = resume_origin_path(&out);
        assert!(p.is_file(), "{}", p.display());
        assert!(!p.starts_with(&out), "{}", p.display());
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0, "nothing written inside the mounted out-dir");
    }

    #[cfg(unix)]
    #[test]
    fn the_origin_writer_replaces_a_planted_symlink_instead_of_following_it() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        std::os::unix::fs::symlink(&victim, resume_origin_path(&out)).unwrap();
        write_resume_origin_meta(&out, tmp.path(), false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me", "the symlink target must be untouched");
        let meta = fs::symlink_metadata(resume_origin_path(&out)).unwrap();
        assert!(meta.file_type().is_file(), "the record is a regular file, not the symlink");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    /// The owner is injected: a test cannot chown a file to another uid without privilege.
    #[cfg(unix)]
    #[test]
    fn a_record_owned_by_another_uid_is_refused() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        write_resume_origin_meta(&out, tmp.path(), false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));
        let me = current_euid().unwrap();
        assert!(read_resume_origin_owned_by(&out, Some(me)).is_ok());
        let err = read_resume_origin_owned_by(&out, Some(me.wrapping_add(1))).unwrap_err();
        assert!(format!("{err}").contains("owned by uid"), "{err}");
    }

    #[test]
    fn a_dispatch_whose_origin_record_sits_inside_a_mount_is_refused() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let elsewhere = TempDir::new().unwrap();
        origin_record_exposed_by(&out, &[("workspace", elsewhere.path()), ("out-dir", &out)])
            .expect("no mount contains the sibling record");
        let err = origin_record_exposed_by(&out, &[("workspace", tmp.path())]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("workspace mount") && msg.contains("resume_origin.json"), "{msg}");
        assert!(origin_record_exposed_by(&out, &[("cache", tmp.path())]).is_err());
    }

    #[test]
    fn resume_checkpoint_refuses_a_symlinked_origin_file() {
        let tmp = TempDir::new().unwrap();
        let resume_from = tmp.path().join("prior-out");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&resume_from).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            resume_from.join(CHECKPOINT_FILENAME),
            r#"{"schema_version":3,"messages":[],"role_id":"coder"}"#,
        )
        .unwrap();
        let forged = tmp.path().join("forged-origin.json");
        let ws_canon = ws.canonicalize().unwrap();
        fs::write(
            &forged,
            serde_json::json!({ "workspace": ws_canon.display().to_string(), "workspace_read_only": false })
                .to_string(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&forged, resume_origin_path(&resume_from)).unwrap();
        let err = validate_resume_checkpoint(&resume_from, "coder", &ws_canon, false)
            .expect_err("a symlinked origin file must be refused, not followed");
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    }

    /// 1 TiB, not 1 PiB: ext4 (Linux CI) caps a file at 16 TiB and refuses a larger `set_len` with EFBIG.
    #[test]
    fn tailer_survives_a_huge_sparse_trajectory_with_one_warning() {
        let tmp = TempDir::new().unwrap();
        let rt = tmp.path().join("out/.darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        let f = fs::File::create(rt.join("trajectory.jsonl")).unwrap();
        f.set_len(1u64 << 40).unwrap();
        drop(f);
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_c = lines.clone();
        let mut state = TailerState::new_for_test(
            rt.join("trajectory.jsonl"),
            crate::test_session("sess-2869-sparse"),
            "coder".into(),
            "darkmux:m".into(),
        );
        state.warning_sink = Arc::new(move |l: &str| lines_c.lock().unwrap().push(l.to_string()));
        for _ in 0..4 {
            state.poll_and_emit();
        }
        assert!(state.offset > 0 && state.offset < (1u64 << 30), "offset {}", state.offset);
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "exactly one overflow warning: {lines:?}");
        assert!(lines[0].contains("exceeds"), "{lines:?}");
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record()
    fn tailer_streams_a_long_trajectory_fully_across_bounded_polls() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let rt = tmp.path().join("out/.darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        let mut body = String::new();
        for i in 1..=200 {
            body.push_str(&format!(
                "{{\"type\":\"compaction\",\"seq\":{i},\"generation\":{i},\"before_messages\":40,\"after_messages\":7,\"summary_chars\":1500}}\n"
            ));
        }
        fs::write(rt.join("trajectory.jsonl"), &body).unwrap();
        let mut state = TailerState::new_for_test(
            rt.join("trajectory.jsonl"),
            crate::test_session("sess-2869-long"),
            "coder".into(),
            "darkmux:m".into(),
        );
        // A read budget smaller than one line: every line spans polls.
        state.max_poll_bytes = 64;
        state.max_pending_bytes = 4096;
        let mut polls = 0;
        while state.offset < body.len() as u64 && polls < 100_000 {
            state.poll_and_emit();
            polls += 1;
        }
        assert_eq!(state.offset, body.len() as u64);
        assert_eq!(state.summary.fold.compactions(), 200, "events were lost across bounded polls");
        assert!(polls > 200, "the per-poll bound was not applied ({polls} polls)");
    }

    #[test]
    fn read_out_dir_text_warns_on_a_refused_file_not_a_missing_one() {
        let tmp = out_dir_with_symlinked("findings.jsonl", "{}");
        let out = tmp.path().join("out");
        let lines: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let sink = |l: &str| lines.borrow_mut().push(l.to_string());
        assert!(read_out_dir_text_with(&out, ".darkmux-runtime/findings.jsonl", &sink).is_none());
        assert_eq!(lines.borrow().len(), 1, "{:?}", lines.borrow());
        assert!(lines.borrow()[0].contains("findings.jsonl"), "{:?}", lines.borrow());
        assert!(read_out_dir_text_with(&out, "absent.jsonl", &sink).is_none());
        assert_eq!(lines.borrow().len(), 1, "absence stays silent: {:?}", lines.borrow());
    }


    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record()
    fn tailer_drops_an_oversize_line_whole_and_warns_once() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let rt = tmp.path().join("out/.darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        let ev = |seq: u32| {
            format!(
                "{{\"type\":\"compaction\",\"seq\":{seq},\"generation\":{seq},\"before_messages\":40,\"after_messages\":7,\"summary_chars\":1500}}"
            )
        };
        // 272 = 17 polls of 16 bytes: the 256 cap trips at the padding's end, so the forged event starts a fresh poll.
        let body = format!(
            "{}{}\n{}\n{}\n",
            "X".repeat(272),
            ev(1),
            "Y".repeat(600),
            ev(2)
        );
        fs::write(rt.join("trajectory.jsonl"), &body).unwrap();
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_c = lines.clone();
        let mut state = TailerState::new_for_test(
            rt.join("trajectory.jsonl"),
            crate::test_session("sess-2869-oversize"),
            "coder".into(),
            "darkmux:m".into(),
        );
        state.warning_sink = Arc::new(move |l: &str| lines_c.lock().unwrap().push(l.to_string()));
        state.max_poll_bytes = 16;
        state.max_pending_bytes = 256;
        let mut polls = 0;
        while state.offset < body.len() as u64 && polls < 10_000 {
            state.poll_and_emit();
            polls += 1;
        }
        assert_eq!(state.summary.fold.compactions(), 1, "only the legitimate trailing event counts");
        // Bind first: locking twice in one `assert_eq!` deadlocks on failure.
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record()
    fn run_tailer_final_flush_drains_a_backlog_larger_than_two_polls() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let rt = tmp.path().join(".darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        // 20 lines of about 1 MiB: over two polls' worth, with few lines to parse.
        let pad_line = format!("{{\"type\":\"noop.pad\",\"p\":\"{}\"}}\n", "x".repeat(1024 * 1024));
        let mut body = pad_line.repeat(20);
        body.push_str("{\"type\":\"compaction\",\"seq\":1,\"generation\":1,\"before_messages\":40,\"after_messages\":7,\"summary_chars\":1500}\n");
        fs::write(rt.join("trajectory.jsonl"), &body).unwrap();
        let stop = Arc::new(AtomicBool::new(true));
        let summary = run_tailer(
            tmp.path().to_path_buf(),
            crate::test_session("sess-2869-drain"), darkmux_types::execution_id::ExecutionId::mint(),
            "coder".into(),
            "darkmux:m".into(),
            None, // (#2265) profile
            None, // (#2265) finding_sites
            None,
            None,
            stop,
            Arc::new(Mutex::new(Instant::now() + Duration::from_secs(600))),
            600,
            None, // compaction threshold
            None, // compactor model
            None, // record context
            None, // endpoint
            None, // endpoint id
            None, // dispatch cap
            None, // compactor endpoint
            None, // live sender
            DispatchStop::new(docker_sandbox("test-container")),
        );
        assert_eq!(summary.fold.compactions(), 1, "the event at the end of a 20 MiB backlog was dropped");
    }

    #[test]
    #[serial] // reaches emit() -> darkmux_flow::record()
    fn tailer_truncation_reset_clears_the_discard_state() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let tmp = TempDir::new().unwrap();
        let rt = tmp.path().join("out/.darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        let path = rt.join("trajectory.jsonl");
        fs::write(&path, "Z".repeat(400)).unwrap();
        let mut state = TailerState::new_for_test(path.clone(), crate::test_session("sess-2869-trunc"), "coder".into(), "darkmux:m".into());
        state.warning_sink = Arc::new(|_: &str| {});
        state.max_poll_bytes = 64;
        state.max_pending_bytes = 128;
        for _ in 0..10 {
            state.poll_and_emit();
        }
        assert!(state.discarding_line, "precondition: an oversize line is being discarded");
        fs::write(&path, "{\"type\":\"compaction\",\"seq\":1,\"generation\":1,\"before_messages\":40,\"after_messages\":7,\"summary_chars\":1500}\n").unwrap();
        for _ in 0..10 {
            state.poll_and_emit();
        }
        assert_eq!(state.summary.fold.compactions(), 1, "the first event after truncation was discarded");
    }

    #[test]
    fn resume_checkpoint_refuses_an_oversize_origin_file() {
        let tmp = TempDir::new().unwrap();
        let resume_from = tmp.path().join("prior-out");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&resume_from).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            resume_from.join(CHECKPOINT_FILENAME),
            r#"{"schema_version":3,"messages":[],"role_id":"coder"}"#,
        )
        .unwrap();
        let ws_canon = ws.canonicalize().unwrap();
        let pad = "x".repeat(5 * 1024 * 1024);
        fs::write(
            resume_origin_path(&resume_from),
            serde_json::json!({ "workspace": ws_canon.display().to_string(), "workspace_read_only": false, "pad": pad })
                .to_string(),
        )
        .unwrap();
        let err = validate_resume_checkpoint(&resume_from, "coder", &ws_canon, false)
            .expect_err("a 5 MiB origin file must be refused");
        assert!(format!("{err:#}").contains("exceeds"), "{err:#}");
    }


#[test]
fn an_envelope_that_does_not_parse_says_so_and_goes_out_as_written() {
    let warnings = std::cell::RefCell::new(Vec::new());
    let sink = |line: &str| warnings.borrow_mut().push(line.to_string());
    let stdout = r#"{"result":5,"final_assistant":"hi"}"#;
    assert!(super::parse_runtime_envelope(stdout, &sink).is_none());
    let lines = warnings.borrow();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("not an envelope") && lines[0].contains("invalid type"), "{lines:?}");
    drop(lines);
    let out = super::enrich_envelope_with_summary(
        stdout.to_string(),
        "m",
        &summary_with(vec![]),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    assert_eq!(out, stdout, "an envelope this darkmux cannot read goes out unchanged");
}

#[test]
fn an_envelope_that_parses_raises_no_warning() {
    let warnings = std::cell::RefCell::new(Vec::<String>::new());
    let sink = |line: &str| warnings.borrow_mut().push(line.to_string());
    assert!(super::parse_runtime_envelope(r#"{"result":"stop"}"#, &sink).is_some());
    assert!(warnings.borrow().is_empty());
}

#[test]
fn a_partial_runtime_envelope_prints_no_empty_result_or_path() {
    let out = super::enrich_envelope_with_summary(
        r#"{"final_assistant":"hi"}"#.to_string(),
        "m",
        &summary_with(vec![]),
        &super::HostStats::default(),
        &no_extras(),
        no_findings_dir(),
        test_bounds(),
        None,
        None,
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v.get("result").is_none() && v.get("trajectory_path").is_none(), "{out}");
}

#[test]
fn with_step_context_leaves_a_resume_refusal_bare_and_wraps_the_rest() {
    let refusal = resume_refusal!("darkmux dispatch: RESUME WORKSPACE MISMATCH");
    let bare = with_step_context(refusal, || "step `s` dispatch.internal".to_string());
    assert_eq!(format!("{bare:#}"), "darkmux dispatch: RESUME WORKSPACE MISMATCH");
    let other = with_step_context(anyhow::anyhow!("boom"), || "step `s` dispatch.internal".to_string());
    assert_eq!(format!("{other:#}"), "step `s` dispatch.internal: boom");
}

fn resident(identifier: &str, model: &str, context: u64) -> darkmux_types::LoadedModel {
    darkmux_types::LoadedModel {
        identifier: identifier.to_string(),
        model: model.to_string(),
        status: "idle".to_string(),
        size: "1.00 GB".to_string(),
        context,
        queued: None,
    }
}

#[test]
fn decide_preflight_reuses_the_exact_identifier_at_sufficient_ctx() {
    let l = [resident("darkmux:qwen", "qwen", 262144)];
    assert_eq!(
        decide_preflight("qwen", None, 32768, &l),
        PreflightDecision::Reuse { identifier: "darkmux:qwen".into(), resident_ctx: 262144 }
    );
}

#[test]
fn decide_preflight_reloads_an_undersized_or_unreported_ctx() {
    for ctx in [1000_u64, 0] {
        let l = [resident("darkmux:qwen", "qwen", ctx)];
        assert_eq!(
            decide_preflight("qwen", None, 32768, &l),
            PreflightDecision::Reload { stale_identifier: "darkmux:qwen".into(), stale_ctx: ctx }
        );
    }
}

#[test]
fn decide_preflight_never_reuses_a_foreign_copy() {
    let l = [resident("qwen", "qwen", 262144)];
    assert_eq!(
        decide_preflight("qwen", None, 32768, &l),
        PreflightDecision::LoadFresh { foreign_identifier: Some("qwen".into()) }
    );
}

#[test]
fn decide_preflight_absent_model_loads_fresh_with_no_foreign() {
    let l = [resident("darkmux:other", "other", 32768)];
    assert_eq!(decide_preflight("qwen", None, 32768, &l), PreflightDecision::LoadFresh { foreign_identifier: None });
}

#[test]
fn decide_preflight_opt_out_identifier_is_matched_exactly() {
    let l = [resident("darkmux:qwen", "qwen", 262144)];
    assert!(matches!(
        decide_preflight("qwen", Some("my-qwen"), 32768, &l),
        PreflightDecision::LoadFresh { foreign_identifier: Some(_) }
    ));
    let l = [resident("my-qwen", "qwen", 262144)];
    assert!(matches!(
        decide_preflight("qwen", Some("my-qwen"), 32768, &l),
        PreflightDecision::Reuse { .. }
    ));
}

#[test]
fn decide_preflight_a_different_darkmux_instance_cannot_answer() {
    let l = [resident("darkmux:qwen-alt", "qwen", 262144)];
    assert!(matches!(
        decide_preflight("qwen", None, 32768, &l),
        PreflightDecision::LoadFresh { foreign_identifier: Some(_) }
    ));
}

/// A variant or path id loads under `darkmux:<id>`; LM Studio may list it under the base key (inferred: no
/// recorded `lms ps` row for such a load).
#[test]
fn decide_preflight_a_variant_id_reuses_its_own_load() {
    let l = [resident("darkmux:qwen/qwen3.8-27b@4bit", "qwen/qwen3.8-27b", 262144)];
    assert_eq!(
        decide_preflight("qwen/qwen3.8-27b@4bit", None, 262144, &l),
        PreflightDecision::Reuse { identifier: "darkmux:qwen/qwen3.8-27b@4bit".into(), resident_ctx: 262144 }
    );
}

#[test]
fn decide_preflight_a_path_id_reloads_its_own_undersized_load() {
    let id = "lmstudio-community/Qwen3-Coder-30B-MLX-4bit";
    let l = [resident(&format!("darkmux:{id}"), "qwen3-coder-30b", 4096)];
    assert_eq!(
        decide_preflight(id, None, 32768, &l),
        PreflightDecision::Reload { stale_identifier: format!("darkmux:{id}"), stale_ctx: 4096 }
    );
}

#[test]
fn decide_preflight_an_opt_out_identifier_on_another_model_is_not_ours() {
    let l = [resident("my-qwen", "phi-4", 262144)];
    assert_eq!(
        decide_preflight("qwen", Some("my-qwen"), 32768, &l),
        PreflightDecision::LoadFresh { foreign_identifier: None }
    );
}

#[test]
fn decide_preflight_a_load_named_by_its_own_key_is_never_ours() {
    let l = [resident("qwen", "qwen", 1000)];
    assert_eq!(
        decide_preflight("qwen", Some("qwen"), 32768, &l),
        PreflightDecision::LoadFresh { foreign_identifier: Some("qwen".into()) }
    );
}

#[test]
fn decide_preflight_an_explicit_darkmux_identifier_on_another_model_is_not_reused() {
    let l = [resident("darkmux:coder", "qwen3.6-27b", 262144)];
    assert_eq!(
        decide_preflight("qwen/qwen3.8-27b", Some("darkmux:coder"), 32768, &l),
        PreflightDecision::LoadFresh { foreign_identifier: None }
    );
}

#[test]
fn decide_preflight_an_explicit_identifier_never_reuses_another_quantization() {
    let l = [resident("darkmux:coder", "q", 262144)];
    assert_eq!(
        decide_preflight("q@4bit", Some("darkmux:coder"), 32768, &l),
        PreflightDecision::LoadFresh { foreign_identifier: None }
    );
}

#[test]
fn decide_preflight_normalizes_a_namespaced_profile_id() {
    let l = [resident("darkmux:qwen", "qwen", 32768)];
    assert!(matches!(
        decide_preflight("darkmux:qwen", None, 32768, &l),
        PreflightDecision::Reuse { .. }
    ));
}


    fn ps_state(pid: u32) -> Option<String> {
        let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }

    #[test]
    fn reap_bounded_reaps_a_child_that_exits() {
        let mut child = std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        assert_eq!(reap_bounded(&mut child, Duration::from_secs(5), Duration::from_millis(10)), ReapOutcome::Exited);
    }

    #[test]
    fn reap_bounded_kills_a_child_that_outlives_the_grace() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let started = Instant::now();
        assert_eq!(reap_bounded(&mut child, Duration::from_millis(200), Duration::from_millis(10)), ReapOutcome::Killed);
        assert!(started.elapsed() < Duration::from_secs(5), "bounded: {:?}", started.elapsed());
    }

    #[test]
    fn a_dropped_unwaited_cli_child_is_reaped_not_left_a_zombie() {
        let child = std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let pid = child.id();
        let wrapped = ReapedChild(Some(child));
        // The probe can fail: exited and not yet waited on, it is a zombie.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ps_state(pid).is_some_and(|s| s.starts_with('Z')) {
            assert!(Instant::now() < deadline, "the child never became a zombie: {:?}", ps_state(pid));
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(wrapped);
        let deadline = Instant::now() + Duration::from_secs(5);
        while ps_state(pid).is_some_and(|s| s.starts_with('Z')) {
            assert!(Instant::now() < deadline, "still a zombie after the drop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }


    #[test]
    fn a_zero_inactivity_budget_yields_a_deadline_that_never_expires_in_practice() {
        let now = Instant::now();
        let unbounded = inactivity_deadline_after(0, Duration::ZERO);
        assert!(unbounded > now + Duration::from_secs(365 * 24 * 3600), "0 must be unbounded");
        let bounded = inactivity_deadline_after(600, Duration::ZERO);
        assert!(bounded > now + Duration::from_secs(599) && bounded < now + Duration::from_secs(700));
    }

    #[test]
    fn an_unrepresentable_inactivity_budget_reads_as_unbounded_instead_of_panicking() {
        let now = Instant::now();
        for secs in [u64::MAX, u64::MAX / 2, 9_300_000_000_000_000_000] {
            let deadline = inactivity_deadline_after(secs, Duration::from_secs(5));
            assert!(deadline > now + Duration::from_secs(365 * 24 * 3600), "{secs} must be unbounded");
        }
        let bounded = inactivity_deadline_after(600, Duration::from_secs(5));
        assert!(bounded > now + Duration::from_secs(604) && bounded < now + Duration::from_secs(700));
    }

    #[test]
    fn the_watchdog_does_not_expire_on_a_zero_budget_deadline() {
        let deadline = Mutex::new(inactivity_deadline_after(0, Duration::ZERO));
        let done = AtomicBool::new(false);
        let abandoned = AtomicBool::new(false);
        let done_ref = &done;
        let wake = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(1200));
                done_ref.store(true, Ordering::SeqCst);
            });
            wait_for_watchdog_wake(&deadline, &done, &abandoned)
        });
        assert!(matches!(wake, WatchdogWake::Done), "a zero budget must never expire the deadline");
    }


    fn install_docker_that_never_shows_the_container(dir: &TempDir) -> Option<String> {
        let path = dir.path().join("docker");
        std::fs::write(&path, "#!/bin/sh\n[ \"$1\" = kill ] && exit 1\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::process::Command::new(&path).arg("warm-up").status().unwrap();
        let prev = std::env::var("PATH").ok();
        unsafe { std::env::set_var("PATH", format!("{}:{}", dir.path().display(), prev.clone().unwrap_or_default())) };
        prev
    }

    #[test]
    #[serial]
    fn the_watchdog_keeps_watching_after_its_kill_found_no_container() {
        let dir = TempDir::new().unwrap();
        let prev_path = install_docker_that_never_shows_the_container(&dir);
        let abandoned = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let timeout_fired = Arc::new(AtomicBool::new(false));
        let (_guard, handle) = spawn_guarded_watchdog(
            &abandoned,
            docker_sandbox("darkmux-test-late-container"),
            Arc::new(Mutex::new(Instant::now())),
            Arc::clone(&done),
            Arc::clone(&timeout_fired),
            Arc::new(AtomicU8::new(KillDisposition::Unconfirmed.code())),
            600,
        );
        // The kill cycle (five attempts with backoff) takes about 4 s; wait past it.
        thread::sleep(Duration::from_secs(6));
        let still_watching = !handle.is_finished();
        let fired_while_waiting = timeout_fired.load(Ordering::SeqCst);
        done.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        restore_path(prev_path);
        assert!(still_watching, "the watchdog returned after an Absent kill and left a later container unwatched");
        assert!(!fired_while_waiting, "a re-armed watchdog has not timed out the dispatch");
        assert_eq!(handle.join().unwrap(), WatchdogWake::Done);
    }

    #[test]
    fn the_watchdog_re_arms_only_on_an_expired_deadline_an_absent_kill_and_an_open_wait() {
        let wakes = [WatchdogWake::Done, WatchdogWake::Abandoned, WatchdogWake::DeadlineExpired];
        let kills = [KillDisposition::Confirmed, KillDisposition::Absent, KillDisposition::Unconfirmed];
        for wake in wakes {
            for kill in kills {
                for done in [false, true] {
                    let expected = wake == WatchdogWake::DeadlineExpired && kill == KillDisposition::Absent && !done;
                    let start = Instant::now();
                    let deadline = Mutex::new(start);
                    let timeout_fired = AtomicBool::new(true);
                    let rearmed = rearm_after_absent_kill(
                        wake,
                        &AtomicU8::new(kill.code()),
                        &AtomicBool::new(done),
                        &timeout_fired,
                        &deadline,
                        600,
                    );
                    let case = format!("wake={wake:?} kill={kill:?} done={done}");
                    assert_eq!(rearmed, expected, "{case}");
                    assert_eq!(timeout_fired.load(Ordering::SeqCst), !expected, "{case}: timeout_fired cleared only on a re-arm");
                    let new_deadline = *lock_deadline(&deadline);
                    if expected {
                        assert!(new_deadline >= start + Duration::from_secs(599), "{case}: a re-arm grants a full budget");
                    } else {
                        assert_eq!(new_deadline, start, "{case}: no re-arm leaves the deadline alone");
                    }
                }
            }
        }
    }

#[test]
fn join_within_gives_up_on_a_thread_that_outlives_the_bound() {
    let (release, parked) = std::sync::mpsc::channel::<()>();
    let handle = thread::spawn(move || {
        let _ = parked.recv();
        7
    });
    let started = Instant::now();
    let joined = join_within(handle, Duration::from_millis(100));
    let waited = started.elapsed();
    drop(release);
    assert!(joined.is_none(), "a thread still running at the bound is detached");
    assert!(waited < Duration::from_secs(2), "the join returned at the bound, not at thread exit: {waited:?}");
}

#[test]
fn join_within_returns_the_value_of_a_thread_that_finishes_in_time() {
    let handle = thread::spawn(|| 7);
    assert_eq!(join_within(handle, Duration::from_secs(5)).map(|r| r.ok()), Some(Some(7)));
}

#[test]
fn join_within_reports_a_panicked_thread_as_joined_err() {
    let handle = thread::spawn(|| -> u8 { panic!("sampler boom") });
    let joined = join_within(handle, Duration::from_secs(5));
    assert!(matches!(joined, Some(Err(_))), "a panic is a finished thread, not a timeout");
}

#[test]
#[serial]
fn the_sampler_join_bound_is_derived_from_the_load_timeout_and_the_list_bound() {
    let k = "DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS";
    let prev = std::env::var(k).ok();
    let list = darkmux_profiles::gestalt_host::DEFAULT_LIST_BOUND;
    unsafe { std::env::remove_var(k) };
    // The default load timeout is 600 s: 600 + 2 x 30 + 5 = 665 s.
    assert_eq!(sampler_join_bound(), Duration::from_secs(600) + 2 * list + Duration::from_secs(5));
    unsafe { std::env::set_var(k, "45") };
    assert_eq!(sampler_join_bound(), Duration::from_secs(45) + 2 * list + Duration::from_secs(5));
    unsafe {
        match prev {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}

#[test]
fn join_sampler_gives_a_ladder_only_for_a_sampler_that_finished() {
    let ladder = crate::thermal_governor::ThermalLadderSummary { serious_episodes: 2, current_duty_delay_ms: 500 };
    let done = thread::spawn(move || (HostStats::default(), HostExtras::default(), ladder));
    assert_eq!(join_sampler(done, Duration::from_secs(5)).2, Some(ladder));

    let panicked = thread::spawn(|| -> SamplerOutcome { panic!("sampler boom") });
    assert_eq!(join_sampler(panicked, Duration::from_secs(5)).2, None);

    let (release, parked) = std::sync::mpsc::channel::<()>();
    let hung = thread::spawn(move || {
        let _ = parked.recv();
        (HostStats::default(), HostExtras::default(), ladder)
    });
    let started = Instant::now();
    assert_eq!(join_sampler(hung, Duration::from_millis(100)).2, None, "a hung sampler records no ladder");
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(release);
}

#[test]
fn teardown_returns_at_the_sampler_bound_when_the_sampler_hangs() {
    let done = AtomicBool::new(false);
    let sampler_stop = AtomicBool::new(false);
    let stop_flag = AtomicBool::new(false);
    let watchdog = thread::spawn(|| WatchdogWake::Done);
    let (release, parked) = std::sync::mpsc::channel::<()>();
    let sampler = thread::spawn(move || {
        let _ = parked.recv();
        (HostStats::default(), HostExtras::default(), crate::thermal_governor::ThermalLadderSummary::default())
    });
    let tailer = thread::spawn(TrajectorySummary::default);
    let started = Instant::now();
    teardown_container_threads(
        Some(&docker_sandbox("darkmux-test-no-such-container")),
        &done,
        watchdog,
        SamplerThread { stop: &sampler_stop, handle: sampler, bound: Duration::from_millis(100) },
        &stop_flag,
        tailer,
    );
    let waited = started.elapsed();
    drop(release);
    assert!(waited < Duration::from_secs(4), "teardown returned at the sampler bound, not at thread exit: {waited:?}");
    assert!(done.load(Ordering::SeqCst) && sampler_stop.load(Ordering::SeqCst) && stop_flag.load(Ordering::SeqCst));
}

// (#3074) `dispatch()` cannot be driven in-process, so the sampler's join sites are pinned in its source.
#[test]
fn every_sampler_join_in_dispatch_is_the_bounded_one() {
    let src = include_str!("dispatch_internal.rs");
    assert!(!src.contains("sampler_handle.join()"), "an unbounded join of the sampler thread returned");
    assert_eq!(
        src.matches("join_sampler(sampler_handle, sampler_join_bound())").count(),
        1,
        "dispatch completion must join the sampler through join_sampler with the derived bound"
    );
    assert_eq!(
        src.matches("bound: sampler_join_bound(),").count(),
        1,
        "the early-exit teardown hands the sampler over with the derived bound"
    );
    assert_eq!(
        src.matches("let trajectory_summary = threads.teardown(").count(),
        2,
        "both early exits tear down through that one teardown"
    );
}


    fn probe_with_fake_docker(body: &str, timeout: Duration) -> (Option<DockerRuntimeStatus>, Duration) {
        let dir = TempDir::new().unwrap();
        let docker = dir.path().join("docker");
        std::fs::write(&docker, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prev = std::env::var("PATH").ok();
        // SAFETY: callers are #[serial].
        unsafe { std::env::set_var("PATH", format!("{}:{}", dir.path().display(), prev.clone().unwrap_or_default())) };
        let started = Instant::now();
        let got = probe_docker_daemon(timeout);
        let took = started.elapsed();
        unsafe {
            match prev {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
        (got, took)
    }

    #[test]
    #[serial]
    fn a_docker_version_that_hangs_is_bounded_and_reads_as_unreachable() {
        let (got, took) = probe_with_fake_docker("exec sleep 8", Duration::from_millis(300));
        assert!(took < Duration::from_secs(5), "the probe waited {took:?} on a docker that never answers");
        match got {
            Some(DockerRuntimeStatus::DaemonUnreachable(why)) => {
                assert!(why.contains("did not answer"), "the reason must say docker did not answer: {why}")
            }
            other => panic!("a hung docker must read as DaemonUnreachable, got {other:?}"),
        }
    }

    #[test]
    #[serial]
    fn a_docker_version_that_fails_reports_its_stderr() {
        let (got, _) = probe_with_fake_docker("echo 'Cannot connect to the Docker daemon' >&2; exit 1", Duration::from_secs(5));
        assert_eq!(got, Some(DockerRuntimeStatus::DaemonUnreachable("Cannot connect to the Docker daemon".into())));
    }

    #[test]
    #[serial]
    fn a_docker_version_that_answers_means_the_daemon_is_up() {
        let (got, _) = probe_with_fake_docker("echo 27.3.1", Duration::from_secs(5));
        assert_eq!(got, None);
    }

#[test]
fn a_text_mode_dispatch_never_reads_its_stdout_as_an_envelope() {
    let text = "dispatching to model: m\n\n--- final assistant message ---\nOK\n".to_string();
    let enriched = std::cell::Cell::new(false);
    let out = super::runtime_stdout_for_caller(false, text.clone(), |s| {
        enriched.set(true);
        s
    });
    assert_eq!(out, text, "text mode prints the runtime's own summary unchanged");
    assert!(!enriched.get(), "text mode never parses stdout as an envelope");
}

#[test]
fn a_json_dispatch_still_enriches_its_envelope() {
    let out = super::runtime_stdout_for_caller(true, r#"{"result":"stop"}"#.to_string(), |s| format!("{s}+enriched"));
    assert_eq!(out, r#"{"result":"stop"}+enriched"#);
}


/// The `-` substitution cannot fire for a session id: the wire form never carries one.
#[test]
fn the_container_name_is_the_prefix_and_the_wire_form_unchanged() {
    let session = crate::test_session("a+b/c d_e.f-g");
    let wire = session.wire();
    assert!(wire.contains('_') && wire.contains('.') && wire.contains('-'), "premise: {wire}");
    assert_eq!(super::container_name_for(&session), format!("darkmux-dispatch-{wire}"));
}

#[test]
fn the_feedback_templates_are_null_unless_the_role_declares_some() {
    let mut role: crate::types::Role = serde_json::from_str(
        r#"{"id":"r","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
    )
    .unwrap();
    role.feedback_templates = None;
    assert_eq!(super::feedback_templates_json(&role), serde_json::Value::Null, "none declared");
    role.feedback_templates = Some(Default::default());
    assert_eq!(super::feedback_templates_json(&role), serde_json::Value::Null, "an empty set");
    role.feedback_templates = Some([("k".to_string(), "v".to_string())].into_iter().collect());
    assert_eq!(super::feedback_templates_json(&role), serde_json::json!({"k": "v"}), "a declared set");
}

#[test]
fn the_compaction_threshold_is_the_earliest_trigger_the_runtime_fires_at() {
    let args = |abs: Option<u32>, ratio: Option<f32>, window: Option<u32>| crate::dispatch::CompactionDispatchArgs {
        threshold_tokens: abs,
        threshold_ratio: ratio,
        context_window: window,
        ..Default::default()
    };
    let t = |a: &crate::dispatch::CompactionDispatchArgs| super::effective_compaction_threshold(a);
    assert_eq!(t(&args(Some(1000), Some(0.5), Some(4000))), Some(1000), "absolute below the ratio");
    assert_eq!(t(&args(Some(3000), Some(0.5), Some(4000))), Some(2000), "ratio below the absolute");
    assert_eq!(t(&args(Some(3000), None, Some(4000))), Some(3000), "absolute alone");
    assert_eq!(t(&args(None, Some(0.75), Some(4000))), Some(3000), "ratio alone");
    assert_eq!(t(&args(None, None, Some(4000))), Some(2000), "half the window");
    assert_eq!(t(&args(None, Some(0.75), None)), None, "a ratio with no window");
    assert_eq!(t(&args(None, None, None)), None, "nothing to draw");
}

#[test]
fn a_reading_joins_the_utilization_series_when_any_of_its_three_was_read() {
    let none = crate::host_probe::HostSampleFull::default();
    assert!(super::host_sample_at(7, &none).is_none());
    for (cpu, mem, gpu) in [(Some(1), None, None), (None, Some(2), None), (None, None, Some(3))] {
        let s = crate::host_probe::HostSampleFull { cpu_pct: cpu, mem_pct: mem, gpu_pct: gpu, ..Default::default() };
        let at = super::host_sample_at(7, &s).unwrap_or_else(|| panic!("{cpu:?} {mem:?} {gpu:?}"));
        assert_eq!((at.at_ms, at.cpu, at.mem, at.gpu), (7, cpu, mem, gpu));
    }
}

#[test]
fn a_reading_joins_the_extras_series_when_it_read_power_or_thermal() {
    let none = crate::host_probe::HostSampleFull::default();
    assert!(super::host_extra_at(7, &none).is_none());
    let power = crate::host_probe::PowerSample::rails(1.0, 2.0, 3.0);
    let with_power = crate::host_probe::HostSampleFull { power: Some(power), ..Default::default() };
    let at = super::host_extra_at(7, &with_power).expect("power alone");
    assert_eq!((at.at_ms, at.power, at.thermal), (7, Some(power), None));
    let thermal = crate::host_probe::ThermalSample { state: "fair".to_string(), cpu_speed_limit_pct: 100 };
    let with_thermal = crate::host_probe::HostSampleFull { thermal: Some(thermal.clone()), ..Default::default() };
    let at = super::host_extra_at(7, &with_thermal).expect("thermal alone");
    assert_eq!((at.power, at.thermal), (None, Some(thermal)));
}

#[test]
fn the_sampler_nap_ends_at_the_stop_flag() {
    let stop = Arc::new(AtomicBool::new(true));
    let t0 = Instant::now();
    assert!(super::nap_until_stopped(&stop), "already stopped");
    assert!(t0.elapsed() < Duration::from_millis(100), "{:?}", t0.elapsed());

    let stop = Arc::new(AtomicBool::new(false));
    let raiser = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            stop.store(true, Ordering::SeqCst);
        })
    };
    let t0 = Instant::now();
    assert!(super::nap_until_stopped(&stop), "stopped mid-nap");
    assert!(t0.elapsed() < super::TELEMETRY_SAMPLE_INTERVAL, "returned before the full interval: {:?}", t0.elapsed());
    raiser.join().unwrap();
}

#[test]
fn container_reply_is_the_envelopes_final_assistant_or_the_text_output() {
    // (#3264) The text a channel-markup check reads from a container run.
    let envelope = r#"{"result":"stop","final_assistant":"to=self<|message|>x","trajectory_path":null}"#;
    assert_eq!(container_reply(true, envelope), "to=self<|message|>x");
    // Text mode: the runtime's summary, the reply under its own header.
    let text = "dispatching to model: m\n\n--- final assistant message ---\nto=self<|message|>x\n\n--- run ---\nresult: stop\n";
    assert!(container_reply(false, text).starts_with("to=self<|message|>x"), "{:?}", container_reply(false, text));
    assert_eq!(container_reply(false, "dispatching to model: m\n\n--- dispatch failed ---\n"), "");
    assert_eq!(container_reply(true, "not an envelope"), "");
    assert_eq!(container_reply(true, r#"{"result":"error","final_assistant":null}"#), "");
}

    // (#3363) A child of this module in its own file, so `dispatch_internal.rs` keeps exactly one test module.
    #[path = "dispatch_lab_role_tests.rs"]
    mod lab_role_tests;

/// (#3559) A process tree in its own process group listening on `host`, killed with its group on drop.
#[cfg(unix)]
struct Listening {
    child: std::process::Child,
    port: u16,
}

#[cfg(unix)]
impl Listening {
    fn on(host: &str) -> Self {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let script = format!("import socket, time\ns = socket.socket(); s.bind(('{host}', 0)); s.listen()\nprint(s.getsockname()[1], flush=True)\ntime.sleep(30)");
        let mut child = std::process::Command::new("/usr/bin/python3")
            .args(["-c", &script])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        Listening { port: line.trim().parse().unwrap(), child }
    }
}

#[cfg(unix)]
impl Drop for Listening {
    fn drop(&mut self) {
        // SAFETY: a signal to the process group this test started.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
#[test]
fn a_dispatch_on_the_host_listening_beyond_the_loopback_is_stopped() {
    let seatbelt = |name: &str| darkmux_sandbox::SandboxHandle { backend: darkmux_sandbox::BackendKind::Seatbelt, id: name.into() };
    let wide = Listening::on("0.0.0.0");
    let stop = DispatchStop::new(seatbelt("darkmux-dispatch-b3559-wide"));
    let watch = watch_dispatch_listeners(&stop.sandbox, wide.child.id(), &stop, String::new());
    assert!(watch.is_some(), "a sandbox on the host is watched");
    let deadline = Instant::now() + crate::sandbox_listeners::CHECK_EVERY * 5;
    while !stop.is_requested() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    drop(watch);
    let why = stop.reason().unwrap_or_default();
    assert!(why.contains(&format!("0.0.0.0:{}", wide.port)), "{why}");

    let near = Listening::on("127.0.0.1");
    let stop = DispatchStop::new(seatbelt("darkmux-dispatch-b3559-near"));
    let watch = watch_dispatch_listeners(&stop.sandbox, near.child.id(), &stop, String::new());
    thread::sleep(crate::sandbox_listeners::CHECK_EVERY * 2 + Duration::from_millis(200));
    drop(watch);
    assert_eq!(stop.reason(), None, "a loopback listener stopped the dispatch");
    assert!(watch_dispatch_listeners(&docker_sandbox("darkmux-dispatch-b3559"), near.child.id(), &stop, String::new()).is_none(), "a container is not watched");
}

/// Source-pinned: it needs a live sandbox.
#[test]
fn dispatch_watches_its_listeners_from_spawn_to_the_wait() {
    let full = include_str!("dispatch_internal.rs");
    let src = &full[..full.rfind("mod tests;").unwrap()];
    let pos = |needle: &str| src.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let started = pos("let listener_watch = watch_dispatch_listeners(&launched.sandbox, launched.child.id(), &local_stop, run.sandbox.way_back_to_docker());");
    assert!(pos("let local_stop = DispatchStop::new(launched.sandbox.clone());") < started);
    assert!(started < pos("let output = match launched.child.wait_with_output() {"));
    let ended = pos("drop(listener_watch);");
    assert!(pos("let output = match launched.child.wait_with_output() {") < ended);
    assert!(ended < pos("if run_was_killed(&local_stop, output.status.success()) {"));
}

#[test]
#[serial]
fn a_dispatch_the_listener_watch_stopped_closes_as_an_error_naming_the_listener() {
    darkmux_types::interrupt::reset_for_test();
    let held = [(4321, darkmux_platform::PortListener { addr: Some("0.0.0.0".parse().unwrap()), text: "0.0.0.0".into(), scope: None, pid: Some(8) })];
    let why = crate::sandbox_listeners::exposure_reason(darkmux_sandbox::BackendKind::Seatbelt, "a dispatch", &held).unwrap();
    let stop = DispatchStop::new(docker_sandbox("darkmux-dispatch-b3559-record"));
    stop.request(why);
    assert!(run_was_killed(&stop, false), "a stopped dispatch that did not exit cleanly was killed");
    let err = killed_mid_run_error(&docker_sandbox("darkmux-dispatch-b3559-record"), &stop);
    let (payload, _) = super::ended_mid_run_terminal(&format!("{err:#}"), 10, &super::TrajectorySummary::default(), None, None, None);
    assert_eq!(payload.action(), darkmux_flow::FlowAction::DispatchError);
    let payload = serde_json::to_value(payload).unwrap();
    let error = payload["error"].as_str().unwrap_or_default();
    assert!(error.contains("0.0.0.0:4321 (pid 8)") && error.contains("#3559"), "{payload}");
    assert!(!error.contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{error}");
}

#[test]
fn an_on_host_inactivity_timeout_names_its_sandbox_not_a_container() {
    let marker = |sandbox: &darkmux_sandbox::SandboxHandle, kill| inactivity_timeout_stderr(sandbox, 600, builtin_budget_source(), kill, "boom");
    for kind in [darkmux_sandbox::BackendKind::Landlock, darkmux_sandbox::BackendKind::Seatbelt] {
        let sandbox = darkmux_sandbox::SandboxHandle { backend: kind, id: "darkmux-dispatch-b3567".to_string() };
        let named = format!("the `{}` sandbox `darkmux-dispatch-b3567`", darkmux_sandbox::setting_value(kind));
        let confirmed = marker(&sandbox, KillDisposition::Confirmed);
        let absent = marker(&sandbox, KillDisposition::Absent);
        let unconfirmed = marker(&sandbox, KillDisposition::Unconfirmed);
        for text in [&confirmed, &absent, &unconfirmed] {
            assert!(text.contains(super::INACTIVITY_TIMEOUT_MARKER) && text.contains("boom"), "{text}");
            assert!(!text.contains("container") && !text.contains("docker"), "{text}");
        }
        assert!(confirmed.contains(&format!("{named} was ended by the watchdog")), "{confirmed}");
        assert!(absent.contains(&format!("the watchdog did not find {named} to end")) && absent.contains("nothing was stopped"), "{absent}");
        assert!(!absent.to_lowercase().contains("still be running and holding"), "{absent}");
        assert!(unconfirmed.contains(&format!("COULD NOT CONFIRM {named} stopped")), "{unconfirmed}");
        assert!(unconfirmed.contains("may still be running and holding its model load"), "{unconfirmed}");
    }
    let docker = docker_sandbox("darkmux-dispatch-b3567");
    assert!(marker(&docker, KillDisposition::Confirmed).contains("container `darkmux-dispatch-b3567` was killed by the watchdog"));
    assert!(marker(&docker, KillDisposition::Absent).contains("while `docker run` was still pulling the image"));
    assert!(marker(&docker, KillDisposition::Unconfirmed).contains("(`docker kill`, then `docker rm -f`) — it may still be running and holding its model load; check `docker ps`"));
}

#[test]
fn an_on_host_watchdog_give_up_names_its_sandbox_not_a_container() {
    use std::os::unix::process::ExitStatusExt;
    let landlock = darkmux_sandbox::SandboxHandle { backend: darkmux_sandbox::BackendKind::Landlock, id: "darkmux-dispatch-b3567".to_string() };
    let named = "the `landlock` sandbox `darkmux-dispatch-b3567`";
    let absent = KillOutcome::Absent { attempts: 5 }.warning(&landlock).unwrap();
    let unconfirmed = KillOutcome::Unconfirmed { attempts: 5, last_error: "it went wrong".into() }.warning(&landlock).unwrap();
    for text in [&absent, &unconfirmed] {
        assert!(!text.contains("container") && !text.contains("docker"), "{text}");
    }
    assert!(absent.contains(&format!("did not find {named} across 5 attempts — nothing was ended")), "{absent}");
    assert!(unconfirmed.contains(&format!("could not confirm {named} stopped after 5 attempts")), "{unconfirmed}");
    assert!(unconfirmed.contains("may still be running and holding its model load") && unconfirmed.contains("Last error: it went wrong"), "{unconfirmed}");
    assert_eq!(KillOutcome::Confirmed { attempts: 1 }.warning(&landlock), None);

    let status = std::process::ExitStatus::from_raw(1 << 8);
    let e = std::io::Error::from(std::io::ErrorKind::NotFound);
    assert_eq!(KillStep::Kill.exited_silently(&landlock, &status), format!("the kill of {named} exited without a message (exit status: 1)"));
    assert_eq!(KillStep::Remove.exited_silently(&landlock, &status), format!("the remove of {named} exited without a message (exit status: 1)"));
    assert_eq!(KillStep::Remove.could_not_run(&landlock, &e), format!("could not run the remove of {named}: entity not found"));

    let docker = docker_sandbox("c");
    assert_eq!(KillStep::Kill.exited_silently(&docker, &status), "`docker kill c` exited without a message (exit status: 1)");
    assert_eq!(KillStep::Remove.exited_silently(&docker, &status), "`docker rm -f c` exited without a message (exit status: 1)");
    assert_eq!(KillStep::Kill.could_not_run(&docker, &e), "could not run `docker`: entity not found");
    assert_eq!(
        KillOutcome::Absent { attempts: 5 }.warning(&docker).unwrap(),
        "darkmux dispatch: ⚠ the inactivity watchdog found NO container named `c` across 5 attempts — nothing was killed. \
         Its container is probably still being created (an `--image` pulled inline by `docker run` can take longer than \
         the inactivity budget), so the watchdog re-arms for a full budget and keeps watching it. (#2232, #2252)"
    );
    assert_eq!(
        KillOutcome::Unconfirmed { attempts: 5, last_error: "it went wrong".into() }.warning(&docker).unwrap(),
        "darkmux dispatch: ⚠ the inactivity watchdog could not confirm container `c` stopped after 5 attempts \
         (`docker kill`, then `docker rm -f`) — it may still be running and holding its model load. Check `docker ps` \
         and stop it by hand. Last docker error: it went wrong (#2232)"
    );
}

#[test]
fn a_containers_kill_dispositions_are_as_they_were() {
    assert_eq!(container_kill_disposition("c", KillDisposition::Confirmed), "container `c` was killed by the watchdog");
    assert_eq!(
        container_kill_disposition("c", KillDisposition::Absent),
        "the watchdog found NO container named `c` to kill across 5 attempts — nothing was stopped, and the deadline \
         may have fired while `docker run` was still pulling the image"
    );
    assert_eq!(
        container_kill_disposition("c", KillDisposition::Unconfirmed),
        "the watchdog COULD NOT CONFIRM container `c` stopped after 5 attempts (`docker kill`, then `docker rm -f`) — \
         it may still be running and holding its model load; check `docker ps`"
    );
}

#[test]
#[serial]
fn an_on_host_dispatch_ended_mid_run_names_its_sandbox_not_a_container() {
    darkmux_types::run_in_own_process!();
    darkmux_types::interrupt::reset_for_test();
    let on_host = |kind| darkmux_sandbox::SandboxHandle { backend: kind, id: "darkmux-dispatch-b3567".to_string() };
    for kind in [darkmux_sandbox::BackendKind::Landlock, darkmux_sandbox::BackendKind::Seatbelt] {
        let stop = DispatchStop::new(on_host(kind));
        stop.request("the program listened on 0.0.0.0:4321".to_string());
        let stopped = format!("{:#}", killed_mid_run_error(&on_host(kind), &stop));
        darkmux_types::interrupt::raise_for_test();
        let signaled = format!("{:#}", killed_mid_run_error(&on_host(kind), &DispatchStop::new(on_host(kind))));
        darkmux_types::interrupt::reset_for_test();
        for err in [&stopped, &signaled] {
            assert!(!err.contains("container"), "{err}");
            assert!(err.contains(&format!("the `{}` sandbox `darkmux-dispatch-b3567`", darkmux_sandbox::setting_value(kind))), "{err}");
        }
        assert!(stopped.contains("was stopped (the program listened on 0.0.0.0:4321)"), "{stopped}");
        for err in [&stopped, &signaled] {
            assert!(err.ends_with("was ended mid-run"), "{err}");
        }
        assert!(signaled.contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{signaled}");
    }
    let docker = docker_sandbox("c");
    let stop = DispatchStop::new(docker.clone());
    stop.request("a phase stop".to_string());
    darkmux_types::interrupt::raise_for_test();
    let signaled = format!("{:#}", killed_mid_run_error(&docker, &DispatchStop::new(docker.clone())));
    darkmux_types::interrupt::reset_for_test();
    assert_eq!(signaled, format!("darkmux-runtime container dispatch {} (SIGINT/SIGTERM/SIGHUP): the container `c` was killed mid-run", darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL));
    assert_eq!(
        format!("{:#}", killed_mid_run_error(&docker, &stop)),
        "darkmux-runtime container dispatch was stopped (a phase stop) : the container `c` was killed mid-run"
    );
}

#[test]
fn a_palette_without_write_or_edit_is_read_only() {
    let palette = |allow: &[&str], deny: &[&str]| crate::types::ToolPalette {
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: deny.iter().map(|s| s.to_string()).collect(),
    };
    assert!(palette_is_read_only(&palette(&["read", "exec"], &["edit", "write"])));
    assert!(palette_is_read_only(&palette(&["read", "create_finding"], &[])));
    assert!(palette_is_read_only(&palette(&[], &["exec"])), "no tools at all writes nothing");
    assert!(!palette_is_read_only(&palette(&["read", "write"], &[])));
    assert!(!palette_is_read_only(&palette(&["read", "edit"], &["write"])));
    assert!(!palette_is_read_only(&palette(&[], &[])), "an empty palette is the whole catalog");
    assert!(palette_is_read_only(&palette(&["read", "edit"], &["edit"])), "deny wins");
}

#[test]
fn a_dispatch_of_a_role_that_cant_write_mounts_the_workspace_read_only() {
    let with_role = |id: &str, asked: bool| {
        let mut opts = dispatch_preflight_probe_opts();
        opts.role_id = id.to_string();
        opts.workspace_read_only = asked;
        workspace_read_only_for(&opts)
    };
    for id in ["researcher", "code-reviewer", "crawler"] {
        assert!(with_role(id, false), "{id}");
    }
    for id in ["coder", "analyst"] {
        assert!(!with_role(id, false), "{id}");
        assert!(with_role(id, true), "{id}, asked");
    }
    assert!(!with_role("no-such-role", false));
}

mod workspace_changes_wiring {
    use crate::workspace_changes::{EnvelopeWorkspaceChanges, WorkspaceBaseline};
    use darkmux_flow::payload::WorkspaceMethod;

    fn one_file_written() -> EnvelopeWorkspaceChanges {
        let ws = tempfile::TempDir::new().unwrap();
        let baseline = WorkspaceBaseline::take(ws.path(), None);
        std::fs::write(ws.path().join("calc.py"), "def add(a, b):\n    return a + b\n").unwrap();
        baseline.measure()
    }

    fn enriched(workspace: Option<EnvelopeWorkspaceChanges>) -> serde_json::Value {
        let out = super::super::enrich_envelope_with_summary(
            r#"{"result":"stop"}"#.to_string(),
            "m",
            &super::summary_with(vec![]),
            &super::super::HostStats::default(),
            &super::no_extras(),
            super::no_findings_dir(),
            super::test_bounds(),
            None,
            workspace,
        );
        serde_json::from_str(&out).unwrap()
    }

    #[test]
    fn a_fresh_tempdir_dispatch_that_writes_one_file_says_so_in_its_envelope() {
        let v = enriched(Some(one_file_written()));
        let w = &v["workspace_changes"];
        assert_eq!(w["method"], "snapshot", "{v}");
        assert_eq!(w["files_changed"], 1);
        assert_eq!(w["lines_added"], 2);
        assert_eq!(w["lines_removed"], 0);
        assert_eq!(w["files"][0]["path"], "calc.py");
        assert_eq!(w["files"][0]["change"], "added");
        assert_eq!(w["files_omitted"], 0);
    }

    #[test]
    fn a_dispatch_that_changed_nothing_reads_zero_not_null() {
        let ws = tempfile::TempDir::new().unwrap();
        std::fs::write(ws.path().join("calc.py"), "x\n").unwrap();
        let v = enriched(Some(WorkspaceBaseline::take(ws.path(), None).measure()));
        assert_eq!(v["workspace_changes"]["files_changed"], 0, "{v}");
        assert_eq!(v["workspace_changes"]["not_measured"], serde_json::Value::Null);
        assert_eq!(v["workspace_changes"]["files"], serde_json::json!([]));
    }

    #[test]
    fn an_envelope_with_no_workspace_carries_no_block() {
        let v = enriched(None);
        assert!(v.get("workspace_changes").is_none(), "{v}");
    }

    #[test]
    fn the_terminal_record_carries_the_counts_and_no_file_list() {
        let changes = one_file_written();
        let payload = super::super::build_dispatch_complete_payload(
            10,
            "",
            "",
            0,
            &super::super::TrajectorySummary::default(),
            None,
            &super::super::HostStats::default(),
            &super::no_extras(),
            None,
            None,
            Some(changes.summary.clone()),
        );
        assert_eq!(payload.workspace_changes.as_ref(), Some(&changes.summary));
        let wire = serde_json::to_value(&payload).unwrap();
        assert_eq!(wire["workspace_changes"]["files_changed"], 1, "{wire}");
        assert!(!wire.to_string().contains("calc.py"), "no path reaches the flow stream: {wire}");
        for value in wire["workspace_changes"].as_object().unwrap().values() {
            let text = value.to_string();
            assert!(!text.contains('/') && !text.contains(".py"), "a path-like value on the stream: {text}");
        }
    }

    #[test]
    fn a_killed_runs_error_record_describes_the_workspace() {
        let changes = one_file_written();
        let (payload, level) = super::super::ended_mid_run_terminal(
            "the container was killed",
            5,
            &super::super::TrajectorySummary::default(),
            None,
            None,
            Some(changes.summary.clone()),
        );
        assert!(matches!(level, darkmux_flow::Level::Error));
        let darkmux_flow::Payload::DispatchError(p) = payload else { panic!("a dispatch.error") };
        assert_eq!(p.workspace_changes.map(|w| (w.method, w.files_changed)), Some((WorkspaceMethod::Snapshot, Some(1))));
    }

    /// The container path's wiring needs a live container, so it is source-pinned.
    #[test]
    fn the_container_path_reads_the_workspace_before_the_launch_and_at_every_terminal() {
        let full = include_str!("dispatch_internal.rs");
        let src = &full[..full.rfind("mod tests;").unwrap()];
        let run_container = &src[src.find("fn run_container(").unwrap()..];
        let run_container = &run_container[..run_container.find("\nfn supervise_container(").unwrap()];
        let take = run_container.find("run.workspace_baseline = Some(crate::workspace_changes::WorkspaceBaseline::take(").expect("the baseline is read");
        let resident = run_container.find("container_model_resident(").unwrap();
        let launch = run_container.find("launch_container(opts, execution, &run, remote_auth)").unwrap();
        assert!(resident < take && take < launch, "read after the model load and before the launch");
        let ended = &src[src.find("\nfn close_with_error(").unwrap()..];
        let ended = &ended[..ended.find("\n}\n").unwrap()];
        assert!(ended.contains("Some(_) => b.measure().summary,"), "{ended}");
        assert!(ended.contains("None => b.not_read(\"the dispatch ended before its workspace was read\"),"), "{ended}");
        assert!(ended.contains("        workspace,\n    );"), "the record carries it: {ended}");
        let supervise = &src[src.find("\nfn supervise_container(").unwrap()..];
        let supervise = &supervise[..supervise.find("\n}\n").unwrap()];
        assert_eq!(supervise.matches("return Err(close_with_error(").count(), 3);
        assert_eq!(supervise.matches("return Err(").count(), 3, "every exit without a result goes through it");
        assert_eq!(supervise.matches("dispatch_start_instant, err, None)").count(), 1, "only a run never watched is not read");
        assert!(src.contains("let workspace = run.workspace_baseline.as_ref().map(crate::workspace_changes::WorkspaceBaseline::measure);\n    close_container_run(opts, execution, run, bookend, outcome, workspace)"));
    }

    #[test]
    fn a_dispatch_that_ended_before_the_read_records_it_as_not_measured() {
        let ws = tempfile::TempDir::new().unwrap();
        let w = WorkspaceBaseline::take(ws.path(), None).not_read("the dispatch ended before its workspace was read");
        assert_eq!(w.method, WorkspaceMethod::Snapshot);
        assert_eq!(w.files_changed, None);
        assert_eq!(w.not_measured.as_deref(), Some("the dispatch ended before its workspace was read"));
    }

    #[test]
    fn only_a_read_only_git_directory_is_measured_with_git() {
        let held = |ws: &std::path::Path, ro: bool, writable: bool| super::super::held_git_dir(ws, ro, writable);
        let plain = tempfile::TempDir::new().unwrap();
        assert_eq!(held(plain.path(), false, false), None, "no .git");
        let repo = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        assert_eq!(held(repo.path(), false, false), Some(repo.path().join(".git")), "read-only .git, the default");
        assert_eq!(held(repo.path(), false, true), None, "a writable .git is the run's to rewrite");
        assert_eq!(held(repo.path(), true, true), Some(repo.path().join(".git")), "a read-only workspace's .git is read-only too");
        let worktree = tempfile::TempDir::new().unwrap();
        std::fs::write(worktree.path().join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(held(worktree.path(), false, false), None, "a pointer file names whatever the run left");
    }
}

mod sampler_run_stop {
    fn dispatch_for_stop_check(
        out: &std::path::Path,
        mission_id: Option<&str>,
        phase_id: Option<&str>,
    ) -> (crate::dispatch_internal::DispatchSampler, crate::dispatch_internal::DispatchStop, crate::dispatch_internal::SamplerRecords) {
        use darkmux_types::session_id::{RunId, SessionId};
        let run = match mission_id {
            Some(m) => RunId::mission(m).unwrap(),
            None => RunId::standalone("s-3763").unwrap(),
        };
        let records = crate::dispatch_internal::SamplerRecords {
            role_id: "coder".to_string(),
            session: SessionId::adhoc(run, "coder", "n"),
            execution: darkmux_types::execution_id::ExecutionId::mint(),
            model: "test-model".to_string(),
            phase_id: phase_id.map(str::to_string),
            record_context: None,
        };
        let stop = crate::dispatch_internal::DispatchStop::new(super::docker_sandbox("sb-3763"));
        let sampler = crate::dispatch_internal::DispatchSampler::start(
            &records,
            [None, None],
            out.to_path_buf(),
            crate::thermal_governor::ThermalGovernorConfig::from_env().unwrap(),
            None, // no endpoint budget, so no pacer looks for a stop
            stop.clone(),
            false,
        );
        (sampler, stop, records)
    }

    /// Why: #3763. `finalize` stops a budget wait only, as before.
    #[test]
    #[serial_test::serial]
    fn a_sampler_tick_stops_a_dispatch_whose_mission_or_phase_was_aborted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os("DARKMUX_HOME");
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        let mission_file = crate::lifecycle::mission_path("m-3763");
        let phase_file = crate::lifecycle::phase_path("m-3763", "p-3763");
        std::fs::create_dir_all(phase_file.parent().unwrap()).unwrap();

        let tick_with = |mission_json: &str, phase_json: &str, mission_id: Option<&str>| {
            std::fs::write(&mission_file, mission_json).unwrap();
            std::fs::write(&phase_file, phase_json).unwrap();
            let (mut sampler, stop, records) = dispatch_for_stop_check(tmp.path(), mission_id, Some("p-3763"));
            sampler.tick(&records);
            stop.reason()
        };
        let (m, active, running) = (Some("m-3763"), r#"{"status":"active"}"#, r#"{"status":"running"}"#);
        let live = tick_with(active, running, m);
        let aborted = tick_with(r#"{"status":"aborted"}"#, running, m);
        let abandoned = tick_with(active, r#"{"status":"abandoned"}"#, m);
        let finalized = tick_with(r#"{"status":"finalized"}"#, r#"{"status":"complete"}"#, m);
        let torn = tick_with(r#"{"status":"abor"#, "", m);
        let standalone = tick_with(r#"{"status":"aborted"}"#, r#"{"status":"abandoned"}"#, None);
        std::fs::remove_file(&mission_file).unwrap();
        std::fs::remove_file(&phase_file).unwrap();
        let (mut sampler, stop, records) = dispatch_for_stop_check(tmp.path(), m, Some("p-3763"));
        sampler.tick(&records);
        let missing = stop.reason();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        assert_eq!(aborted.as_deref(), Some("mission `m-3763` is aborted"));
        assert_eq!(abandoned.as_deref(), Some("phase `p-3763` of mission `m-3763` is abandoned"));
        assert_eq!(live, None, "a live mission runs on");
        assert_eq!(finalized, None, "`mission finalize` lets a running dispatch end by itself");
        assert_eq!((torn, missing), (None, None), "state that cannot be read never stops a run");
        assert_eq!(standalone, None, "a dispatch outside a mission has none to stop with");
    }
}

#[path = "hosted_key_tests.rs"]
mod hosted_key_tests;

#[path = "single_shot_lease_tests.rs"]
mod single_shot_lease_tests;
