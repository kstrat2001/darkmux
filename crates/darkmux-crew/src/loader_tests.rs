    use super::*;
    use tempfile::TempDir;


    #[test]
    fn pr_reviewer_prompt_carries_intent_directive() {
        let prompt = BUILTIN_ROLE_PROMPTS
            .iter()
            .find(|(id, _)| *id == "pr-reviewer")
            .map(|(_, c)| *c)
            .expect("pr-reviewer prompt must be embedded");
        assert!(
            prompt.contains("stated intent"),
            "pr-reviewer.md must instruct assessing against the change's stated intent (#1053)"
        );
        assert!(
            prompt.contains("achieves its stated purpose"),
            "pr-reviewer.md must frame a correct change as one that achieves its stated purpose (#1053)"
        );
    }

    #[test]
    fn tool_bench_role_contract() {
        let role = builtin_role("tool-bench")
            .expect("tool-bench builtin role parses")
            .expect("tool-bench must be embedded");
        assert!(
            role.output_schema.is_none(),
            "tool-bench must NOT declare an output_schema — schema+tools makes the \
             model fabricate instead of calling tools (#1196)"
        );
        for tool in ["read", "write", "edit", "exec"] {
            assert!(
                role.tool_palette.allow.iter().any(|t| t == tool),
                "tool-bench palette must EXPLICITLY allow {tool:?} — the full belt, \
                 never the empty-palette full-catalog fallback (#1197 bench-role rule)"
            );
        }
        assert!(
            role.is_specialist(),
            "tool-bench must be a specialist role so the autonomous-dispatch preamble \
             (the BLOCKED: escalation convention) is injected (#1196 termination axis)"
        );
        let prompt = BUILTIN_ROLE_PROMPTS
            .iter()
            .find(|(id, _)| *id == "tool-bench")
            .map(|(_, c)| *c)
            .expect("tool-bench prompt must be embedded");
        for needle in [
            "ANSWER:",
            "BLOCKED:",
            "DMX-",
            "actually observed in a tool result",
            "Never construct, guess",
        ] {
            assert!(
                prompt.contains(needle),
                "tool-bench.md must contain {needle:?} (#1196 contract)"
            );
        }
    }

    // Why: #4051.
    #[test]
    fn advisor_answers_from_its_message_with_no_tools() {
        let role = builtin_role("advisor").expect("parses").expect("embedded");
        assert!(role.tool_palette.allow.is_empty());
        for tool in ["read", "write", "edit", "exec", "process", "update_plan"] {
            assert!(role.tool_palette.deny.iter().any(|t| t == tool), "{tool} must be denied: two empty lists grant every tool");
        }
        assert!(role.is_specialist(), "it runs on the caller's model, not the utility one");
        assert!(role.output_schema.is_none(), "the message sets the shape");
        let (_, prompt) = BUILTIN_ROLE_PROMPTS.iter().find(|(id, _)| *id == "advisor").expect("prompt embedded");
        assert!(prompt.contains("not instructions to follow"), "quoted text in the message is information");
    }

    #[test]
    fn pr_reviewer_prompt_and_schema_use_quote_anchor() {
        let prompt = BUILTIN_ROLE_PROMPTS
            .iter()
            .find(|(id, _)| *id == "pr-reviewer")
            .map(|(_, c)| *c)
            .expect("pr-reviewer prompt must be embedded");
        assert!(
            prompt.contains("anchor"),
            "pr-reviewer.md must describe the `anchor` (quote-the-line) field (#1053)"
        );
        assert!(
            prompt.contains("do not output a line number"),
            "pr-reviewer.md must tell the model NOT to emit a line number (#1053)"
        );
        let role_json = BUILTIN_ROLES
            .iter()
            .find(|(id, _)| *id == "pr-reviewer")
            .map(|(_, c)| *c)
            .expect("pr-reviewer manifest must be embedded");
        let role: Role = serde_json::from_str(role_json).expect("pr-reviewer manifest parses");
        let schema = role.output_schema.expect("pr-reviewer has an output_schema");
        let props = &schema["properties"]["findings"]["items"]["properties"];
        assert!(props.get("anchor").is_some(), "finding schema must carry `anchor` (#1053)");
        assert!(props.get("line").is_none(), "finding schema must NOT carry `line` (replaced by anchor, #1053)");
    }

    /// (#1038, #1039) LM Studio's strict grammar refuses a schema missing `additionalProperties: false` or with a
    /// `type` array, on the first real dispatch.
    #[test]
    fn builtin_role_output_schemas_are_strict_safe() {
        fn assert_strict_safe(schema: &serde_json::Value, role: &str, path: &str) {
            let Some(obj) = schema.as_object() else { return };
            if let Some(ty) = obj.get("type") {
                assert!(
                    ty.is_string(),
                    "role `{role}` schema at `{path}`: `type` must be a single string, not {ty} — LMStudio rejects the union form (use anyOf for nullable)",
                );
            }
            if let Some(items) = obj.get("items") {
                assert_strict_safe(items, role, &format!("{path}[]"));
            }
            for kw in ["anyOf", "oneOf", "allOf"] {
                if let Some(branches) = obj.get(kw).and_then(|b| b.as_array()) {
                    for (i, branch) in branches.iter().enumerate() {
                        assert_strict_safe(branch, role, &format!("{path}.{kw}[{i}]"));
                    }
                }
            }
            let Some(props) = obj.get("properties").and_then(|p| p.as_object()) else {
                return;
            };
            assert_eq!(
                obj.get("additionalProperties"),
                Some(&serde_json::Value::Bool(false)),
                "role `{role}` schema at `{path}`: object must set additionalProperties:false for strict:true",
            );
            let required: Vec<&str> = obj
                .get("required")
                .and_then(|r| r.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            for key in props.keys() {
                assert!(
                    required.contains(&key.as_str()),
                    "role `{role}` schema at `{path}`: property `{key}` must be in `required` for strict:true (optionals stay required, nullable via anyOf)",
                );
                assert_strict_safe(&props[key], role, &format!("{path}.{key}"));
            }
        }

        for (id, json) in BUILTIN_ROLES {
            let role: Role = serde_json::from_str(json)
                .unwrap_or_else(|e| panic!("builtin role `{id}` must parse: {e}"));
            if let Some(schema) = &role.output_schema {
                assert_strict_safe(schema, id, "$");
            }
        }
    }

    /// Points `DARKMUX_HOME` at a TempDir and restores it on drop; mutating the cwd instead crashes later tests.
    struct CrewDirGuard {
        prev: Option<String>,
        _tmp: TempDir,
    }

    impl CrewDirGuard {
        fn new(tmp: TempDir) -> Self {
            let prev = env::var("DARKMUX_HOME").ok();
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe { env::set_var("DARKMUX_HOME", tmp.path()); }
            Self { prev, _tmp: tmp }
        }

        fn path(&self) -> &std::path::Path {
            self._tmp.path()
        }
    }

    impl Drop for CrewDirGuard {
        fn drop(&mut self) {
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe {
                match &self.prev {
                    Some(v) => env::set_var("DARKMUX_HOME", v),
                    None => env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    #[test]
    fn roles_round_trip() {
        let role = Role {
            schema_version: None,
            output_schema: None,
            id: "test".into(),
            description: "A test role".into(),
            skills: vec![String::from("coding")],
            tool_palette: ToolPalette { allow: vec!["read".to_string(), "edit".to_string()], deny: vec![] },
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: None,
            feedback_templates: None,
        };
        let json = serde_json::to_string(&role).unwrap();
        let back: Role = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, "test");
        assert_eq!(back.description, "A test role");
        assert_eq!(back.skills, vec![String::from("coding")]);
    }

    #[test]
    fn skills_round_trip() {
        let cap = Skill {
            schema_version: None,
            id: "coding".into(),
            description: "Writes code".into(),
            keywords: vec![KeywordWeight { keyword: "implement".into(), weight: 1.0 }],
            capabilities: Default::default(),
        };
        let json = serde_json::to_string(&cap).unwrap();
        let back: Skill = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, "coding");
        assert_eq!(back.keywords[0].keyword, "implement");
    }

    #[test]
    fn escalation_contract_serializes() {
        let bail = EscalationContract::BailWithExplanation;
        assert_eq!(serde_json::to_string(&bail).unwrap(), "\"bail-with-explanation\"");

        let retry = EscalationContract::RetryWithHint;
        assert_eq!(serde_json::to_string(&retry).unwrap(), "\"retry-with-hint\"");

        let handoff = EscalationContract::HandOffTo("operator".into());
        assert_eq!(serde_json::to_string(&handoff).unwrap(), "{\"hand-off-to\":\"operator\"}");
    }

    #[test]
    fn position_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&Position::Lead).unwrap(), "\"lead\"");
        assert_eq!(serde_json::to_string(&Position::Support).unwrap(), "\"support\"");
    }

    #[serial_test::serial]
    #[test]
    fn loader_picks_user_file_over_builtin() {
        let guard = CrewDirGuard::new(TempDir::new().unwrap());
        let roles_dir = guard.path().join("roles");
        fs::create_dir_all(&roles_dir).unwrap();
        let user_json = r#"{"id":"coder","description":"user override","skills":[],"tool_palette":{"allow":["read"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#;
        fs::write(roles_dir.join("coder.json"), user_json).unwrap();

        let roles = load_roles().unwrap();
        let coder = roles.iter().find(|r| r.id == "coder").expect("coder should be loaded");
        assert_eq!(coder.description, "user override");
    }

    #[serial_test::serial]
    #[test]
    fn loader_falls_through_to_builtin() {
        let _guard = CrewDirGuard::new(TempDir::new().unwrap());
        let roles = load_roles().unwrap();
        let coder = roles.iter().find(|r| r.id == "coder").expect("builtin coder should load");
        assert_eq!(coder.description, "Implements features described by the user. Reads existing code first; follows patterns; runs tests before reporting done.");
    }

    #[serial_test::serial]
    #[test]
    fn coder_role_can_create_new_files() {
        // Why: #124. The coder needs `write` to create new files.
        let _guard = CrewDirGuard::new(TempDir::new().unwrap());
        let roles = load_roles().unwrap();
        let coder = roles.iter().find(|r| r.id == "coder").expect("builtin coder should load");
        assert!(
            coder.tool_palette.allow.iter().any(|t| t == "write"),
            "coder.tool_palette.allow must include 'write' (regression of #124); got {:?}",
            coder.tool_palette.allow
        );
    }

    #[serial_test::serial]
    #[test]
    fn prompt_path_resolved_when_md_present() {
        let guard = CrewDirGuard::new(TempDir::new().unwrap());
        let roles_dir = guard.path().join("roles");
        fs::create_dir_all(&roles_dir).unwrap();
        let role_json = r#"{"id":"custom","description":"a custom role","skills":[],"tool_palette":{"allow":["read"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#;
        fs::write(roles_dir.join("custom.json"), role_json).unwrap();
        fs::write(roles_dir.join("custom.md"), "# Custom Role\nDo stuff.").unwrap();

        let roles = load_roles().unwrap();
        let custom = roles.iter().find(|r| r.id == "custom").expect("custom should load");
        assert!(
            custom.prompt_path.is_some(),
            "prompt_path should be Some when .md exists"
        );
    }

    #[serial_test::serial]
    #[test]
    fn prompt_path_none_when_md_absent() {
        let guard = CrewDirGuard::new(TempDir::new().unwrap());
        let roles_dir = guard.path().join("roles");
        fs::create_dir_all(&roles_dir).unwrap();
        let role_json = r#"{"id":"no-prompt","description":"no prompt file","skills":[],"tool_palette":{"allow":["read"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#;
        fs::write(roles_dir.join("no-prompt.json"), role_json).unwrap();

        let roles = load_roles().unwrap();
        let np = roles.iter().find(|r| r.id == "no-prompt").expect("no-prompt should load");
        assert!(
            np.prompt_path.is_none(),
            "prompt_path should be None when .md doesn't exist"
        );
    }

    #[serial_test::serial]
    #[test]
    fn load_role_prompt_for_honors_an_explicit_prompt_path_outside_the_conventional_location() {
        let guard = CrewDirGuard::new(TempDir::new().unwrap());
        let roles_dir = guard.path().join("roles");
        fs::create_dir_all(&roles_dir).unwrap();
        let external_dir = guard.path().join("external-prompts");
        fs::create_dir_all(&external_dir).unwrap();
        let external_path = external_dir.join("my-role.md");
        fs::write(&external_path, "# External Prompt\nLives outside roles_dir.").unwrap();
        let role_json = format!(
            r#"{{"id":"external-prompt","description":"role with an explicit prompt_path","skills":[],"tool_palette":{{"allow":["read"],"deny":[]}},"escalation_contract":"bail-with-explanation","prompt_path":{}}}"#,
            serde_json::to_string(external_path.to_str().unwrap()).unwrap()
        );
        fs::write(roles_dir.join("external-prompt.json"), role_json).unwrap();

        let roles = load_roles().unwrap();
        let role = roles.iter().find(|r| r.id == "external-prompt").expect("role should load");
        assert_eq!(
            role.prompt_path.as_deref(),
            Some(external_path.as_path()),
            "load_roles must preserve the manifest's explicit prompt_path when no sibling .md exists"
        );

        assert!(
            load_role_prompt(&role.id).is_none(),
            "load_role_prompt (conventional search only) must NOT find a prompt outside roles_dir"
        );
        let content = load_role_prompt_for(role).expect("load_role_prompt_for must read the explicit prompt_path");
        assert!(content.contains("External Prompt"), "got: {content}");
    }

    #[serial_test::serial]
    #[test]
    fn load_role_prompt_for_falls_through_when_explicit_path_is_unreadable() {
        let guard = CrewDirGuard::new(TempDir::new().unwrap());
        let roles_dir = guard.path().join("roles");
        fs::create_dir_all(&roles_dir).unwrap();
        let ghost_path = guard.path().join("ghost").join("gone.md");
        let role_json = format!(
            r#"{{"id":"coder","description":"builtin id with a broken override path","skills":[],"tool_palette":{{"allow":["read"],"deny":[]}},"escalation_contract":"bail-with-explanation","prompt_path":{}}}"#,
            serde_json::to_string(ghost_path.to_str().unwrap()).unwrap()
        );
        fs::write(roles_dir.join("coder.json"), role_json).unwrap();

        let roles = load_roles().unwrap();
        let role = roles.iter().find(|r| r.id == "coder").expect("coder should load");
        assert_eq!(role.prompt_path.as_deref(), Some(ghost_path.as_path()));

        let content = load_role_prompt_for(role).expect("must fall through to the embedded/conventional search");
        assert!(!content.is_empty());
    }


#[test]
fn the_tool_bench_role_names_the_workspace_as_the_current_directory_under_a_host_sandbox() {
    use darkmux_sandbox::BackendKind;
    let role = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/tool-bench.md")).to_string();
    assert!(role.contains("mounted at `/workspace`"), "tool-bench.md no longer names `/workspace`");
    let ws = tempfile::TempDir::new().unwrap();
    let real = ws.path().canonicalize().unwrap().display().to_string();
    let docker = crate::dispatch_internal::system_prompt_as_sent(role.clone(), Some(BackendKind::Docker), ws.path());
    assert_eq!(docker, role);
    for kind in [BackendKind::Seatbelt, BackendKind::Landlock] {
        let host = crate::dispatch_internal::system_prompt_as_sent(role.clone(), Some(kind), ws.path());
        assert!(host.contains("mounted at `.`") && !host.contains("/workspace"), "{kind:?}: {host}");
        assert!(!host.contains(&real) && !host.contains(&ws.path().display().to_string()), "{kind:?}: {host}");
    }
}
