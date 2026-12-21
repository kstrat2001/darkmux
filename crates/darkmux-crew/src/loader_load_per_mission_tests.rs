    use super::*;
    use serial_test::serial;

    struct TestCrewRoot {
        prev: Option<String>,
        _tmp: tempfile::TempDir,
    }

    impl TestCrewRoot {
        fn new() -> Self {
            let tmp = tempfile::TempDir::new().unwrap();
            let prev = std::env::var("DARKMUX_HOME").ok();
            // SAFETY: serialized via #[serial] on every caller.
            unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()); }
            Self { prev, _tmp: tmp }
        }

        fn path(&self) -> &std::path::Path {
            self._tmp.path()
        }
    }

    impl Drop for TestCrewRoot {
        fn drop(&mut self) {
            // SAFETY: serialized via #[serial] on every caller.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    fn seed_mission(root: &std::path::Path, id: &str) {
        let dir = root.join("missions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mission = serde_json::json!({
            "id": id,
            "description": format!("test mission {id}"),
            "phase_ids": [],
            "created_ts": 1_700_000_000u64,
        });
        std::fs::write(
            dir.join("mission.json"),
            serde_json::to_string_pretty(&mission).unwrap(),
        )
        .unwrap();
    }

    fn seed_phase(root: &std::path::Path, mission_id: &str, phase_id: &str) {
        let sdir = root.join("missions").join(mission_id).join("phases");
        std::fs::create_dir_all(&sdir).unwrap();
        let phase = serde_json::json!({
            "id": phase_id,
            "mission_id": mission_id,
            "description": format!("test phase {phase_id}"),
            "depends_on": [],
            "created_ts": 1_700_000_000u64,
        });
        std::fs::write(
            sdir.join(format!("{phase_id}.json")),
            serde_json::to_string_pretty(&phase).unwrap(),
        )
        .unwrap();
    }

    #[test]
    #[serial]
    fn load_missions_empty_root() {
        let _guard = TestCrewRoot::new();
        assert_eq!(load_missions().unwrap().len(), 0);
    }

    #[test]
    #[serial]
    fn load_phases_empty_root() {
        let _guard = TestCrewRoot::new();
        assert_eq!(load_phases().unwrap().len(), 0);
    }

    #[test]
    #[serial]
    fn load_missions_two_missions_one_phase_each() {
        let guard = TestCrewRoot::new();
        let root = guard.path();

        seed_mission(root, "alpha");
        seed_mission(root, "beta");
        seed_phase(root, "alpha", "s1");
        seed_phase(root, "beta", "s2");

        let missions = load_missions().unwrap();
        assert_eq!(missions.len(), 2);
        assert_eq!(missions[0].id, "alpha");
        assert_eq!(missions[1].id, "beta");

        let phases = load_phases().unwrap();
        assert_eq!(phases.len(), 2);
        let alpha_phase = phases.iter().find(|s| s.id == "s1").expect("phase s1 missing");
        let beta_phase = phases.iter().find(|s| s.id == "s2").expect("phase s2 missing");
        assert_eq!(alpha_phase.mission_id, "alpha");
        assert_eq!(beta_phase.mission_id, "beta");
    }

    #[test]
    #[serial]
    fn load_missions_ignores_legacy_flat_files() {
        let guard = TestCrewRoot::new();
        let root = guard.path();

        seed_mission(root, "current");

        let missions_root = root.join("missions");
        std::fs::write(
            missions_root.join("old.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "id": "old",
                "description": "legacy",
                "phase_ids": [],
                "created_ts": 1u64,
            }))
            .unwrap(),
        )
        .unwrap();

        let legacy_phases = root.join("phases");
        std::fs::create_dir_all(&legacy_phases).unwrap();
        std::fs::write(
            legacy_phases.join("x.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "id": "x",
                "mission_id": "old",
                "description": "legacy",
                "depends_on": [],
                "created_ts": 1u64,
            }))
            .unwrap(),
        )
        .unwrap();

        let missions = load_missions().unwrap();
        assert_eq!(missions.len(), 1, "legacy flat file must be ignored; got {:?}", missions.iter().map(|m| &m.id).collect::<Vec<_>>());
        assert_eq!(missions[0].id, "current");

        let phases = load_phases().unwrap();
        assert_eq!(phases.len(), 0, "legacy flat phase must be ignored; got {:?}", phases.iter().map(|s| &s.id).collect::<Vec<_>>());
    }

    #[test]
    #[serial]
    fn load_missions_skips_subdir_without_mission_json() {
        let guard = TestCrewRoot::new();
        let root = guard.path();

        let partial = root.join("missions").join("partial");
        std::fs::create_dir_all(&partial).unwrap();

        seed_mission(root, "complete");

        let missions = load_missions().unwrap();
        assert_eq!(missions.len(), 1);
        assert_eq!(missions[0].id, "complete");
    }

    #[test]
    #[serial]
    fn load_phases_skips_non_json_files() {
        let guard = TestCrewRoot::new();
        let root = guard.path();

        seed_mission(root, "mymission");
        seed_phase(root, "mymission", "s-real");

        let phases_dir = root.join("missions").join("mymission").join("phases");
        std::fs::write(phases_dir.join("notes.txt"), "just a note").unwrap();

        let phases = load_phases().unwrap();
        assert_eq!(phases.len(), 1);
        assert_eq!(phases[0].id, "s-real");
    }

    #[test]
    #[serial]
    fn read_missions_skips_a_non_utf8_mission_file_with_a_warning() {
        let guard = TestCrewRoot::new();
        let root = guard.path();
        seed_mission(root, "good");
        let bad = root.join("missions").join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("mission.json"), [0xff, 0xfe, 0x00, 0x7b]).unwrap();

        let mut warnings = Vec::new();
        let missions = read_missions(&mut warnings).expect("one unreadable mission must not fail the load");
        assert_eq!(missions.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["good"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("mission.json"), "warning names the file: {}", warnings[0]);
    }

    #[test]
    #[serial]
    fn read_phases_skips_a_non_utf8_phase_file_with_a_warning() {
        let guard = TestCrewRoot::new();
        let root = guard.path();
        seed_mission(root, "m1");
        seed_phase(root, "m1", "ok");
        let phases_dir = root.join("missions").join("m1").join("phases");
        std::fs::write(phases_dir.join("bad.json"), [0xff, 0xfe, 0x00, 0x7b]).unwrap();

        let mut warnings = Vec::new();
        let phases = read_phases(&mut warnings).expect("one unreadable phase must not fail the load");
        assert_eq!(phases.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["ok"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("bad.json"), "warning names the file: {}", warnings[0]);
    }


    #[serial]
    #[test]
    fn user_subdirs_resolve_to_the_flat_root() {
        let guard = TestCrewRoot::new();
        assert_eq!(roles_dir(), guard.path().join("roles"));
        assert_eq!(missions_dir(), guard.path().join("missions"));
        assert_eq!(phases_dir(), guard.path().join("phases"));
    }

    #[serial]
    #[test]
    fn a_legacy_crew_subdir_is_never_read() {
        let guard = TestCrewRoot::new();
        let legacy_roles = guard.path().join("crew").join("roles");
        std::fs::create_dir_all(&legacy_roles).unwrap();
        let user_json = r#"{"id":"coder","description":"legacy-layout override","skills":[],"tool_palette":{"allow":["read"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#;
        std::fs::write(legacy_roles.join("coder.json"), user_json).unwrap();

        assert_eq!(roles_dir(), guard.path().join("roles"));
        let roles = load_roles().unwrap();
        let coder = roles.iter().find(|r| r.id == "coder").expect("builtin coder still loads");
        assert_ne!(coder.description, "legacy-layout override");
    }


    #[test]
    fn embedded_preamble_contains_load_bearing_directives() {
        let preamble = AUTONOMOUS_DISPATCH_PREAMBLE;
        assert!(preamble.contains("autonomous dispatch mode"));
        assert!(preamble.contains("cannot ask questions"));
        assert!(preamble.contains("cannot pause"));
        assert!(preamble.contains("BLOCKED:"));
    }

    /// (#442) Pins concepts, not numbers: the live values come from the dispatch budget block, and a numeric pin
    /// would lie after a retune.
    #[test]
    fn embedded_preamble_carries_bounded_dispatch_prompt_engineering() {
        let preamble = AUTONOMOUS_DISPATCH_PREAMBLE;
        assert!(
            preamble.contains("Turn cap"),
            "preamble must name the turn cap"
        );
        assert!(
            preamble.contains("Per-turn token cap"),
            "preamble must name the per-turn cap"
        );
        assert!(
            preamble.contains("Empty tool-call turns"),
            "preamble must name the empty-tool-call-turns bound (#2190)"
        );
        assert!(
            preamble.contains("Per-call generation check-in"),
            "preamble must name the generation check-in (#2171)"
        );
        assert!(
            preamble.contains("Cumulative completion-token cap"),
            "preamble must name the cumulative-token cap"
        );
        assert!(
            preamble.contains("Malformed tool-call names"),
            "preamble must name the malformed-tool-call-names bound (#2169)"
        );
        assert!(
            preamble.contains("Wall-clock deadline"),
            "preamble must name the wall-clock deadline"
        );
        // These failure-mode names are operator-visible JSON envelope strings.
        assert!(
            preamble.contains("result: \"max_turns\""),
            "preamble must name the max_turns terminal"
        );
        assert!(
            preamble.contains("escalation_intra_turn_stall_exhausted"),
            "preamble must name the intra-turn-stall escalation"
        );
        assert!(
            preamble.contains("escalation_empty_tool_calls"),
            "preamble must name the empty-tool-calls escalation (#2190)"
        );
        assert!(
            preamble.contains("escalation_generation_checkpoint_budget_exhausted"),
            "preamble must name the generation-checkpoint-budget escalation (#2171)"
        );
        // (#2633) The check-in bullet itself must name both terminals; the presence asserts pass on either name anywhere.
        let check_in_bullet = preamble
            .split("- **Per-call generation check-in**")
            .nth(1)
            .and_then(|rest| rest.split("\n- **").next())
            .unwrap_or_else(|| {
                panic!("preamble must carry a `Per-call generation check-in` bullet")
            });
        assert!(
            check_in_bullet.contains("escalation_generation_checkpoint_budget_exhausted")
                && check_in_bullet.contains("escalation_intra_turn_stall_exhausted"),
            "the generation check-in bullet must name BOTH terminals it can reach — a turn \
             that is merely not converging reports the budget one, a turn that is REPEATING \
             reports the stall one (#2633). Got: {check_in_bullet:?}"
        );
        assert!(
            preamble.contains("escalation_cumulative_tokens_exceeded"),
            "preamble must name the cumulative-tokens escalation"
        );
        assert!(
            preamble.contains("escalation_malformed_tool_calls"),
            "preamble must name the malformed-tool-calls escalation (#2169)"
        );
        assert!(
            preamble.contains("*floor*, not a *ceiling*"),
            "preamble must use floor-not-ceiling framing"
        );
        assert!(
            preamble.contains("Reasoning tokens count"),
            "preamble must warn that reasoning tokens count toward the caps"
        );
        assert!(
            preamble.contains("operator-configurable"),
            "preamble must signal that cap values are operator-tunable, \
             not hardcoded into the prompt"
        );
    }

    #[serial]
    #[test]
    fn load_preamble_returns_embedded_when_no_user_override() {
        let _guard = TestCrewRoot::new();
        let preamble = load_autonomous_dispatch_preamble();
        assert!(preamble.contains("autonomous dispatch mode"));
    }

    #[serial]
    #[test]
    fn load_preamble_returns_user_override_when_present() {
        let guard = TestCrewRoot::new();
        let override_path = guard.path().join("AUTONOMOUS_DISPATCH_PREAMBLE.md");
        std::fs::write(&override_path, "# CUSTOM OPERATOR PREAMBLE\nbe brief.").unwrap();
        let preamble = load_autonomous_dispatch_preamble();
        assert!(preamble.contains("CUSTOM OPERATOR PREAMBLE"));
        assert!(!preamble.contains("autonomous dispatch mode"));
    }

    #[serial]
    #[test]
    fn load_preamble_ignores_the_pre_4_0_crew_subdirectory() {
        let guard = TestCrewRoot::new();
        let legacy = guard.path().join("crew");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join(PREAMBLE_OVERRIDE_FILE), "# LEGACY PREAMBLE").unwrap();
        let preamble = load_autonomous_dispatch_preamble();
        assert!(!preamble.contains("LEGACY PREAMBLE"));
        assert!(preamble.contains("autonomous dispatch mode"));
    }

    #[test]
    fn role_family_default_is_specialist() {
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "test-role".into(),
            description: "A test role".into(),
            skills: vec![],
            tool_palette: ToolPalette { allow: vec!["read".into()], deny: vec![] },
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: None,
            feedback_templates: None,
        };
        assert!(role.is_specialist());
    }

    #[test]
    fn role_family_utility_opts_out_of_specialist() {
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "test-role".into(),
            description: "A test role".into(),
            skills: vec![],
            tool_palette: ToolPalette { allow: vec!["read".into()], deny: vec![] },
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: Some("utility".into()),
            feedback_templates: None,
        };
        assert!(!role.is_specialist());
    }

    #[test]
    fn role_family_explicit_specialist_matches_default() {
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "test-role".into(),
            description: "A test role".into(),
            skills: vec![],
            tool_palette: ToolPalette { allow: vec!["read".into()], deny: vec![] },
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: Some("specialist".into()),
            feedback_templates: None,
        };
        assert!(role.is_specialist());
    }

    #[serial]
    #[test]
    fn embedded_roles_declare_expected_families() {
        // (#590) Every built-in declares its family explicitly; the preamble prepend depends on the split.
        let _guard = TestCrewRoot::new();
        let roles = load_roles().expect("load_roles must succeed against embedded defaults");
        let utility: std::collections::BTreeSet<&str> =
            ["radio-router"].into_iter().collect();
        for r in &roles {
            assert!(
                r.role_family.is_some(),
                "built-in role `{}` must declare role_family explicitly (#590)",
                r.id
            );
            if utility.contains(r.id.as_str()) {
                assert_eq!(
                    r.role_family.as_deref(),
                    Some("utility"),
                    "role `{}` must be utility (supports the runtime outside mission scope)",
                    r.id
                );
                assert!(!r.is_specialist());
            } else {
                assert_eq!(
                    r.role_family.as_deref(),
                    Some("specialist"),
                    "role `{}` must be specialist (works the mission/phases)",
                    r.id
                );
                assert!(r.is_specialist());
            }
        }
    }

    #[test]
    fn validate_accepts_utility_specialist_and_none() {
        let mut r = Role {
            schema_version: None,
            output_schema: None,
            id: "test-role".into(),
            description: "A test role".into(),
            skills: vec![],
            tool_palette: ToolPalette { allow: vec!["read".into()], deny: vec![] },
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: None,
            feedback_templates: None,
        };
        assert!(super::validate_role_family(&r, super::RoleSource::User).is_ok(), "None+User must pass");
        assert!(super::validate_role_family(&r, super::RoleSource::Builtin).is_ok(), "None+Builtin must pass");
        r.role_family = Some("utility".into());
        assert!(super::validate_role_family(&r, super::RoleSource::User).is_ok(), "utility+User must pass");
        r.role_family = Some("specialist".into());
        assert!(super::validate_role_family(&r, super::RoleSource::User).is_ok(), "specialist+User must pass");
    }

    #[serial]
    #[test]
    fn validate_rejects_unknown_role_family() {
        let r = Role {
            schema_version: None,
            output_schema: None,
            id: "test-role".into(),
            description: "A role with a typo'd family".into(),
            skills: vec![],
            tool_palette: ToolPalette { allow: vec!["read".into()], deny: vec![] },
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: Some("worker".into()),
            feedback_templates: None,
        };
        let err = super::validate_role_family(&r, super::RoleSource::User)
            .expect_err("unknown role_family must be rejected on user roles");
        let msg = format!("{err}");
        assert!(msg.contains("\"worker\""), "names the bad value: {msg}");
        assert!(msg.contains("not a recognized family"), "explains the problem: {msg}");
        assert!(msg.contains("test-role.json"), "points at the file to edit: {msg}");

        let err_b = super::validate_role_family(&r, super::RoleSource::Builtin)
            .expect_err("unknown role_family must be rejected on builtin roles");
        let msg_b = format!("{err_b}");
        assert!(msg_b.contains("internal regression"), "flags not operator-actionable: {msg_b}");
        assert!(msg_b.contains("file an issue"), "points to the repair path: {msg_b}");
    }

    #[test]
    #[serial]
    fn load_skills_user_override_keys_on_body_id_not_filename() {
        let guard = TestCrewRoot::new();
        let skills_dir = guard.path().join("skills");
        std::fs::create_dir_all(&skills_dir).unwrap();
        std::fs::write(
            skills_dir.join("wrong-name.json"),
            r#"{"id":"coding","description":"USER OVERRIDE","keywords":[]}"#,
        )
        .unwrap();

        let coding: Vec<_> = load_skills()
            .unwrap()
            .into_iter()
            .filter(|s| s.id == "coding")
            .collect();
        assert_eq!(
            coding.len(),
            1,
            "exactly one 'coding' skill — the user file must override the builtin by body id"
        );
        assert_eq!(
            coding[0].description, "USER OVERRIDE",
            "the user manifest must win the override"
        );
    }

    #[test]
    #[serial]
    fn a_refused_mission_is_said_once_per_process() {
        let guard = TestCrewRoot::new();
        seed_mission(guard.path(), "m1");
        let broken = guard.path().join("missions/m2");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("mission.json"), r#"{"id": "m2"}"#).unwrap();

        let (mut first, mut second) = (Vec::new(), Vec::new());
        read_phases(&mut first).unwrap();
        read_missions(&mut first).unwrap();
        read_phases(&mut second).unwrap();
        read_missions(&mut second).unwrap();
        assert_eq!(first.len(), 1, "one line for the refused mission: {first:?}");
        assert_eq!(first, second, "each load collects them again");

        assert_eq!(say_once(&first), 1, "the first load says it");
        assert_eq!(say_once(&second), 0, "the second load says nothing");
        assert_eq!(say_once(&["warning: a different file".to_string()]), 1, "a new problem is still said");
    }
