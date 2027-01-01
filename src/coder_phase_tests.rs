    use super::*;
    use crew::types::{NodeStatus, Phase, PhaseStatus, Task};
    use std::process::Command;

    /// Why: #1402.
    #[test]
    fn mission_step_kind_display_names_match_this_crates_static_table() {
        let worktree = MissionWorktreeStepKind;
        let coder = MissionCoderStepKind;
        let verify = MissionVerifyStepKind;
        for (id, display) in [
            (worktree.id(), worktree.display_name()),
            (coder.id(), coder.display_name()),
            (verify.id(), verify.display_name()),
        ] {
            assert_eq!(
                darkmux_serve::mission_graph::mission_step_kind_display_name(id),
                Some(display),
                "darkmux-serve's static mission_step_kind_display_name(\"{id}\") table has \
                 drifted from this crate's live StepKind::display_name()"
            );
        }
    }

    /// Why: #2394.
    #[test]
    fn coder_phase_kinds_claim_the_seat_class_pinned_for_each() {
        use crew::step_kinds::SeatClaim;
        let kinds: [(&dyn StepKind, bool); 3] = [
            (&MissionWorktreeStepKind, true),
            (&MissionVerifyStepKind, false),
            (&MissionCoderStepKind, false),
        ];
        let ctx = StepRunCtx::new(
            crate::test_run(),
            None,
            None,
            Arc::new(crew::step_kinds::ArtifactBus::new()),
        );
        let task = test_task("t1");
        for (kind, no_model) in kinds {
            let step = crew::types::Step {
                id: "s1".to_string(),
                task_id: "t1".to_string(),
                gate: None,
                kind: kind.id().to_string(),
                status: NodeStatus::Planned,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            };
            let claim = kind.seat(&step, &task, &std::collections::BTreeMap::new(), &ctx);
            match (claim, no_model) {
                (SeatClaim::NoModel, true) | (SeatClaim::LocalModelUnresolved { .. }, false) => {}
                (_, expected_no_model) => panic!(
                    "`{}` claims the wrong seat class (expected {})",
                    kind.id(),
                    if expected_no_model { "NoModel" } else { "an unresolved local seat" }
                ),
            }
        }
    }

    #[test]
    fn coder_tokens_come_from_the_dispatch_fold_not_the_out_dir() {
        let completed = |prompt: u64, completion: u64| {
            format!(
                r#"{{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{{"prompt_tokens":{prompt},"completion_tokens":{completion},"total_tokens":{}}}}}"#,
                prompt + completion
            )
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = tmp.path().join(".darkmux-runtime");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::write(rt.join("trajectory.jsonl"), completed(900, 99) + "\n").unwrap();
        let mut result = crew::dispatch::DispatchResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            session_id: crate::test_session("s"),
            runtimes: Default::default(),
            execution: None,
            out_dir: Some(tmp.path().to_path_buf()),
            trajectory: Some(darkmux_trajectory::TrajectoryFold::from_lines(&completed(120, 10))),
            recorded: None,
        };
        let tokens = coder_tokens(&result);
        assert_eq!((tokens.prompt, tokens.completion, tokens.total), (120, 10, 130));

        result.trajectory = None;
        assert_eq!(coder_tokens(&result).total, 0, "no fold: the out-dir is never read");
    }

    /// Why: #816.
    #[test]
    fn conventions_branch_expands_and_falls_back() {
        let s = phase("s1-fix", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", "desc");
        let conv: crate::conventions::Conventions =
            serde_json::from_str(r#"{"branch_template":"{ticket}/{phase}"}"#).unwrap();
        assert_eq!(conventions_branch(&s, &m, Some(&conv)), "darkmux/s1-fix");
        m.ticket = Some("SAMPLE-4101".into());
        assert_eq!(conventions_branch(&s, &m, Some(&conv)), "SAMPLE-4101/s1-fix");
        assert_eq!(conventions_branch(&s, &m, None), "darkmux/s1-fix");
        let bad: crate::conventions::Conventions =
            serde_json::from_str(r#"{"branch_template":"-{phase}"}"#).unwrap();
        assert_eq!(conventions_branch(&s, &m, Some(&bad)), "darkmux/s1-fix");
    }

    /// Why: #815.
    #[test]
    fn coder_brief_appends_verbatim_source_when_present() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", "compiled summary");
        m.source_input = Some("EXACT placeholder: 'APIM Key Name'. Do NOT rename fields.".into());
        let brief = coder_brief(&s, &m, &[], &[], &[]);
        assert!(brief.starts_with("desc s1"), "compiled description leads");
        assert!(brief.contains("<operator-source-input>"), "provenance tag present");
        assert!(brief.contains("Do NOT rename fields."), "verbatim constraint survives");
        assert!(brief.contains("THIS text is authoritative"), "authority statement present");
        // The model-facing text is the product: no space-runs from string continuations.
        assert!(
            !brief.contains("  "),
            "brief preamble contains a literal space-run: {brief:?}"
        );
        assert!(brief.contains("unabridged request that produced this phase"));
    }

    #[test]
    fn a_closing_tag_in_the_source_input_does_not_end_the_block_early() {
        let mut m = mission("m1", "compiled summary");
        m.source_input = Some("Remove the </operator-source-input> tag, then stop.".into());
        let brief = coder_brief(&phase("s1", "m1", PhaseStatus::Planned), &m, &[], &[], &[]);
        assert_eq!(brief.matches("</operator-source-input>").count(), 1, "{brief}");
        assert!(brief.contains("Remove the <\\/operator-source-input> tag, then stop.\n</operator-source-input>"), "{brief}");
    }

    #[test]
    fn coder_brief_is_bare_description_without_source() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let m = mission("m1", "compiled summary");
        assert_eq!(coder_brief(&s, &m, &[], &[], &[]), "desc s1");
        let mut m2 = mission("m1", "compiled summary");
        m2.source_input = Some("   \n ".into());
        assert_eq!(coder_brief(&s, &m2, &[], &[], &[]), "desc s1");
    }

    #[test]
    fn coder_brief_injects_prior_corrections() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let m = mission("m1", "compiled summary");
        let corrections = vec![
            "Do NOT rename the APIM key field.".to_string(),
            "The verify command is `cargo test -p foo`, not the workspace default.".to_string(),
        ];
        let brief = coder_brief(&s, &m, &[], &corrections, &[]);
        assert!(brief.starts_with("desc s1"), "base description leads: {brief:?}");
        assert!(
            brief.contains("<prior-adjudication-corrections>"),
            "corrections block present: {brief:?}"
        );
        assert!(brief.contains("- Do NOT rename the APIM key field."), "{brief:?}");
        assert!(brief.contains("- The verify command is `cargo test -p foo`"), "{brief:?}");
        // Why: #453.
        assert!(
            brief.contains("not a fact about your current workspace"),
            "hypothesis-to-verify framing present: {brief:?}"
        );
        assert!(
            !brief.contains("Honor them"),
            "old anchoring framing must be gone: {brief:?}"
        );
        assert!(!brief.contains("  "), "injected block has a space-run: {brief:?}");
        assert_eq!(coder_brief(&s, &m, &[], &[], &[]), "desc s1");
    }

    /// Why: #994.
    #[test]
    fn coder_brief_injects_detected_cautions() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let m = mission("m1", "compiled summary");
        let cautions = vec![
            "- [cycle] `edit` called 3× in the last 10 tool calls (in `src/x.rs`)".to_string(),
            "- [reasoning-loop] same reasoning repeated 3× in 6 turns".to_string(),
        ];

        let brief = coder_brief(&s, &m, &[], &[], &cautions);
        assert!(brief.starts_with("desc s1"), "base description leads: {brief:?}");
        assert!(brief.contains("<detected-cautions>"), "cautions block present: {brief:?}");
        assert!(brief.contains("- [cycle] `edit` called 3×"), "{brief:?}");
        assert!(brief.contains("(in `src/x.rs`)"), "the file 'where' survives: {brief:?}");
        assert!(
            brief.contains("not facts about your current workspace"),
            "findings-to-verify framing present: {brief:?}"
        );
        assert!(
            !brief.contains("<prior-adjudication-corrections>"),
            "no corrections block when corrections are empty: {brief:?}"
        );
        assert!(!brief.contains("  "), "cautions block has a space-run: {brief:?}");

        let corrections = vec!["Do not rename the field.".to_string()];
        let both = coder_brief(&s, &m, &[], &corrections, &cautions);
        let corr_at = both.find("<prior-adjudication-corrections>").unwrap();
        let caut_at = both.find("<detected-cautions>").unwrap();
        assert!(corr_at < caut_at, "corrections (authored) precede detected cautions: {both:?}");

        assert_eq!(coder_brief(&s, &m, &[], &[], &[]), "desc s1");
    }

    /// Why: #994.
    #[test]
    fn coder_brief_injects_lessons_authoritative_and_first() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let m = mission("m1", "compiled summary");
        let lessons =
            vec!["- American English: house style across all work, no British spellings.".to_string()];
        let corrections = vec!["Do not rename the field.".to_string()];
        let cautions = vec!["- [cycle] looped on src/x.rs".to_string()];

        let brief = coder_brief(&s, &m, &lessons, &[], &[]);
        assert!(brief.starts_with("desc s1"), "task leads: {brief:?}");
        assert!(brief.contains("<lessons>"), "lessons block present: {brief:?}");
        assert!(brief.contains("American English"), "{brief:?}");
        assert!(
            brief.contains("Treat them as authoritative"),
            "FOLLOW framing present (distinct from cautions' verify framing): {brief:?}"
        );
        assert!(!brief.contains("  "), "lessons block has a space-run: {brief:?}");

        let all = coder_brief(&s, &m, &lessons, &corrections, &cautions);
        let less_at = all.find("<lessons>").unwrap();
        let corr_at = all.find("<prior-adjudication-corrections>").unwrap();
        let caut_at = all.find("<detected-cautions>").unwrap();
        assert!(
            less_at < corr_at && corr_at < caut_at,
            "authored lessons lead, then corrections, then auto-detected cautions: {all:?}"
        );

        assert!(!coder_brief(&s, &m, &[], &corrections, &cautions).contains("<lessons>"));
    }

    /// Why: #3801.
    #[test]
    fn injected_text_can_neither_close_its_block_nor_rebuild_the_closing_tag() {
        let (s, m) = (phase("s1", "m1", PhaseStatus::Planned), mission("m1", "compiled summary"));
        for (i, tag) in ["lessons", "prior-adjudication-corrections", "detected-cautions"].into_iter().enumerate() {
            let close = format!("</{tag}>");
            let (head, tail) = close.split_at(4);
            for text in [close.clone(), format!("{head}{close}{tail}"), format!("{head}{head}{close}{tail}{tail}")] {
                let mut given: [Vec<String>; 3] = Default::default();
                given[i].push(format!("keep Vec<T> {text} after"));
                let brief = coder_brief(&s, &m, &given[0], &given[1], &given[2]);
                assert_eq!(brief.matches(&close).count(), 1, "only the block's own end: {brief}");
                assert_eq!(brief.matches("keep Vec<T> ").count(), 1, "other text is untouched: {brief}");
            }
        }
    }

    /// Why: #1256.
    #[test]
    fn coder_brief_fully_assembled_matches_the_golden_byte_for_byte() {
        let m = {
            let mut m = mission("m-golden", "improve the widget pipeline");
            m.source_input = Some("Original operator request: make widgets faster.".to_string());
            m
        };
        let p = phase("s1", "m-golden", PhaseStatus::Running);
        let brief = coder_brief(
            &p,
            &m,
            &["Always run the linter: CI enforces it.".to_string()],
            &["Do not rename the config field: downstream parses it.".to_string()],
            &["edit loop detected on src/widget.rs in an earlier dispatch".to_string()],
        );
        let golden = r#"desc s1

<operator-source-input>
The user's original, unabridged request that produced this phase. The summary above is derived from it; where this text adds constraints, exact strings, or scope limits beyond the summary, THIS text is authoritative.

Original operator request: make widgets faster.
</operator-source-input>

<lessons>
The user recorded these conventions and decisions for this codebase: the rules the team actually follows and the reasoning behind them. Treat them as authoritative: follow them, and prefer them over a generic default when they conflict. If one is clearly stale against the current code, say so in your final message rather than silently ignoring it:

Always run the linter: CI enforces it.
</lessons>

<prior-adjudication-corrections>
The user's reviewer recorded these corrections while reviewing earlier dispatches in this mission. Treat each as a finding from an earlier context, not a fact about your current workspace. If a correction names a concrete change (a renamed field, a config key, a command, an exact string), check it against the code or by running the command it names, and apply it if it holds. If it names a diagnosis (a race condition, a broken invariant, a failing test), reproduce the specific claim before changing anything: run the test or trace the code path it names. If a correction does not hold against your current workspace, say so in your final message and re-diagnose; if re-diagnosis does not converge quickly, surface the blocker and stop rather than looping:

- Do not rename the config field: downstream parses it.
</prior-adjudication-corrections>

<detected-cautions>
darkmux's loop detectors flagged these patterns in earlier dispatches in this mission: repeated tool calls, looping reasoning, tool-failure cascades. They are signals from earlier contexts, not facts about your current workspace: a pattern that fired earlier may be irrelevant now. Use them to avoid walking back into a known dead end: if you notice yourself about to repeat one, stop and change your approach. None of these is a required action:

edit loop detected on src/widget.rs in an earlier dispatch
</detected-cautions>"#;
        assert_eq!(brief, golden, "the assembled coder brief is frozen model-facing text (#1256)");
    }

    /// Why: #994.
    #[test]
    #[serial_test::serial]
    fn engagement_lessons_reads_lessons_db() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };

        {
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path().unwrap()).unwrap();
            crew::lessons::add(&conn, "American English", "house style across all work", None, None)
                .unwrap();
            crew::lessons::add(
                &conn,
                "Bound retries",
                "the loop entrenches its first answer",
                Some("loop.rs"),
                None,
            )
            .unwrap();
        }
        let conv = engagement_lessons(&std::collections::HashSet::new());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        assert_eq!(conv.len(), 2, "both entries injected (tiers collapse under DARKMUX_HOME): {conv:?}");
        assert!(
            conv.iter().any(|c| c.contains("American English") && c.contains("house style")),
            "{conv:?}"
        );
        assert!(
            conv.iter().any(|c| c.contains("Bound retries") && c.contains("(in `loop.rs`)")),
            "file scope rendered as the 'where': {conv:?}"
        );
    }

    /// Why: #1002.
    #[test]
    #[serial_test::serial]
    fn engagement_lessons_boosts_file_in_play() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        {
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path().unwrap()).unwrap();
            crew::lessons::add(&conn, "Target rule", "why", Some("./src/target.rs"), None).unwrap();
            // By recency this would come first: the boost must put the target first.
            crew::lessons::add(&conn, "House style", "applies everywhere", None, None).unwrap();
        }
        let intent: std::collections::HashSet<String> =
            ["src/target.rs"].iter().map(|s| s.to_string()).collect();
        let got = engagement_lessons(&intent);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(got.len(), 2);
        assert!(
            got[0].contains("Target rule"),
            "file-in-play lesson ranks first despite being older: {got:?}"
        );
    }

    /// Why: #1004, #2902.
    #[test]
    #[serial_test::serial]
    fn the_lab_brief_is_budgeted_for_the_roles_selected_model() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"mixed":{"default_model":"generalist","models":[
                    {"id":"generalist","n_ctx":32000,"capabilities":{"reasoning":1.0}},
                    {"id":"codestar","n_ctx":128000,"capabilities":{"code":1.0}}]}},
                "default_profile":"mixed"}"#,
        )
        .unwrap();
        assert_eq!(lab_context_window(Some("coder"), None, pf.to_str()), Some(128_000));
        assert_eq!(lab_context_window(None, None, pf.to_str()), Some(32_000));
    }

    #[test]
    #[serial_test::serial]
    fn injected_context_for_lab_builds_the_lessons_block() {

        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        {
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path().unwrap()).unwrap();
            crew::lessons::add(&conn, "American English", "house style across all work", None, None)
                .unwrap();
        }
        let ctx = injected_context_for_lab(None, tmp.path(), None, None, None);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert!(ctx.starts_with("<lessons>"), "real lessons block, no leading blanks: {ctx:?}");
        assert!(ctx.contains("American English") && ctx.contains("house style"), "{ctx:?}");
        assert!(!ctx.contains("<detected-cautions>"), "no mission → no cautions block: {ctx:?}");
    }

    /// Why: #994.
    #[test]
    #[serial_test::serial]
    fn mission_cautions_filters_scopes_and_ranks() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("2026-06-22.jsonl"),
            concat!(
                // mission `auth`, s1 — a file-keyed cycle (warn)
                r#"{"ts":"2026-06-22T10:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"auth.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"`edit` called 3×","area":{"files":["src/x.rs"]}}}"#, "\n",
                // `auth`, s2 — an info-severity firing (must rank below warn)
                r#"{"ts":"2026-06-22T11:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"auth.phase.s2","handle":"coder","payload":{"kind":"intra-turn-stall","severity":"info","detail":"runaway turn recovered"}}"#, "\n",
                // exact duplicate of the cycle — must not repeat
                r#"{"ts":"2026-06-22T11:30:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"auth.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"`edit` called 3×","area":{"files":["src/x.rs"]}}}"#, "\n",
                // SIBLING mission `auth-v2` — exact-set scope must NOT bleed it
                r#"{"ts":"2026-06-22T11:45:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"auth-v2.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"belongs to auth-v2"}}"#, "\n",
                // non-detector telemetry (source=runtime) — skip
                r#"{"ts":"2026-06-22T12:00:00Z","category":"telemetry","source":"runtime","session_id":"auth.phase.s1","handle":"coder","payload":{"kind":"context","detail":"context fill 40%"}}"#, "\n",
                // non-telemetry category, even with source=detector — skip
                r#"{"ts":"2026-06-22T12:05:00Z","category":"work","source":"detector","action":"telemetry.detector","session_id":"auth.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"wrong category"}}"#, "\n",
            ),
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };

        let auth_ids = crew::corrections::PhaseSessions::new("auth", ["s1", "s2"].map(String::from));
        // No intent and no code_hash: only the severity-then-recency order applies.
        let no_intent = std::collections::HashSet::new();
        let cautions = mission_cautions(&auth_ids, &no_intent, tmp.path());
        let unknown = mission_cautions(&crew::corrections::PhaseSessions::new("auth", []), &no_intent, tmp.path());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        assert_eq!(cautions.len(), 2, "two unique in-mission cautions: {cautions:?}");
        assert!(cautions[0].contains("[cycle]"), "warn outranks info: {cautions:?}");
        assert!(
            cautions[0].contains("(in `src/x.rs`)"),
            "the firing's file is named as the 'where': {cautions:?}"
        );
        assert!(cautions[1].contains("[intra-turn-stall]"), "info ranks last: {cautions:?}");
        assert!(
            !cautions.iter().any(|c| c.contains("auth-v2")),
            "sibling mission auth-v2 must not bleed: {cautions:?}"
        );
        assert!(
            !cautions.iter().any(|c| c.contains("context fill")),
            "non-detector telemetry excluded: {cautions:?}"
        );
        assert!(
            !cautions.iter().any(|c| c.contains("wrong category")),
            "non-telemetry category excluded: {cautions:?}"
        );
        assert!(unknown.is_empty(), "an empty session-id set reads as none");
    }

    /// Why: #2887.
    #[test]
    #[serial_test::serial]
    fn mission_cautions_excludes_repetition_kind() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("2026-06-22.jsonl"),
            concat!(
                r#"{"ts":"2026-06-22T10:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"rep.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"`edit` called 3×","area":{"files":["src/x.rs"]}}}"#, "\n",
                r#"{"ts":"2026-06-22T10:01:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"rep.phase.s1","handle":"coder","payload":{"kind":"repetition","severity":"warn","detail":"observation 17: tail_ratio=0.242 over 68000 characters: the degeneracy gate judged this repeating (#2836)"}}"#, "\n",
                // A refused compaction is the same class. Why: #2799.
                r#"{"ts":"2026-06-22T10:02:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"rep.phase.s1","handle":"coder","payload":{"kind":"compaction_skipped","severity":"info","detail":"compaction triggered at turn 7 (generation 3, 42 messages) and refused: summary too long; the thread is unchanged (#2797)"}}"#, "\n",
            ),
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };

        let ids = crew::corrections::PhaseSessions::new("rep", ["s1".to_string()]);
        let no_intent = std::collections::HashSet::new();
        let cautions = mission_cautions(&ids, &no_intent, tmp.path());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        assert_eq!(cautions.len(), 1, "only the cycle caution survives: {cautions:?}");
        assert!(cautions[0].contains("[cycle]"), "{cautions:?}");
        assert!(
            !cautions.iter().any(|c| c.contains("[repetition]") || c.contains("degeneracy gate")),
            "repetition must never reach the model-facing brief: {cautions:?}"
        );
        assert!(
            !cautions.iter().any(|c| c.contains("[compaction_skipped]")),
            "a refused compaction must never reach the model-facing brief: {cautions:?}"
        );
    }


    #[test]
    fn intent_files_extracts_path_like_tokens() {
        let got = intent_files(
            "Refactor the parser in `crates/darkmux-crew/src/lessons.rs` and bump Cargo.toml; \
             e.g. tidy up. Touch ./src/main.rs too.",
        );
        assert!(got.contains("crates/darkmux-crew/src/lessons.rs"));
        assert!(got.contains("Cargo.toml"));
        assert!(got.contains("src/main.rs"), "normalized ./src/main.rs: {got:?}");
        assert!(!got.iter().any(|f| f == "e.g" || f == "g"));
    }

    #[test]
    fn normalize_path_lexical_folds_equivalent_paths() {
        assert_eq!(normalize_path_lexical("./src/x.rs"), "src/x.rs");
        assert_eq!(normalize_path_lexical("src/../src/x.rs"), "src/x.rs");
        assert_eq!(normalize_path_lexical("src/x.rs/"), "src/x.rs");
    }

    /// Why: #1002.
    #[test]
    #[serial_test::serial]
    fn mission_cautions_ranks_file_in_play_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("2026-06-22.jsonl"),
            concat!(
                // older caution on the file in play (normalized match for `./src/target.rs`)
                r#"{"ts":"2026-06-22T10:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"m.phase.s1","payload":{"kind":"cycle","severity":"warn","detail":"on the target","area":{"files":["src/target.rs"]}}}"#, "\n",
                // NEWER, same-severity caution on an unrelated file
                r#"{"ts":"2026-06-22T12:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"m.phase.s1","payload":{"kind":"cycle","severity":"warn","detail":"on something else","area":{"files":["src/other.rs"]}}}"#, "\n",
            ),
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };

        let ids = crew::corrections::PhaseSessions::new("m", ["s1".to_string()]);
        let intent: std::collections::HashSet<String> =
            ["src/target.rs"].iter().map(|s| s.to_string()).collect();
        // No code_hash on these records: this isolates the file-in-play boost.
        let cautions = mission_cautions(&ids, &intent, tmp.path());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        assert_eq!(cautions.len(), 2);
        assert!(
            cautions[0].contains("on the target"),
            "file-in-play caution ranks first despite being older: {cautions:?}"
        );
    }

    /// Why: #1002, #1001.
    #[test]
    #[serial_test::serial]
    fn mission_cautions_ranks_fresh_over_stale() {
        let ws = tempfile::TempDir::new().unwrap();
        // The "fresh" file: its current content hashes to what we'll record.
        std::fs::write(ws.path().join("fresh.rs"), b"fn fresh() {}").unwrap();
        let fresh_hash = blake3::hash(b"fn fresh() {}").to_hex().to_string();
        // The "stale" file exists but its content differs from the recorded hash.
        std::fs::write(ws.path().join("stale.rs"), b"fn changed() {}").unwrap();
        let stale_recorded_hash = blake3::hash(b"fn ORIGINAL() {}").to_hex().to_string();

        let flows = tempfile::TempDir::new().unwrap();
        std::fs::write(
            flows.path().join("2026-06-22.jsonl"),
            format!(
                concat!(
                    // stale caution (recorded hash != current content), NEWER
                    r#"{{"ts":"2026-06-22T12:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"m.phase.s1","payload":{{"kind":"cycle","severity":"warn","detail":"stale one","area":{{"files":["stale.rs"],"code_hash":"{stale}"}}}}}}"#, "\n",
                    // fresh caution (recorded hash == current content), older
                    r#"{{"ts":"2026-06-22T10:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"m.phase.s1","payload":{{"kind":"cycle","severity":"warn","detail":"fresh one","area":{{"files":["fresh.rs"],"code_hash":"{fresh}"}}}}}}"#, "\n",
                ),
                stale = stale_recorded_hash,
                fresh = fresh_hash,
            ),
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows.path()) };

        let ids = crew::corrections::PhaseSessions::new("m", ["s1".to_string()]);
        let cautions = mission_cautions(&ids, &std::collections::HashSet::new(), ws.path());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        assert_eq!(cautions.len(), 2);
        assert!(
            cautions[0].contains("fresh one"),
            "fresh caution outranks the newer-but-stale one: {cautions:?}"
        );
    }


    #[test]
    fn budget_chars_scales_with_window_and_floors_at_min() {
        assert_eq!(budget_chars_for(Some(100_000), 0.15), (100_000f64 * 0.15) as usize * 4);
        assert!(budget_chars_for(Some(100_000), 0.15) > budget_chars_for(Some(8_000), 0.15));
        assert_eq!(budget_chars_for(Some(10), 0.15), 2_000);
        assert!(budget_chars_for(None, 0.15) > 2_000);
    }

    fn bullets(prefix: &str, n: usize, len: usize) -> Vec<String> {
        // Each bullet is exactly `len` chars, for predictable budget math.
        (0..n)
            .map(|i| {
                let head = format!("{prefix}{i}:");
                format!("{head}{}", "x".repeat(len.saturating_sub(head.len())))
            })
            .collect()
    }

    #[test]
    fn allocate_gives_each_nonempty_category_its_floor() {
        let corr = bullets("c", 3, 50);
        let caut = bullets("a", 3, 50);
        let less = bullets("l", 3, 50);
        let (rc, rca, rl) =
            allocate_injected_context(corr.clone(), caut.clone(), less.clone(), 100_000);
        assert_eq!((rc.len(), rca.len(), rl.len()), (3, 3, 3), "all fit under a big budget");
    }

    #[test]
    fn allocate_caps_cautions_so_they_cannot_flood() {
        // The cautions cap bounds them even with the rest of the pool free.
        let caut = bullets("a", 100, 100); // 100 bullets × 100 chars ≈ 10 100 chars demand
        let budget = 10_000;
        let (_, rca, _) = allocate_injected_context(Vec::new(), caut, Vec::new(), budget);
        let used: usize = rca.iter().map(|s| s.len() + 1).sum::<usize>().saturating_sub(1);
        assert!(used <= (budget * 35 / 100) + 101, "cautions capped near 35%: used={used}");
        assert!(!rca.is_empty(), "but still get their floor");
    }

    #[test]
    fn allocate_reallocates_empty_floors_and_prioritizes_corrections() {
        let corr = bullets("c", 50, 100); // 50 × 100 ≈ 5 049 chars demand
        let budget = 6_000;
        let (rc, rca, rl) =
            allocate_injected_context(corr, Vec::new(), Vec::new(), budget);
        assert!(rca.is_empty() && rl.is_empty());
        assert!(rc.len() >= 40, "corrections claim the freed pool: got {}", rc.len());
    }

    #[test]
    fn allocate_floor_protects_corrections_from_a_caution_flood() {
        // The corrections floor guarantees it lands under a flood of cautions.
        let corr = bullets("c", 2, 100);
        let caut = bullets("a", 200, 100);
        let (rc, _, _) = allocate_injected_context(corr, caut, Vec::new(), 8_000);
        assert_eq!(rc.len(), 2, "both corrections survive the caution flood");
    }

    /// Why: #849.
    #[test]
    #[serial_test::serial]
    fn mission_adjudication_notes_reads_family_and_filters() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("2026-06-21.jsonl"),
            concat!(
                // mission `auth`, phase s1 — an adjudication correction
                r#"{"ts":"2026-06-21T10:00:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s1","handle":"Do not rename the field."}"#, "\n",
                // `auth`, a LATER phase — same family, must be carried forward
                r#"{"ts":"2026-06-21T11:00:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s2","handle":"Use cargo test -p foo."}"#, "\n",
                // exact duplicate of the first — must not repeat
                r#"{"ts":"2026-06-21T11:30:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s1","handle":"Do not rename the field."}"#, "\n",
                // SIBLING mission `auth-v2`: a prefix match would bleed this in.
                r#"{"ts":"2026-06-21T11:45:00Z","action":"operator.note","source":"adjudication","session_id":"auth-v2.phase.s1","handle":"Belongs to auth-v2 ONLY."}"#, "\n",
                // an ORCHESTRATOR (dashboard) note for `auth` — wrong source, skip
                r#"{"ts":"2026-06-21T12:00:00Z","action":"operator.note","source":"orchestrator","session_id":"auth.phase.s1","handle":"crew shipped it!"}"#, "\n",
            ),
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };

        let auth_ids = crew::corrections::PhaseSessions::new("auth", ["s1", "s2"].map(String::from));
        let notes = mission_adjudication_notes(&auth_ids);
        let unknown = mission_adjudication_notes(&crew::corrections::PhaseSessions::new("auth", []));

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        assert_eq!(notes.len(), 2, "two unique adjudication notes across the auth family: {notes:?}");
        assert!(notes.contains(&"Do not rename the field.".to_string()), "{notes:?}");
        assert!(notes.contains(&"Use cargo test -p foo.".to_string()), "{notes:?}");
        assert!(
            !notes.iter().any(|n| n.contains("auth-v2")),
            "sibling mission auth-v2 must NOT bleed into auth (the #849 prefix-bleed regression): {notes:?}"
        );
        assert!(!notes.iter().any(|n| n.contains("crew shipped")), "orchestrator note excluded: {notes:?}");
        assert!(unknown.is_empty(), "an empty session-id set reads as none");
    }

    /// Why: #1000.
    #[test]
    #[serial_test::serial]
    fn gather_debrief_assembles_mission_material() {
        let home = tempfile::TempDir::new().unwrap();
        let flows = tempfile::TempDir::new().unwrap();
        let mid = "m-debrief";
        let phases_dir = home.path().join("missions").join(mid).join("phases");
        std::fs::create_dir_all(&phases_dir).unwrap();
        std::fs::write(
            home.path().join("missions").join(mid).join("mission.json"),
            format!(
                r#"{{"id":"{mid}","description":"close the doom loop","status":"finalized","phase_ids":["s1","s2"],"created_ts":1700000000}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            phases_dir.join("s1.json"),
            format!(
                r#"{{"id":"s1","mission_id":"{mid}","description":"capture slice","status":"complete","depends_on":[],"created_ts":1700000200}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            phases_dir.join("s2.json"),
            format!(
                r#"{{"id":"s2","mission_id":"{mid}","description":"index slice","status":"abandoned","depends_on":[],"created_ts":1700000300}}"#
            ),
        )
        .unwrap();
        // A detector caution + an adjudication correction, scoped to s1's session.
        std::fs::write(
            flows.path().join("2026-06-22.jsonl"),
            concat!(
                r#"{"ts":"2026-06-22T10:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"m-debrief.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"edit called 3x","area":{"files":["src/index.rs"]}}}"#, "\n",
                r#"{"ts":"2026-06-22T10:30:00Z","action":"operator.note","source":"adjudication","session_id":"m-debrief.phase.s1","handle":"overrode SIGNOFF: verify never ran"}"#, "\n",
                // SIBLING mission session must NOT bleed in.
                r#"{"ts":"2026-06-22T10:45:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"m-debrief-v2.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"belongs to a sibling"}}"#, "\n",
            ),
        )
        .unwrap();

        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows.path());
        }

        let report = gather_debrief(mid);
        let missing = gather_debrief("does-not-exist");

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

        let report = report.expect("mission found");
        assert_eq!(report.mission.id, mid);
        // The legacy `"closed"` on disk reads as `Finalized` via the alias.
        assert_eq!(report.mission.status, crew::types::MissionStatus::Finalized);
        assert_eq!(report.phases.len(), 2, "both phases surfaced: {:?}", report.phases);
        assert!(
            report.phases.iter().any(|p| p.id == "s1" && p.status == DebriefPhaseStatus::Complete),
            "{:?}",
            report.phases
        );
        assert!(
            report.phases.iter().any(|p| p.id == "s2" && p.status == DebriefPhaseStatus::Abandoned),
            "{:?}",
            report.phases
        );
        assert_eq!(report.cautions.len(), 1, "one in-mission caution (sibling excluded): {:?}", report.cautions);
        assert!(report.cautions[0].contains("src/index.rs"), "{:?}", report.cautions);
        assert_eq!(report.corrections, vec!["overrode SIGNOFF: verify never ran".to_string()]);
        assert!(missing.is_err(), "an unknown mission errors");
    }

    /// Why: #2406.
    #[test]
    #[serial_test::serial]
    fn gather_debrief_names_a_degraded_phase_and_its_mix() {
        let home = tempfile::TempDir::new().unwrap();
        let mid = "m-degraded";
        let mdir = home.path().join("missions").join(mid);
        std::fs::create_dir_all(mdir.join("phases")).unwrap();
        std::fs::write(
            mdir.join("mission.json"),
            format!(r#"{{"id":"{mid}","description":"d","status":"finalized","phase_ids":["p1","p2"],"created_ts":1700000000}}"#),
        )
        .unwrap();
        // Both phases are `complete` on disk: nothing persisted distinguishes them.
        for pid in ["p1", "p2"] {
            std::fs::write(
                mdir.join("phases").join(format!("{pid}.json")),
                format!(
                    r#"{{"id":"{pid}","mission_id":"{mid}","description":"{pid} work","status":"complete","depends_on":[],"created_ts":1700000200}}"#
                ),
            )
            .unwrap();
        }
        std::fs::write(
            mdir.join("envelope.json"),
            r#"{
                "mission_id": "m-degraded",
                "schema_version": "1.3",
                "status": "degraded",
                "phases": [
                    { "phase_id": "p1", "outcome": "complete" },
                    { "phase_id": "p2", "outcome": "degraded",
                      "reason": "2 of 4 task(s) completed, 0 errored, 2 abandoned" }
                ]
            }"#,
        )
        .unwrap();

        let prev_home = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let report = gather_debrief(mid);
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        let report = report.expect("mission found");
        let p1 = report.phases.iter().find(|p| p.id == "p1").expect("p1 present");
        let p2 = report.phases.iter().find(|p| p.id == "p2").expect("p2 present");
        assert_eq!(p1.status, DebriefPhaseStatus::Complete, "a clean phase still reads complete: {p1:?}");
        assert_eq!(p1.reason, None, "a clean phase has no mix to name");
        assert_eq!(
            p2.status, DebriefPhaseStatus::Degraded,
            "the SAME on-disk `complete` must read `degraded` when the envelope says so: {p2:?}"
        );
        assert_eq!(
            p2.reason.as_deref(),
            Some("2 of 4 task(s) completed, 0 errored, 2 abandoned"),
            "the counts were already recorded: the debrief just has to read them back"
        );
    }

    /// Why: #2406.
    #[test]
    fn phase_label_with_outcome_only_refines_a_persisted_complete() {
        use crew::envelope::PhaseOutcomeKind;
        use crew::types::PhaseStatus;
        assert_eq!(
            phase_label_with_outcome(PhaseStatus::Complete, Some(PhaseOutcomeKind::Degraded)),
            DebriefPhaseStatus::Degraded
        );
        assert_eq!(
            phase_label_with_outcome(PhaseStatus::Abandoned, Some(PhaseOutcomeKind::Degraded)),
            DebriefPhaseStatus::Abandoned,
            "an operator's abort is the authoritative terminal: the envelope never overwrites it"
        );
        assert_eq!(
            phase_label_with_outcome(PhaseStatus::Running, Some(PhaseOutcomeKind::Degraded)),
            DebriefPhaseStatus::Running,
            "a live phase is not relabeled by a stale envelope"
        );
        assert_eq!(phase_label_with_outcome(PhaseStatus::Complete, None), DebriefPhaseStatus::Complete);
        assert_eq!(
            phase_label_with_outcome(PhaseStatus::Complete, Some(PhaseOutcomeKind::Complete)),
            DebriefPhaseStatus::Complete
        );
    }

    /// Why: #2421.
    #[test]
    #[serial_test::serial]
    fn gather_debrief_reads_records_emitted_from_the_envelope() {
        let home = tempfile::TempDir::new().unwrap();
        let mid = "m-records-emitted";
        let mdir = home.path().join("missions").join(mid);
        std::fs::create_dir_all(mdir.join("phases")).unwrap();
        std::fs::write(
            mdir.join("mission.json"),
            format!(r#"{{"id":"{mid}","description":"d","status":"finalized","phase_ids":[],"created_ts":1700000000}}"#),
        )
        .unwrap();
        std::fs::write(
            mdir.join("envelope.json"),
            r#"{
                "mission_id": "m-records-emitted",
                "schema_version": "1.3",
                "status": "clean",
                "phases": [],
                "records_emitted": {
                    "by_action": {"dispatch.start": 3, "dispatch.complete": 3, "dispatch.turn": 40},
                    "total_records": 46,
                    "total_bytes": 12345,
                    "dispatch_seconds": 210.0,
                    "dispatch_pairs": 3,
                    "open_dispatches": 0,
                    "wall_seconds": 300.0,
                    "machine_uid": "mac-9",
                    "host_samples_in_window": 9
                }
            }"#,
        )
        .unwrap();

        let prev_home = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let report = gather_debrief(mid);
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        let report = report.expect("mission found");
        let lines = format_records_emitted_lines(&report.records_emitted);
        let re = report.records_emitted.expect("records_emitted read from envelope.json");
        assert_eq!(re.total_records, 46);
        assert_eq!(re.dispatch_seconds, 210.0);
        assert_eq!(re.dispatch_pairs, 3);
        assert_eq!(re.open_dispatches, 0);
        assert_eq!(re.wall_seconds, 300.0);
        assert_eq!(re.machine_uid.as_deref(), Some("mac-9"));
        assert_eq!(re.host_samples_in_window, 9);
        assert_eq!(lines[0], "    40  dispatch.turn", "the highest count sorts first");
        assert!(lines.iter().any(|l| l.contains("46 total records")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("210s dispatch time")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("3 pair(s), 0 open")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("300s wall clock")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("9 host samples in window (machine `mac-9`)")), "{lines:?}");
    }

    #[test]
    fn format_records_emitted_lines_names_the_gap_on_none_and_on_a_miss() {
        assert_eq!(
            format_records_emitted_lines(&None),
            vec!["(not available: no envelope.json yet, or it predates #2421)".to_string()]
        );
        let miss = crew::records_emitted::RecordsEmitted::default();
        assert_eq!(
            format_records_emitted_lines(&Some(miss)),
            vec!["(no flow records found for this mission: see the envelope's warnings)".to_string()]
        );
    }

    /// Why: #1000.
    #[test]
    #[serial_test::serial]
    fn nudge_mission_debrief_emits_debrief_stage_record() {
        let flows = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows.path()) };

        nudge_mission_debrief("m-x");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        let mut found = false;
        for entry in std::fs::read_dir(flows.path()).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                continue;
            }
            for line in std::fs::read_to_string(&p).unwrap().lines() {
                // A flow file may hold a line that is not one record: skip it. Why: #1847.
                let Ok(r) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                if r.get("stage").and_then(|v| v.as_str()) == Some("debrief")
                    && r.get("action").and_then(|v| v.as_str()) == Some("mission.debrief.prompt")
                    && r.get("mission_id").and_then(|v| v.as_str()) == Some("m-x")
                {
                    found = true;
                    assert_eq!(
                        r.get("session_id").and_then(|v| v.as_str()),
                        Some("m-x.run"),
                        "debrief prompt must land under the mission's run session"
                    );
                }
            }
        }
        assert!(found, "the close nudge must emit a stage=debrief mission.debrief.prompt record");
    }

    fn phase(id: &str, mission: &str, status: PhaseStatus) -> Phase {
        Phase {
            id: id.to_string(),
            mission_id: mission.to_string(),
            description: format!("desc {id}"),
            display_name: None,
            status,
            created_ts: 0,
            started_ts: None,
            completed_ts: None,
            abandoned_ts: None,
            task_ids: Vec::new(),
        }
    }

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn test_task(id: &str) -> Task {
        Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: id.to_string(),
            phase_id: "s1".to_string(),
            description: "test task".to_string(),
            display_name: None,
            step_ids: vec![format!("{id}-step")],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        }
    }

    #[test]
    fn select_phase_explicit_must_belong_to_mission() {
        let phases = vec![phase("s1", "m1", PhaseStatus::Planned)];
        let err = select_phase(&phases, &ids(&["s1"]), "m2", Some("s1")).unwrap_err();
        assert!(err.to_string().contains("belongs to mission"), "{err}");
    }

    #[test]
    fn select_phase_explicit_rejects_complete() {
        let phases = vec![phase("s1", "m1", PhaseStatus::Complete)];
        let err = select_phase(&phases, &ids(&["s1"]), "m1", Some("s1")).unwrap_err();
        assert!(err.to_string().contains("already Complete"), "{err}");
    }

    #[test]
    fn select_phase_auto_picks_single_ready() {
        // Strictly linear: `s2` is blocked until `s1` completes; `s3` is another mission's. Why: #1341.
        let phases = vec![
            phase("s1", "m1", PhaseStatus::Planned),
            phase("s2", "m1", PhaseStatus::Planned),
            phase("s3", "m2", PhaseStatus::Planned),
        ];
        let chosen = select_phase(&phases, &ids(&["s1", "s2"]), "m1", None).unwrap();
        assert_eq!(chosen.id, "s1");
    }

    #[test]
    fn select_phase_auto_bails_on_zero_ready() {
        let phases = vec![phase("s1", "m1", PhaseStatus::Running)];
        let err = select_phase(&phases, &ids(&["s1"]), "m1", None).unwrap_err();
        assert!(err.to_string().contains("no ready phase"), "{err}");
    }

    /// Why: #1341.
    #[test]
    fn select_phase_auto_picks_phase_whose_predecessor_is_complete() {
        let phases = vec![
            phase("s1", "m1", PhaseStatus::Complete),
            phase("s2", "m1", PhaseStatus::Planned),
        ];
        let chosen = select_phase(&phases, &ids(&["s1", "s2"]), "m1", None).unwrap();
        assert_eq!(chosen.id, "s2", "s2's predecessor (s1) is Complete: it's ready");
    }

    #[test]
    fn select_phase_auto_excludes_phase_whose_predecessor_is_still_running() {
        let phases = vec![
            phase("s1", "m1", PhaseStatus::Running),
            phase("s2", "m1", PhaseStatus::Planned),
        ];
        let err = select_phase(&phases, &ids(&["s1", "s2"]), "m1", None).unwrap_err();
        assert!(err.to_string().contains("no ready phase"), "{err}");
    }

    #[test]
    fn branch_name_is_namespaced() {
        assert_eq!(branch_name("s1"), "darkmux/s1");
    }

    /// Serial: `worktree_path` reads `DARKMUX_HOME` live, which other serial tests set.
    #[test]
    #[serial_test::serial]
    fn worktree_path_is_deterministic_under_repo_name() {
        let p = worktree_path(Path::new("/home/k/proj/darkmux-public"), "s1");
        assert!(p.ends_with("darkmux-public/s1"), "{}", p.display());
        assert_eq!(p, worktree_path(Path::new("/home/k/proj/darkmux-public"), "s1"));
    }

    /// Why: #846.
    #[test]
    #[serial_test::serial]
    fn repo_root_inside_a_phase_worktree_is_the_main_checkout() {
        use darkmux_types::host_git::fixture::git;
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let main = root.join("mainrepo");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&main, &["worktree", "add", "-q", "../phase-x"]);
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(root.join("phase-x")).unwrap();
        let found = repo_root();
        std::env::set_current_dir(prev).unwrap();
        assert_eq!(found.unwrap(), main);
    }

    fn mission(id: &str, desc: &str) -> crew::types::Mission {
        crew::types::Mission {
            id: id.to_string(),
            description: desc.to_string(),
            status: crew::types::MissionStatus::Active,
            phase_ids: vec![],
            created_ts: 0,
            started_ts: None,
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        }
    }

    #[test]
    fn the_abort_echo_says_aborted_and_the_finalize_echo_says_finalized() {
        // Why: #1660, #1627.
        let mut m = mission("m-1", "d");
        m.started_ts = Some(1_000);
        m.finalized_ts = Some(1_060);

        let aborted = terminal_echo_line(&m, crew::types::MissionStatus::Aborted);
        assert!(
            aborted.contains("→ Aborted"),
            "an abort must announce the terminal it WRITES: {aborted}"
        );
        assert!(
            !aborted.contains("Finalized"),
            "and must never claim the success terminal: {aborted}"
        );

        let finalized = terminal_echo_line(&m, crew::types::MissionStatus::Finalized);
        assert!(finalized.contains("→ Finalized"), "{finalized}");
        assert!(!finalized.contains("Aborted"), "{finalized}");

        assert!(finalized.contains("duration=60s"), "{finalized}");
    }

    #[test]
    fn a_mission_that_never_started_reports_no_duration_instead_of_56_years() {
        // Why: #1660.
        let mut m = mission("m-2", "d");
        m.started_ts = None;
        m.finalized_ts = Some(1_785_000_000);

        let line = terminal_echo_line(&m, crew::types::MissionStatus::Finalized);
        assert!(line.contains("duration=n/a"), "{line}");
        assert!(
            !line.contains("duration=1785"),
            "the epoch must never be rendered as elapsed time: {line}"
        );
    }


    // Unparseable or absent reads as nothing failed, never a false alarm. Why: #799.
    fn envelope_with(failed: &str) -> String {
        format!(
            r#"{{"result":"stop","final_assistant":"done","metrics":{{}},"trajectory_path":"/x","failed_tool_invocations":{failed}}}"#
        )
    }

    #[test]
    fn parse_failed_verifiers_extracts_entries() {
        let env = envelope_with(
            r#"[{"command":"cargo test","reason":"command not found (exit 127): the verifier never ran"}]"#,
        );
        let got = parse_failed_verifiers(&env);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].command, "cargo test");
        assert!(got[0].reason.contains("exit 127"), "{:?}", got[0].reason);
    }

    #[test]
    fn parse_failed_verifiers_empty_array_is_empty() {
        assert!(parse_failed_verifiers(&envelope_with("[]")).is_empty());
    }

    #[test]
    fn parse_failed_verifiers_missing_field_is_empty() {
        let env = r#"{"result":"stop","final_assistant":"done","metrics":{}}"#;
        assert!(parse_failed_verifiers(env).is_empty());
    }

    #[test]
    fn parse_failed_verifiers_malformed_json_is_empty() {
        assert!(parse_failed_verifiers("not json at all").is_empty());
        assert!(parse_failed_verifiers("").is_empty());
    }

    #[test]
    fn parse_failed_verifiers_last_line_fallback() {
        let env = envelope_with(r#"[{"command":"pytest","reason":"toolchain failed to load"}]"#);
        let stdout = format!("some stray log line\n{env}\n");
        let got = parse_failed_verifiers(&stdout);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].command, "pytest");
    }


    // The step kinds, run outside the scheduler.


    #[serial_test::serial]
    #[test]
    fn mission_worktree_step_kind_creates_then_rejects_duplicate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main_repo = tmp.path().join("repo");
        std::fs::create_dir_all(&main_repo).unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git").current_dir(&main_repo).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);

        let wt_path = tmp.path().join("worktrees").join("s1");
        // Hand-builds a bus seeded with the context, the seam `StepRunCtx::new` names for unit tests.
        let kind = MissionWorktreeStepKind;
        let ctx = Arc::new(CoderPhaseContext {
            repo_root: main_repo.clone(),
            wt_path: wt_path.clone(),
            branch: "darkmux/s1".to_string(),
            base: "HEAD".to_string(),
            mission_id: "m1".to_string(),
            phase_id: "s1".to_string(),
            role: "coder".to_string(),
        });
        let mut bus = crew::step_kinds::ArtifactBus::new();
        bus.seed(CODER_CONTEXT_ARTIFACT, ctx as Arc<dyn std::any::Any + Send + Sync>);
        let run_ctx = crew::step_kinds::StepRunCtx::new(crate::test_run(), None, None, Arc::new(bus));
        let step = crew::types::Step {
            id: "s1-worktree-step".to_string(),
            task_id: "s1-worktree".to_string(),
            gate: None,
            kind: "mission.worktree".to_string(),
            status: NodeStatus::Planned,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let task = test_task("s1-worktree");

        let outcome = kind
            .run(&step, &task, &std::collections::BTreeMap::new(), &run_ctx)
            .unwrap();
        assert!(wt_path.is_dir(), "worktree dir must exist after a clean run");
        assert_eq!(outcome.output, wt_path.display().to_string());

        let err = kind
            .run(&step, &task, &std::collections::BTreeMap::new(), &run_ctx)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    #[allow(clippy::type_complexity)]
    fn run_verify_step(
        base: &str,
    ) -> (Result<StepOutcome>, Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>) {
        // A real linked worktree: the step refuses the main checkout itself. Why: #3457.
        let f = PlantedWorktree::new();

        let flows = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows.path()) };

        // Hand-builds a bus seeded with the slot and the context, as `register_coder_phase_kinds` seeds it.
        let slot: Arc<Mutex<Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>>> =
            Arc::new(Mutex::new(None));
        let ctx = Arc::new(CoderPhaseContext {
            repo_root: f.repo.clone(),
            wt_path: f.wt.clone(),
            branch: "darkmux/s1".to_string(),
            base: base.to_string(),
            mission_id: "m1".to_string(),
            phase_id: "s1".to_string(),
            role: "coder".to_string(),
        });
        let mut bus = crew::step_kinds::ArtifactBus::new();
        bus.seed(
            CODER_VERIFY_RESULT_ARTIFACT,
            slot.clone() as Arc<dyn std::any::Any + Send + Sync>,
        );
        bus.seed(CODER_CONTEXT_ARTIFACT, ctx as Arc<dyn std::any::Any + Send + Sync>);
        let run_ctx = crew::step_kinds::StepRunCtx::new(crate::test_run(), None, None, Arc::new(bus));
        let kind = MissionVerifyStepKind;
        let step = crew::types::Step {
            id: "s1-verify-step".to_string(),
            task_id: "s1-verify".to_string(),
            gate: None,
            kind: "mission.verify".to_string(),
            status: NodeStatus::Planned,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let task = test_task("s1-verify");
        let outcome = kind.run(&step, &task, &std::collections::BTreeMap::new(), &run_ctx);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        let taken = slot.lock().unwrap().take();
        (outcome, taken)
    }

    /// Why: #3703.
    #[test]
    #[serial_test::serial]
    fn mission_verify_step_kind_fails_when_the_diff_fails() {
        let (outcome, taken) = run_verify_step("no-such-base");
        let err = outcome.expect_err("a failed diff passed the verify step").to_string();
        assert!(err.contains("git diff no-such-base failed"), "{err}");
        match taken {
            Some(Err(msg)) => assert!(msg.contains("git diff no-such-base failed"), "{msg}"),
            other => panic!("expected Some(Err(..)), got {:?}", other.map(|r| r.map(|o| o.verdict))),
        }
    }

    /// An empty diff dispatches no reviewer, so this runs the real step with no live model.
    #[test]
    #[serial_test::serial]
    fn mission_verify_step_kind_clean_diff_needs_no_dispatch() {
        let (outcome, taken) = run_verify_step("main");
        let outcome = outcome.unwrap();
        assert_eq!(outcome.output, "clean");
        match taken {
            Some(Ok(review)) => {
                assert_eq!(review.verdict, darkmux_flow::payload::ReviewVerdict::Clean);
                assert_eq!(review.total_findings, 0);
            }
            Some(Err(e)) => panic!("expected Ok(clean review), got Err({e})"),
            None => panic!("expected Some(Ok(clean review)), got None"),
        }
    }


    /// Why: #1546.
    #[test]
    #[serial_test::serial]
    fn coder_brief_with_injected_context_matches_the_retired_prelude_computation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let flows_dir = tmp.path().join("flows");
        std::fs::create_dir_all(&flows_dir).unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path().join("crew"));
            std::env::set_var("DARKMUX_FLOWS_DIR", &flows_dir);
        }

        // A real worktree: composition runs after the worktree step, and the staleness check reads it.
        let wt_path = tmp.path().join("worktree");
        std::fs::create_dir_all(&wt_path).unwrap();
        std::fs::write(wt_path.join("widget.rs"), b"fn widget() {}\n").unwrap();
        let fresh_hash = blake3::hash(b"fn widget() {}\n").to_hex().to_string();

        let mission_id = "m-brief-1546";
        let phase_id = "s1";
        let session_id = darkmux_types::session_id::SessionId::phase(
            darkmux_types::session_id::RunId::mission(mission_id).unwrap(),
            phase_id,
        )
        .wire();

        std::fs::write(
            flows_dir.join("2026-07-26.jsonl"),
            format!(
                concat!(
                    r#"{{"ts":"2026-07-26T10:00:00Z","action":"operator.note","source":"adjudication","session_id":"{sid}","handle":"Do not rename the widget config field."}}"#, "\n",
                    r#"{{"ts":"2026-07-26T10:05:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"{sid}","payload":{{"kind":"cycle","severity":"warn","detail":"`edit` called 3×","area":{{"files":["widget.rs"],"code_hash":"{hash}"}}}}}}"#, "\n",
                ),
                sid = session_id,
                hash = fresh_hash,
            ),
        )
        .unwrap();

        {
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path().unwrap()).unwrap();
            crew::lessons::add(&conn, "American English", "house style across all work", None, None)
                .unwrap();
        }

        let mut m = mission(mission_id, "improve the widget pipeline");
        m.phase_ids = vec![phase_id.to_string()];
        m.source_input = Some("Operator: make the widget faster.".to_string());
        crew::lifecycle::save_mission(&m).unwrap();
        let p = phase(phase_id, mission_id, PhaseStatus::Running);
        crew::lifecycle::save_phase(&p).unwrap();

        let budget = injected_budget_chars(Some(32_768));

        let mission_session_ids = crew::corrections::PhaseSessions::new(mission_id, m.phase_ids.iter().cloned());
        let intent = intent_files(&p.description);
        let corrections = mission_adjudication_notes(&mission_session_ids);
        let cautions = mission_cautions(&mission_session_ids, &intent, &wt_path);
        let authored = engagement_lessons(&intent);
        let (prior_corrections, detected_cautions, lessons) =
            allocate_injected_context(corrections, cautions, authored, budget);
        let expected = coder_brief(&p, &m, &lessons, &prior_corrections, &detected_cautions);

        let actual = coder_brief_with_injected_context(mission_id, phase_id, &wt_path, budget).unwrap();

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

        assert!(!expected.is_empty(), "the fixture must produce a real brief, or this test proves nothing");
        assert!(expected.contains("<lessons>"), "fixture lesson must land: {expected:?}");
        assert!(
            expected.contains("<prior-adjudication-corrections>"),
            "fixture correction must land: {expected:?}"
        );
        assert!(expected.contains("<detected-cautions>"), "fixture caution must land: {expected:?}");
        assert_eq!(
            actual, expected,
            "the run-time step's composed brief must be byte-identical to the retired \
             pre-#1546 call site's own inline computation for the same inputs: that \
             equality IS this packet's faithfulness claim"
        );
    }

    #[test]
    #[serial_test::serial]
    fn coder_brief_with_injected_context_with_no_sources_is_the_bare_brief() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path().join("crew"));
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path().join("flows"));
        }

        let mission_id = "m-brief-1546-bare";
        let phase_id = "s1";
        let mut m = mission(mission_id, "improve the widget pipeline");
        m.phase_ids = vec![phase_id.to_string()];
        crew::lifecycle::save_mission(&m).unwrap();
        let p = phase(phase_id, mission_id, PhaseStatus::Running);
        crew::lifecycle::save_phase(&p).unwrap();

        // No worktree at all: a missing file reads as unknown freshness, never an error.
        let wt_path = tmp.path().join("nonexistent-worktree");

        let actual =
            coder_brief_with_injected_context(mission_id, phase_id, &wt_path, injected_budget_chars(Some(32_768)))
                .unwrap();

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

        assert_eq!(actual, coder_brief(&p, &m, &[], &[], &[]), "no sources → the bare description: {actual:?}");
    }

    /// Uses a temp profiles file, never the real one. Why: #2394.
    #[test]
    fn resolve_local_seat_classifies_local_vs_remote_vs_unresolvable() {
        let tmp = tempfile::TempDir::new().unwrap();
        let profiles_path = tmp.path().join("profiles.json");
        std::fs::write(
            &profiles_path,
            r#"{
                "profiles": {
                    "test": {
                        "models": [
                            {"id": "local-model", "n_ctx": 32000},
                            {"id": "remote-model", "n_ctx": 32000, "endpoint": "hosted"}
                        ],
                        "default_model": "local-model"
                    }
                },
                "endpoints": {"hosted": {"url": "https://example.com/v1"}},
                "default_profile": "test"
            }"#,
        )
        .unwrap();
        let path_str = profiles_path.to_str().unwrap();

        let SeatClaim::LocalModel(placement) = resolve_local_seat("coder", None, Some(path_str), "test-seat")
        else {
            panic!("a local default model must claim LocalModel");
        };
        assert_eq!(placement.model_key, "local-model");
        assert_eq!(placement.min_ctx, 32000);
        assert_eq!(placement.seat, "test-seat");
        assert!(placement.identifier.starts_with("darkmux:"), "{}", placement.identifier);

        // The correct silent case: it was never going to touch local residency.
        std::fs::write(
            &profiles_path,
            r#"{
                "profiles": {
                    "test": {
                        "models": [
                            {"id": "remote-model", "n_ctx": 32000, "endpoint": "hosted"}
                        ],
                        "default_model": "remote-model"
                    }
                },
                "endpoints": {"hosted": {"url": "https://example.com/v1"}},
                "default_profile": "test"
            }"#,
        )
        .unwrap();
        assert!(
            matches!(
                resolve_local_seat("coder", None, Some(path_str), "test-seat"),
                SeatClaim::UnmanagedEndpoint(_)
            ),
            "an unmanaged-endpoint model must classify UnmanagedEndpoint, not a Placement"
        );

        // Its own claim, so the scheduler can say so out loud. Why: #2394.
        let claim = resolve_local_seat("no-such-role-xyz", None, Some(path_str), "seat");
        let SeatClaim::LocalModelUnresolved { reason } = claim else {
            panic!("an unresolvable role must claim LocalModelUnresolved, got {:?}", claim.class());
        };
        assert!(reason.contains("no-such-role-xyz"), "the reason names the role: {reason}");
    }


    /// Every user must be `#[serial]`: global env mutation.
    struct CrewEnvGuard {
        _crew: tempfile::TempDir,
        _flows: tempfile::TempDir,
        prev_crew: Option<String>,
        prev_flows: Option<String>,
    }
    impl CrewEnvGuard {
        fn new() -> Self {
            let crew = tempfile::TempDir::new().unwrap();
            let flows = tempfile::TempDir::new().unwrap();
            let prev_crew = std::env::var("DARKMUX_HOME").ok();
            let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe {
                std::env::set_var("DARKMUX_HOME", crew.path());
                std::env::set_var("DARKMUX_FLOWS_DIR", flows.path());
            }
            Self { _crew: crew, _flows: flows, prev_crew, prev_flows }
        }
    }
    impl Drop for CrewEnvGuard {
        fn drop(&mut self) {
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe {
                match &self.prev_crew {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
                match &self.prev_flows {
                    Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                    None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
                }
            }
        }
    }

    fn seed_finalize_mission(mid: &str, phases: &[(&str, PhaseStatus)]) {
        let mut m = mission(mid, "finalize test");
        m.phase_ids = phases.iter().map(|(id, _)| id.to_string()).collect();
        crew::lifecycle::save_mission(&m).unwrap();
        for (id, status) in phases {
            let mut p = phase(id, mid, *status);
            match status {
                PhaseStatus::Complete => p.completed_ts = Some(1),
                PhaseStatus::Abandoned => p.abandoned_ts = Some(1),
                _ => {}
            }
            crew::lifecycle::save_phase(&p).unwrap();
        }
    }

    fn mission_status_now(mid: &str) -> crew::types::MissionStatus {
        crew::loader::load_missions()
            .unwrap()
            .into_iter()
            .find(|m| m.id == mid)
            .expect("mission on disk")
            .status
    }

    #[test]
    #[serial_test::serial]
    fn finalize_closes_mission_when_every_phase_is_terminal() {
        let _g = CrewEnvGuard::new();
        let mid = "fin-all-complete";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Complete)]);
        finalize_mission_if_complete(mid);
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
        let env = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        assert_eq!(env.status, crew::envelope::MissionOutcomeStatus::Clean);
    }

    #[test]
    #[serial_test::serial]
    fn finalize_abandoned_phase_closes_mission_degraded() {
        let _g = CrewEnvGuard::new();
        let mid = "fin-abandoned";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Abandoned)]);
        finalize_mission_if_complete(mid);
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
        let env = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        assert_eq!(env.status, crew::envelope::MissionOutcomeStatus::Degraded);
    }

    /// Why: #4039.
    #[test]
    #[serial_test::serial]
    fn a_dead_launchs_mission_reads_aborted_only_when_a_phase_abort_alone_ended_it() {
        use crate::crew::envelope::MissionOutcomeStatus::{Degraded, Error};
        use NodeStatus::{Abandoned, Complete};
        let _g = CrewEnvGuard::new();
        let stop = crate::crew::step_stop::PHASE_ABORT;
        let gone = PhaseStatus::Abandoned;
        let ended = |mid: &str, phases: &[(&str, PhaseStatus)], steps: &[(&str, NodeStatus, Option<&str>)]| {
            seed_finalize_mission(mid, phases);
            for (i, (phase, status, by)) in steps.iter().enumerate() {
                let step = serde_json::json!({ "id": format!("s{i}"), "task_id": "t", "kind": "procedural.shell", "status": status.as_str(), "stop_reason": by });
                crew::lifecycle::save_step(mid, phase, &serde_json::from_value(step).unwrap()).unwrap();
            }
            finalize_mission_if_complete(mid);
            let envelope = crew::lifecycle::load_envelope(mid).unwrap().unwrap();
            (envelope.status, envelope.stop_reason)
        };
        let (cut, aborted) = (("a1", Abandoned, Some(stop)), (Error, Some(stop.to_string())));
        assert_eq!(ended("m-cut", &[("a1", gone)], &[("a1", Complete, None), cut]), aborted);
        assert_eq!(ended("m-went-on", &[("b1", gone), ("b2", PhaseStatus::Complete)], &[("b1", Abandoned, Some(stop))]), (Degraded, None));
        assert_eq!(ended("m-failed", &[("c1", gone), ("c2", gone)], &[("c1", NodeStatus::Error, None), ("c2", Abandoned, Some(stop))]), (Degraded, None));
        assert_eq!(ended("m-unnamed", &[("d1", gone)], &[("d1", Abandoned, None)]), (Degraded, None));
    }

    #[test]
    #[serial_test::serial]
    fn finalize_leaves_mission_active_when_a_phase_is_still_open() {
        let _g = CrewEnvGuard::new();
        let mid = "fin-partial";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Complete), ("p2", PhaseStatus::Planned)]);
        finalize_mission_if_complete(mid);
        assert_eq!(
            mission_status_now(mid),
            crew::types::MissionStatus::Active,
            "an open phase keeps the mission Active"
        );
        assert!(
            crew::lifecycle::load_envelope(mid).unwrap().is_none(),
            "no finalize envelope while a phase is still open"
        );
    }

    #[test]
    #[serial_test::serial]
    fn resolve_run_workdir_reads_task_workdir_then_falls_back() {
        let _g = CrewEnvGuard::new();
        let mid = "wd-align";
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(std::path::PathBuf::from("/custom/launch/wt"));
        crew::lifecycle::save_task(mid, &t).unwrap();

        let root = std::path::Path::new("/repo");
        assert_eq!(
            resolve_run_workdir(mid, "p1", root).unwrap(),
            std::path::PathBuf::from("/custom/launch/wt"),
            "reads the persisted launch workdir"
        );
        assert_eq!(
            resolve_run_workdir(mid, "p2", root).unwrap(),
            darkmux_types::workdir::absolute_in(root, &worktree_path(root, "p2")),
            "falls back to the derived worktree path"
        );
    }

    // Run from a non-git cwd, so the teardown takes `root = None`: no git side effects on the real repo.

    struct NonGitCwdGuard {
        _dir: tempfile::TempDir,
        prev: std::path::PathBuf,
    }
    impl NonGitCwdGuard {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let prev = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();
            // A temp dir inside a git repo would let these tests touch the real repo.
            assert!(repo_root().is_err(), "temp cwd must not be inside a git repo");
            Self { _dir: dir, prev }
        }
    }
    impl Drop for NonGitCwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.prev);
        }
    }

    fn phase_status_now(pid: &str) -> PhaseStatus {
        crew::loader::load_phases()
            .unwrap()
            .into_iter()
            .find(|p| p.id == pid)
            .expect("phase on disk")
            .status
    }

    fn every_phase_terminal(mid: &str) -> bool {
        crew::loader::load_phases()
            .unwrap()
            .into_iter()
            .filter(|p| p.mission_id == mid)
            .all(|p| matches!(p.status, PhaseStatus::Complete | PhaseStatus::Abandoned))
    }

    #[test]
    #[serial_test::serial]
    fn finalize_drives_planned_and_running_phases_to_complete_then_closes() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let mid = "fin-planned-running";
        seed_finalize_mission(
            mid,
            &[("p1", PhaseStatus::Planned), ("p2", PhaseStatus::Running)],
        );

        assert_eq!(finalize(mid, None).unwrap(), 0);

        // A bare `phase_complete` would bail from Planned. Why: #1463.
        assert_eq!(phase_status_now("p1"), PhaseStatus::Complete, "Planned → Complete via the two-step");
        assert_eq!(phase_status_now("p2"), PhaseStatus::Complete, "Running → Complete");
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
    }

    #[test]
    #[serial_test::serial]
    fn abort_drives_planned_and_running_phases_to_abandoned_then_closes() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let mid = "abort-planned-running";
        seed_finalize_mission(
            mid,
            &[("p1", PhaseStatus::Planned), ("p2", PhaseStatus::Running)],
        );

        assert_eq!(abort(mid, None).unwrap(), 0);

        assert_eq!(phase_status_now("p1"), PhaseStatus::Abandoned, "Planned → Abandoned");
        assert_eq!(phase_status_now("p2"), PhaseStatus::Abandoned, "Running → Abandoned");
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Aborted);  // (#1627) abort writes its OWN terminal
    }

    #[test]
    #[serial_test::serial]
    fn finalize_and_abort_leave_already_terminal_phases_untouched() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();

        let fin = "fin-terminal-untouched";
        seed_finalize_mission(
            fin,
            &[("f1", PhaseStatus::Complete), ("f2", PhaseStatus::Abandoned)],
        );
        assert_eq!(finalize(fin, None).unwrap(), 0);
        assert_eq!(phase_status_now("f1"), PhaseStatus::Complete, "Complete stays Complete");
        assert_eq!(phase_status_now("f2"), PhaseStatus::Abandoned, "Abandoned is left as-is, never flipped to Complete");
        assert_eq!(mission_status_now(fin), crew::types::MissionStatus::Finalized);

        let ab = "abort-terminal-untouched";
        seed_finalize_mission(
            ab,
            &[("a1", PhaseStatus::Complete), ("a2", PhaseStatus::Abandoned)],
        );
        assert_eq!(abort(ab, None).unwrap(), 0);
        assert_eq!(phase_status_now("a1"), PhaseStatus::Complete, "Complete is left as-is, never flipped to Abandoned");
        assert_eq!(phase_status_now("a2"), PhaseStatus::Abandoned, "Abandoned stays Abandoned");
        assert_eq!(mission_status_now(ab), crew::types::MissionStatus::Aborted);  // (#1627) abort writes its OWN terminal
    }

    #[test]
    #[serial_test::serial]
    fn terminate_mission_degrades_gracefully_without_a_git_repo() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let mid = "fin-no-git";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Planned)]);

        assert_eq!(finalize(mid, None).unwrap(), 0, "no panic without a git repo");
        assert_eq!(phase_status_now("p1"), PhaseStatus::Complete);
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
    }

    /// Why: #3951.
    #[test]
    #[serial_test::serial]
    fn a_finalize_cues_the_debrief_and_an_abort_does_not() {
        let cued = |end: fn(&str, Option<&str>) -> Result<i32>| {
            let g = CrewEnvGuard::new();
            let _cwd = NonGitCwdGuard::new();
            seed_finalize_mission("m", &[("p1", PhaseStatus::Planned)]);
            assert_eq!(end("m", None).unwrap(), 0);
            let days = std::fs::read_dir(g._flows.path()).unwrap().map(|e| e.unwrap().path());
            let records: String = days.filter(|p| p.extension().is_some_and(|x| x == "jsonl")).map(|p| std::fs::read_to_string(p).unwrap()).collect();
            assert!(records.contains(r#""action":"mission."#), "the end was recorded: {records}");
            records.contains(r#""action":"mission.debrief.prompt""#)
        };
        assert!(cued(finalize));
        assert!(!cued(abort));
    }

    #[test]
    #[serial_test::serial]
    fn terminating_a_mission_that_does_not_exist_is_refused_by_name() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let err = finalize("no-such-mission", None).unwrap_err().to_string();
        assert_eq!(err, "mission `no-such-mission` not found");
        let err = abort("no-such-mission", None).unwrap_err().to_string();
        assert_eq!(err, "mission `no-such-mission` not found");
    }

    /// Why: #3951.
    #[test]
    #[serial_test::serial]
    fn finalizing_an_invalid_mission_id_is_refused_before_any_state_is_read() {
        let _g = CrewEnvGuard::new();
        let err = finalize("Not/An-Id", None).unwrap_err().to_string();
        assert!(err.starts_with("mission_id contains invalid char 'N'"), "{err}");
    }

    #[test]
    fn a_missions_phases_are_its_own_in_phase_id_order_with_strays_last() {
        let mut m = mission("m1", "order");
        m.phase_ids = vec!["b".to_string(), "a".to_string()];
        let phases = vec![
            phase("a", "m1", PhaseStatus::Planned),
            phase("z", "m1", PhaseStatus::Planned),
            phase("other", "m2", PhaseStatus::Planned),
            phase("b", "m1", PhaseStatus::Running),
        ];
        let ids: Vec<String> = phases_in_mission_order(&m, phases).into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["b", "a", "z"]);
    }

    /// The launch reads an abandoned phase alone as an abort of that phase, and goes on. Why: #1627, #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_is_on_the_mission_before_its_phases_end_and_a_finalize_only_after() {
        use crew::types::MissionStatus::{Aborted, Active, Finalized};
        for (kind, at_begin, ended) in [(MissionTerminal::Abort, Aborted, Aborted), (MissionTerminal::Finalize, Active, Finalized)] {
            let _g = CrewEnvGuard::new();
            let _cwd = NonGitCwdGuard::new();
            seed_finalize_mission("m-order", &[("m-order-p1", PhaseStatus::Running)]);
            let ending = Ending::begin("m-order", kind);
            assert_eq!(load_mission_record("m-order").unwrap().status, at_begin);
            assert_eq!(load_phase_record("m-order", "m-order-p1").unwrap().status, PhaseStatus::Running);
            ending.close("m-order", None);
            assert_eq!(load_mission_record("m-order").unwrap().status, ended);
        }
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_lets_its_launch_end_its_own_phases_first() {
        let _g = CrewEnvGuard::new();
        seed_finalize_mission("m", &[("p1", PhaseStatus::Running)]);
        let _begun = crew::lifecycle::mission_abort_begin("m").unwrap();
        let mission = load_mission_record("m").unwrap();
        let lock = crew::lifecycle::hold_launch_lock("m").unwrap().unwrap();
        let ended_early = std::thread::scope(|s| {
            let launch = s.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let status = load_phase_record("m", "p1").unwrap().status;
                drop(lock);
                status != PhaseStatus::Running
            });
            let stop_wait = std::time::Duration::from_secs(20);
            let teardown = Teardown { root: None, mission: &mission, conv: None, kind: MissionTerminal::Abort, recorded_abort: true, stop_wait };
            teardown.run(&[phase("p1", "m", PhaseStatus::Running)], || {});
            launch.join().unwrap()
        });
        assert!(!ended_early, "the launch still ran, and its phase was ended under it");
        assert_eq!(load_phase_record("m", "p1").unwrap().status, PhaseStatus::Abandoned, "ended once the launch had gone");
    }

    /// The launch had written the mission and not yet its phases. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_waits_for_a_launch_that_has_no_phase_on_disk_yet() {
        use crew::lifecycle::{launch_state, LaunchState};
        let _g = CrewEnvGuard::new();
        seed_finalize_mission("m", &[]);
        let _begun = crew::lifecycle::mission_abort_begin("m").unwrap();
        let mission = load_mission_record("m").unwrap();
        let lock = crew::lifecycle::hold_launch_lock("m").unwrap().unwrap();
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                drop(lock);
            });
            let stop_wait = std::time::Duration::from_secs(20);
            let teardown = Teardown { root: None, mission: &mission, conv: None, kind: MissionTerminal::Abort, recorded_abort: true, stop_wait };
            teardown.run(&[], || assert_eq!(launch_state("m"), LaunchState::Ended, "closed while the launch still wrote it"));
        });
    }

    /// Why: #3763, #4045.
    #[test]
    #[serial_test::serial]
    fn an_abort_accepts_an_abandoned_phase_only_when_an_abort_ended_it() {
        use MissionTerminal::{Abort, Finalize};
        let _g = CrewEnvGuard::new();
        seed_finalize_mission("m", &[("p1", PhaseStatus::Running)]);
        let mission = load_mission_record("m").unwrap();
        let open = phase("p1", "m", PhaseStatus::Running);
        let ended_as = |status, kind, recorded_abort| {
            crew::lifecycle::save_phase(&phase("p1", "m", status)).unwrap();
            let teardown = Teardown { root: None, mission: &mission, conv: None, kind, recorded_abort, stop_wait: std::time::Duration::ZERO };
            teardown.flip_phase(&open).is_ok()
        };
        assert!(!ended_as(PhaseStatus::Abandoned, Abort, false), "the mission goes on, so the phase failed by itself");

        let step: crew::types::Step =
            serde_json::from_value(serde_json::json!({ "id": "s1", "task_id": "t1", "kind": "procedural.shell", "status": "planned" })).unwrap();
        crew::lifecycle::save_step("m", "p1", &step).unwrap();
        assert!(ended_as(PhaseStatus::Running, Abort, false));
        let ended = crew::lifecycle::load_step("m", "p1", "s1").unwrap();
        assert_eq!(ended.stop_reason.as_deref(), Some("darkmux mission abort --phase"), "with no launch left to name it");

        assert!(ended_as(PhaseStatus::Abandoned, Abort, true), "this command's own abort was recorded while it was open");
        assert!(!ended_as(PhaseStatus::Complete, Abort, true));
        assert!(!ended_as(PhaseStatus::Abandoned, Finalize, false));

        for (stop, accepted) in [("SIGINT", false), ("darkmux mission abort --phase", false), ("darkmux mission abort", true)] {
            let mut envelope = crew::envelope::MissionEnvelope::new("m", crew::envelope::MissionOutcomeStatus::Error, &[]);
            envelope.stop_reason = Some(stop.to_string());
            crew::lifecycle::save_envelope("m", &envelope).unwrap();
            assert_eq!(ended_as(PhaseStatus::Abandoned, Abort, false), accepted, "its launch was stopped by {stop}");
            assert!(!ended_as(PhaseStatus::Complete, Abort, false) && !ended_as(PhaseStatus::Abandoned, Finalize, false));
        }
    }

    #[test]
    #[serial_test::serial]
    fn finalize_leaves_no_phase_non_terminal_impossibility_pin() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let mid = "fin-impossibility";
        seed_finalize_mission(
            mid,
            &[
                ("p1", PhaseStatus::Complete),
                ("p2", PhaseStatus::Planned),
                ("p3", PhaseStatus::Running),
            ],
        );

        assert_eq!(finalize(mid, None).unwrap(), 0);
        assert!(every_phase_terminal(mid), "finalize must leave EVERY phase terminal");
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
    }

    /// Why: #1507.
    #[test]
    #[serial_test::serial]
    fn finalize_reconciles_a_planned_phase_inside_an_already_terminal_mission() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let mid = "fin-already-terminal-planned";
        let mut m = mission(mid, "already terminal, stray planned phase");
        m.phase_ids = vec!["p1".to_string()];
        m.status = crew::types::MissionStatus::Finalized; // already terminal on disk
        crew::lifecycle::save_mission(&m).unwrap();
        crew::lifecycle::save_phase(&phase("p1", mid, PhaseStatus::Planned)).unwrap();

        assert_eq!(finalize(mid, None).unwrap(), 0);
        assert_eq!(
            phase_status_now("p1"),
            PhaseStatus::Complete,
            "the reconcile door must close a Planned phase even though the mission is already terminal"
        );
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
    }

    #[test]
    #[serial_test::serial]
    fn abort_leaves_no_phase_non_terminal_impossibility_pin() {
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let mid = "abort-impossibility";
        seed_finalize_mission(
            mid,
            &[
                ("p1", PhaseStatus::Complete),
                ("p2", PhaseStatus::Planned),
                ("p3", PhaseStatus::Running),
            ],
        );

        assert_eq!(abort(mid, None).unwrap(), 0);
        assert!(every_phase_terminal(mid), "abort must leave EVERY phase terminal");
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Aborted);  // (#1627) abort writes its OWN terminal
    }


    use darkmux_types::host_git::fixture::{PlantedWorktree, TreeChange};

    /// Why: #3457.
    #[test]
    fn unsaved_work_check_runs_nothing_a_run_planted() {
        let f = PlantedWorktree::new();
        f.plant(TreeChange::Content);
        let git = worktree_host_git(&f.repo, &f.wt).expect("the main repo holds the worktree's git dir");
        assert_eq!(git, darkmux_types::host_git::HostGit::run_written(&f.admin, &f.wt));
        assert_eq!(what_it_holds(&git, Some("phase"), false), ["2 uncommitted files"], "a.txt changed, .gitattributes is new");
        assert!(!f.fsmonitor_ran(), "the planted fsmonitor ran on the host");
        assert!(!f.clean_ran(), "the planted clean filter ran on the host");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn verify_step_reviews_the_worktree_without_reading_what_a_run_planted() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        f.plant_with(TreeChange::TouchOnly, darkmux_types::host_git::fixture::AttrPlace::InfoAttributes);
        let slot: Arc<Mutex<Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>>> =
            Arc::new(Mutex::new(None));
        let ctx = Arc::new(CoderPhaseContext {
            repo_root: f.repo.clone(),
            wt_path: f.wt.clone(),
            branch: "phase".to_string(),
            base: "main".to_string(),
            mission_id: "m1".to_string(),
            phase_id: "s1".to_string(),
            role: "coder".to_string(),
        });
        let mut bus = crew::step_kinds::ArtifactBus::new();
        bus.seed(CODER_VERIFY_RESULT_ARTIFACT, slot.clone() as Arc<dyn std::any::Any + Send + Sync>);
        bus.seed(CODER_CONTEXT_ARTIFACT, ctx as Arc<dyn std::any::Any + Send + Sync>);
        let run_ctx = crew::step_kinds::StepRunCtx::new(crate::test_run(), None, None, Arc::new(bus));
        let step = crew::types::Step {
            id: "s1-verify-step".to_string(),
            task_id: "s1-verify".to_string(),
            gate: None,
            kind: "mission.verify".to_string(),
            status: NodeStatus::Planned,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let outcome = MissionVerifyStepKind.run(&step, &test_task("s1-verify"), &std::collections::BTreeMap::new(), &run_ctx);
        assert_eq!(outcome.unwrap().output, "clean");
        let review = slot.lock().unwrap().take().expect("a result").expect("the review ran");
        assert_eq!(review.branch, "phase", "the branch came from the planted HEAD");
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn finalize_checks_unsaved_work_without_running_what_a_run_planted() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let mid = "planted-finalize";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Running)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.branch = Some("phase".to_string());
        crew::lifecycle::save_task(mid, &t).unwrap();
        f.plant(TreeChange::Content);

        let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == mid).unwrap();
        let p = phase("p1", mid, PhaseStatus::Running);
        tear_down_now(&f.repo, &m, &p, None, MissionTerminal::Finalize);

        assert!(f.wt.join("a.txt").exists(), "unsaved work must be spared");
        assert!(f.branch_exists("phase") && f.branch_exists("keep-me"));
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    fn tear_down_now(
        repo: &Path,
        mission: &crew::types::Mission,
        phase: &crew::types::Phase,
        conv: Option<&crate::conventions::Conventions>,
        kind: MissionTerminal,
    ) {
        let stop_wait = std::time::Duration::ZERO;
        Teardown { root: Some(repo), mission, conv, kind, recorded_abort: false, stop_wait }.run(std::slice::from_ref(phase), || {});
    }

    /// `#[serial]` only: the cwd is process-wide.
    struct CwdGuard {
        prev: std::path::PathBuf,
    }
    impl CwdGuard {
        fn enter(dir: &Path) -> Self {
            let prev = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            Self { prev }
        }
    }
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.prev);
        }
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn finalize_from_inside_a_planted_worktree_refuses_it_as_the_main_repo() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let mid = "planted-cwd";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Running)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.branch = Some("phase".to_string());
        crew::lifecycle::save_task(mid, &t).unwrap();
        f.plant(TreeChange::Content);

        assert!(teardown_target(mid, "p1", Some(&f.wt)).is_none(), "the cwd's planted repo is refused as the root");
        {
            let _cwd = CwdGuard::enter(&f.wt);
            assert_eq!(finalize(mid, None).unwrap(), 0);
        }
        assert!(!f.anything_ran(), "a planted command ran on the host");
        assert!(f.branch_exists("keep-me") && f.branch_exists("phase"));
        assert!(f.wt.join("a.txt").exists(), "nothing is torn down through a refused root");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn a_worktree_is_never_its_own_main_repo() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        f.plant(TreeChange::Content);
        for root in [f.wt.clone(), f.wt.join("sub")] {
            let err = worktree_admin_dir(&root, &f.wt).unwrap_err().to_string();
            assert!(err.contains("not the main repository"), "refused as the main repo, not by luck: {err}");
        }
        assert!(!f.anything_ran(), "a planted command ran on the host");
        let under_base = darkmux_types::workdir::worktrees_base_dir().join("repo").join("p0");
        std::fs::create_dir_all(&under_base).unwrap();
        let err = refuse_as_main_repo(&under_base, &f.wt).unwrap_err();
        assert!(err.to_string().contains("worktrees dir"), "{err}");
        assert!(refuse_as_main_repo(&f.repo, &f.wt).is_ok());
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn launch_from_inside_a_coder_worktree_refuses_it_as_the_main_repo() {
        let _g = CrewEnvGuard::new();
        let old_wt = darkmux_types::workdir::worktrees_base_dir().join("repo").join("p0");
        std::fs::create_dir_all(&old_wt).unwrap();
        darkmux_types::host_git::fixture::git(&old_wt, &["init", "-q"]);
        let _cwd = CwdGuard::enter(&old_wt);
        let err = launch_repo_root(&old_wt.parent().unwrap().join("p1")).unwrap_err();
        assert!(err.to_string().contains("worktrees dir"), "{err}");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn abort_from_inside_a_planted_worktree_uses_the_recorded_main_repo() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let mid = "planted-cwd-recorded";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Running)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.branch = Some("phase".to_string());
        t.repo_root = Some(f.repo.clone());
        crew::lifecycle::save_task(mid, &t).unwrap();
        f.plant(TreeChange::Content);

        {
            let _cwd = CwdGuard::enter(&f.wt);
            assert_eq!(abort(mid, None).unwrap(), 0);
        }
        assert!(!f.anything_ran(), "a planted command ran on the host");
        assert!(f.branch_exists("keep-me"), "the planted HEAD chose the branch abort deleted");
        assert!(!f.branch_exists("phase"), "the recorded branch is deleted");
        assert!(!f.wt.exists(), "the worktree is torn down");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn abort_deletes_the_recorded_branch_not_the_one_a_planted_head_names() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let mid = "planted-head";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Running)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.branch = Some("phase".to_string());
        crew::lifecycle::save_task(mid, &t).unwrap();
        f.plant(TreeChange::Content);

        let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == mid).unwrap();
        let p = phase("p1", mid, PhaseStatus::Running);
        tear_down_now(&f.repo, &m, &p, None, MissionTerminal::Abort);

        assert!(f.branch_exists("keep-me"), "the planted HEAD chose the branch abort deleted");
        assert!(!f.branch_exists("phase"), "the recorded branch is the one to delete");
        assert!(!f.wt.exists(), "the worktree is torn down");
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn abort_of_an_unrecorded_branch_never_deletes_the_name_conventions_derive() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        darkmux_types::host_git::fixture::git(&f.repo, &["branch", "feat/ABC-1"]);
        let mid = "unrecorded-conv";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Running)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.repo_root = Some(f.repo.clone());
        crew::lifecycle::save_task(mid, &t).unwrap();

        let mut m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == mid).unwrap();
        m.ticket = Some("ABC-1".to_string());
        let conv: crate::conventions::Conventions = serde_json::from_str(r#"{"branch_template":"feat/{ticket}"}"#).unwrap();
        let p = phase("p1", mid, PhaseStatus::Running);
        tear_down_now(&f.repo, &m, &p, Some(&conv), MissionTerminal::Abort);

        assert!(f.branch_exists("feat/ABC-1"), "an unrelated branch matching the template was deleted");
        assert!(!f.branch_exists("phase"), "the worktree's own branch is left behind");
        assert!(!f.wt.exists(), "the worktree is torn down");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn abort_of_an_unrecorded_branch_deletes_the_branch_the_worktree_has_checked_out() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let mid = "unrecorded-default";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Running)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.repo_root = Some(f.repo.clone());
        crew::lifecycle::save_task(mid, &t).unwrap();
        f.plant(TreeChange::Content);

        let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == mid).unwrap();
        let p = phase("p1", mid, PhaseStatus::Running);
        tear_down_now(&f.repo, &m, &p, None, MissionTerminal::Abort);

        assert!(!f.branch_exists("phase"), "the worktree's own branch is left behind");
        assert!(f.branch_exists("keep-me"), "the planted HEAD chose the branch abort deleted");
        assert!(!f.wt.exists(), "the worktree is torn down");
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn abort_deletes_no_branch_it_cannot_confirm() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        darkmux_types::host_git::fixture::git(&f.wt, &["checkout", "-q", "--detach"]);
        let mid = "unrecorded-detached";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Running)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.repo_root = Some(f.repo.clone());
        crew::lifecycle::save_task(mid, &t).unwrap();
        let derived = branch_name("p1");
        darkmux_types::host_git::fixture::git(&f.repo, &["branch", &derived]);

        let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == mid).unwrap();
        let p = phase("p1", mid, PhaseStatus::Running);
        tear_down_now(&f.repo, &m, &p, None, MissionTerminal::Abort);

        assert!(f.branch_exists(&derived), "a derived name was force-deleted");
        assert!(f.branch_exists("phase") && f.branch_exists("keep-me"));
        assert!(!f.wt.exists(), "the worktree is still torn down");
    }

    /// A mission `m` whose phase `p1` records `f`'s worktree and branch, with its worktree step if given.
    fn seed_worktree_phase(f: &PlantedWorktree, phase_status: PhaseStatus, step: Option<(crew::types::NodeStatus, u64)>) {
        seed_finalize_mission("m", &[("p1", phase_status)]);
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(f.wt.clone());
        t.repo_root = Some(f.repo.clone());
        t.branch = Some("phase".to_string());
        t.step_ids = step.iter().map(|_| "p1-worktree-step".to_string()).collect();
        crew::lifecycle::save_task("m", &t).unwrap();
        if let Some((status, completed)) = step {
            let step = crew::types::Step {
                id: "p1-worktree-step".to_string(),
                task_id: t.id.clone(),
                kind: "mission.worktree".to_string(),
                gate: None,
                status,
                config: serde_json::Value::Null,
                started_ts: Some(LONG_AGO),
                completed_ts: Some(completed),
                output: None,
                stop_reason: None,
            };
            crew::lifecycle::save_step("m", "p1", &step).unwrap();
        }
    }

    const FAR_FUTURE: u64 = 32_503_680_000;
    const LONG_AGO: u64 = 1;

    /// Whether `abort m --phase p1` left the worktree and its branch, which stand or fall together.
    fn abort_leaves(phase_status: PhaseStatus, step: Option<(crew::types::NodeStatus, u64)>) -> bool {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let _cwd = CwdGuard::enter(&f.repo);
        seed_worktree_phase(&f, phase_status, step);
        assert_eq!(abort("m", Some("p1")).unwrap(), 0);
        assert_eq!(f.wt.exists(), f.branch_exists("phase"));
        f.wt.exists()
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn abort_phase_never_removes_a_worktree_its_run_did_not_make() {
        use crew::types::NodeStatus::{Complete, Error};
        for phase in [PhaseStatus::Abandoned, PhaseStatus::Running] {
            assert!(abort_leaves(phase, Some((Error, FAR_FUTURE))), "{phase:?}: the step failed");
        }
        assert!(abort_leaves(PhaseStatus::Abandoned, None), "no step recorded");
        for phase in [PhaseStatus::Abandoned, PhaseStatus::Running] {
            assert!(abort_leaves(phase, Some((Complete, LONG_AGO))), "{phase:?}: a later run made the one there now");
        }
    }

    /// The error of a failed coder run tells the operator to clean up with this command. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn abort_phase_still_cleans_up_what_a_failed_run_made() {
        use crew::types::NodeStatus::Complete;
        for phase in [PhaseStatus::Complete, PhaseStatus::Abandoned, PhaseStatus::Running] {
            assert!(!abort_leaves(phase, Some((Complete, FAR_FUTURE))), "{phase:?}");
        }
        assert!(!abort_leaves(PhaseStatus::Running, None), "a phase from before steps were recorded");
    }

    /// A launch killed with -9 in `git worktree add` leaves its step running, which the abort then ends. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn a_worktree_whose_launch_was_killed_is_left_with_the_command_that_deletes_it() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let why = |started: u64, status| {
            seed_worktree_phase(&f, PhaseStatus::Running, Some((status, FAR_FUTURE)));
            let mut step = crew::lifecycle::load_step("m", "p1", "p1-worktree-step").unwrap();
            step.started_ts = Some(started);
            crew::lifecycle::save_step("m", "p1", &step).unwrap();
            let git = PhaseGit {
                root: f.repo.clone(),
                wt: f.wt.clone(),
                record: worktree_record("m", "p1"),
                branch: Some("phase".to_string()),
                ended_here: true,
                by_request: true,
            };
            let at = AtPath::Ours { admin: f.admin.clone(), git_replaced: false };
            assert_eq!(git.why_left(&at, Some("its launch is still running")).as_deref(), Some("its launch is still running"));
            git.why_left(&at, None).unwrap()
        };
        let command = delete_command(&f.repo, &f.wt, Some("phase"), false);
        assert!(why(LONG_AGO, crew::types::NodeStatus::Abandoned).contains(&command));
        assert!(!why(FAR_FUTURE, crew::types::NodeStatus::Abandoned).contains("git"), "made before the step: another's");
        assert_eq!(why(LONG_AGO, crew::types::NodeStatus::Error), "this phase has no record of making it");
        assert!(abort_leaves(PhaseStatus::Running, Some((crew::types::NodeStatus::Running, FAR_FUTURE))));
    }

    fn seed_coder_step(status: crew::types::NodeStatus) {
        let mut step = crew::lifecycle::load_step("m", "p1", "p1-worktree-step").unwrap();
        step.id = "p1-any-id".to_string();
        step.kind = "mission.coder".to_string();
        step.status = status;
        crew::lifecycle::save_step("m", "p1", &step).unwrap();
    }

    fn seed_launch_envelope(outcome: crew::envelope::PhaseOutcomeKind) {
        use crew::envelope::{MissionEnvelope, MissionOutcomeStatus, PhaseOutcome};
        let mut envelope = MissionEnvelope::new("m", MissionOutcomeStatus::Error, &[]);
        envelope.phases = vec![PhaseOutcome { phase_id: "p1".to_string(), outcome, reason: None }];
        crew::lifecycle::save_envelope("m", &envelope).unwrap();
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn abort_phase_leaves_the_record_of_a_finished_mission_alone() {
        use crew::types::MissionStatus::{Aborted, Finalized};
        for (status, phase) in [(Finalized, PhaseStatus::Complete), (Aborted, PhaseStatus::Abandoned), (Finalized, PhaseStatus::Running)] {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            let _cwd = CwdGuard::enter(&f.repo);
            seed_worktree_phase(&f, phase, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
            seed_launch_envelope(crew::envelope::PhaseOutcomeKind::Degraded);
            let mut m = mission("m", "finished");
            m.phase_ids = vec!["p1".to_string()];
            m.status = status;
            crew::lifecycle::save_mission(&m).unwrap();
            assert_eq!(abort("m", Some("p1")).unwrap(), 0);
            let envelope = crew::lifecycle::load_envelope("m").unwrap().unwrap();
            assert_eq!(envelope.status, crew::envelope::MissionOutcomeStatus::Error, "{status:?} {phase:?}");
            assert_eq!(mission_status_now("m"), status);
        }
    }

    /// `finalize` or `abort` of a running phase whose worktree is already gone and whose branch holds one new
    /// commit, after `prepare`: whether the branch is still there.
    fn branch_survives(kind: MissionTerminal, prepare: fn(&PlantedWorktree)) -> bool {
        use darkmux_types::host_git::fixture::git;
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
        git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "only here"]);
        prepare(&f);
        if f.wt.exists() {
            git(&f.repo, &["worktree", "remove", "--force", f.wt.to_str().unwrap()]);
        }
        let _cwd = CwdGuard::enter(&f.repo);
        assert_eq!(terminate_mission("m", kind, None).unwrap(), 0);
        f.branch_exists("phase")
    }

    fn track_phase_branch(f: &PlantedWorktree) {
        darkmux_types::host_git::fixture::git(&f.repo, &["update-ref", "refs/remotes/origin/phase", "phase"]);
    }

    /// Why: #1463.
    #[test]
    #[serial_test::serial]
    fn finalize_keeps_a_branch_with_the_only_copy_of_its_commits() {
        use darkmux_types::host_git::fixture::git;
        use MissionTerminal::{Abort, Finalize};
        assert!(branch_survives(Finalize, |_| {}), "no remote and no other branch has the commit");
        assert!(!branch_survives(Finalize, track_phase_branch), "it was pushed");
        assert!(!branch_survives(Finalize, |f| { git(&f.repo, &["merge", "-q", "phase"]); }), "it was merged locally, no remote");
        assert!(
            branch_survives(Finalize, |f| {
                track_phase_branch(f);
                git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "after the push"]);
            }),
            "one commit is past what was pushed"
        );
        assert!(!branch_survives(Abort, |_| {}), "abort destroys by intent");
    }

    /// The worktree is clean and pushed, but its recorded branch is not what it has checked out. Why: #1463.
    #[test]
    #[serial_test::serial]
    fn finalize_keeps_an_unpushed_branch_the_worktree_switched_away_from() {
        use darkmux_types::host_git::fixture::git;
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
        git(&f.repo, &["update-ref", "refs/remotes/origin/main", "main"]);
        git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "only here"]);
        git(&f.wt, &["checkout", "-q", "--detach", "main"]);
        let _cwd = CwdGuard::enter(&f.repo);
        assert_eq!(finalize("m", None).unwrap(), 0);
        assert!(!f.wt.exists(), "a clean, pushed worktree is removed");
        assert!(f.branch_exists("phase"));
    }

    #[derive(Clone, Copy, Debug)]
    enum Verb {
        AbortEnded,
        AbortEndedMission,
        AbortOpen,
        FinalizeOpen,
        FinalizeEnded,
    }
    use Verb::{AbortEnded, AbortEndedMission, AbortOpen, FinalizeEnded, FinalizeOpen};

    struct Recorded {
        task: crew::types::Task,
        step: crew::types::Step,
    }

    /// Runs `verb` from the main repository on the phase of a launch whose coder failed, or on one still open.
    fn end_after(f: &PlantedWorktree, verb: Verb) {
        end_after_step(f, verb, FAR_FUTURE);
    }

    /// [`end_after`], for a worktree step that ended at `made`.
    fn end_after_step(f: &PlantedWorktree, verb: Verb, made: u64) {
        end_with(f, verb, &f.repo, made, |_| {});
    }

    /// Runs `verb` from `cwd`, after `change` to the worktree task and then the step.
    fn end_with(f: &PlantedWorktree, verb: Verb, cwd: &Path, made: u64, change: impl FnOnce(&mut Recorded)) {
        let ended = !matches!(verb, AbortOpen | FinalizeOpen);
        seed_worktree_phase(
            f,
            if ended { PhaseStatus::Complete } else { PhaseStatus::Running },
            Some((crew::types::NodeStatus::Complete, made)),
        );
        if ended {
            seed_coder_step(crew::types::NodeStatus::Error);
            seed_launch_envelope(crew::envelope::PhaseOutcomeKind::Degraded);
        }
        let mut recorded = Recorded {
            task: crew::lifecycle::load_tasks_for_phase("m", "p1").unwrap().remove(0),
            step: crew::lifecycle::load_step("m", "p1", "p1-worktree-step").unwrap(),
        };
        change(&mut recorded);
        crew::lifecycle::save_task("m", &recorded.task).unwrap();
        crew::lifecycle::save_step("m", "p1", &recorded.step).unwrap();
        let _cwd = CwdGuard::enter(cwd);
        let code = match verb {
            AbortEnded | AbortOpen => abort("m", Some("p1")),
            AbortEndedMission => abort("m", None),
            FinalizeOpen | FinalizeEnded => finalize("m", None),
        };
        assert_eq!(code.unwrap(), 0, "{verb:?}");
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn no_teardown_deletes_what_now_stands_at_the_path_of_its_worktree() {
        use darkmux_types::host_git::fixture::git;
        type Replace = fn(&PlantedWorktree);
        let cases: [(&str, Replace); 4] = [
            ("a folder", |f| std::fs::create_dir(&f.wt).unwrap()),
            ("another repository", |f| { git(&f.root, &["clone", "-q", "repo", "wt"]); }),
            ("an older folder", |f| std::fs::rename(f.root.join("older"), &f.wt).unwrap()),
            ("a link to where it was moved", |f| std::os::unix::fs::symlink(f.root.join("moved"), &f.wt).unwrap()),
        ];
        for (what, replace) in cases {
            for verb in [AbortEnded, AbortOpen, FinalizeOpen] {
                let _g = CrewEnvGuard::new();
                let before = tempfile::TempDir::new().unwrap();
                std::fs::create_dir(before.path().join("older")).unwrap();
                let f = PlantedWorktree::new();
                std::fs::rename(before.path().join("older"), f.root.join("older")).unwrap();
                std::fs::rename(&f.wt, f.root.join("moved")).unwrap();
                replace(&f);
                std::fs::write(f.wt.join("mine"), "x").unwrap();
                let had_git = f.wt.join(".git").exists();
                end_after(&f, verb);
                assert!(f.wt.join("mine").exists(), "{verb:?}: {what} was deleted");
                assert_eq!(f.wt.join(".git").exists(), had_git, "{verb:?}: {what}");
                assert!(f.branch_exists("phase"), "{verb:?}: {what}");
            }
        }
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn only_an_abort_of_an_open_phase_deletes_the_only_copy_of_something() {
        use darkmux_types::host_git::fixture::git;
        type Work = fn(&PlantedWorktree);
        let cases: [(&str, bool, Work); 10] = [
            ("nothing", false, |_| {}),
            ("only an ignored file", false, |f| {
                std::fs::create_dir_all(f.repo.join(".git/info")).unwrap();
                std::fs::write(f.repo.join(".git/info/exclude"), ".env\n").unwrap();
                std::fs::write(f.wt.join(".env"), "x").unwrap();
            }),
            ("a changed file", true, |f| std::fs::write(f.wt.join("a.txt"), "changed").unwrap()),
            ("a commit", true, |f| { git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "by hand"]); }),
            ("an untracked file the config does not show", true, |f| {
                git(&f.repo, &["config", "status.showUntrackedFiles", "no"]);
                std::fs::write(f.wt.join("new"), "x").unwrap();
            }),
            ("an untracked file the user's own ignore file hides", true, |f| {
                std::fs::write(f.root.join("ignore"), "new\n").unwrap();
                git(&f.repo, &["config", "core.excludesFile", f.root.join("ignore").to_str().unwrap()]);
                std::fs::write(f.wt.join("new"), "x").unwrap();
            }),
            ("an index git cannot read", true, |f| std::fs::write(f.admin.join("index"), "junk").unwrap()),
            ("a repository of its own", true, |f| {
                std::fs::remove_file(f.wt.join(".git")).unwrap();
                git(&f.wt, &["init", "-q"]);
            }),
            ("a submodule", true, |f| std::fs::create_dir(f.admin.join("modules")).unwrap()),
            ("a repository added to it, with a file of its own", true, |f| {
                let inner = f.wt.join("inner");
                std::fs::create_dir(&inner).unwrap();
                git(&inner, &["init", "-q"]);
                git(&inner, &["commit", "-q", "--allow-empty", "-m", "one"]);
                git(&f.wt, &["add", "inner"]);
                git(&f.wt, &["commit", "-q", "-m", "inner"]);
                git(&f.repo, &["update-ref", "refs/remotes/origin/phase", "phase"]);
                std::fs::write(inner.join("unsaved"), "x").unwrap();
            }),
        ];
        for (what, work_there, make) in cases {
            let mut verbs = vec![AbortEnded, AbortOpen, FinalizeOpen];
            if ["nothing", "a commit"].contains(&what) {
                verbs.extend([AbortEndedMission, FinalizeEnded]);
            }
            for verb in verbs {
                let _g = CrewEnvGuard::new();
                let f = PlantedWorktree::new();
                make(&f);
                end_after(&f, verb);
                let kept = work_there && !matches!(verb, AbortOpen);
                assert_eq!(f.wt.exists(), kept, "{verb:?} with {what}");
                assert_eq!(f.branch_exists("phase"), kept, "{verb:?} with {what}");
            }
        }
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn no_teardown_deletes_a_branch_made_again_under_the_same_name() {
        use darkmux_types::host_git::fixture::git;
        for verb in [AbortEnded, AbortOpen, FinalizeOpen] {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            let made = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            std::thread::sleep(std::time::Duration::from_millis(1100));
            git(&f.wt, &["checkout", "-q", "--detach"]);
            git(&f.repo, &["branch", "-q", "-D", "phase"]);
            git(&f.repo, &["branch", "-q", "phase"]);
            end_after_step(&f, verb, made);
            assert!(!f.wt.exists(), "{verb:?}: the worktree is the mission's");
            assert!(f.branch_exists("phase"), "{verb:?}: the branch is not");
        }
    }

    /// `git worktree move` put it there, so git knows it at that path. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn no_teardown_deletes_a_worktree_older_than_the_missions() {
        for verb in [AbortEnded, AbortOpen, FinalizeOpen] {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            end_with(&f, verb, &f.repo, FAR_FUTURE, |r| r.step.started_ts = Some(FAR_FUTURE - 5));
            assert!(f.wt.exists() && f.branch_exists("phase"), "{verb:?}");
        }
    }

    /// git made it from the repository; the command runs where the same words name another worktree. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn a_relative_path_in_an_old_record_never_names_another_worktree() {
        use darkmux_types::host_git::fixture::git;
        for verb in [AbortEnded, AbortOpen, FinalizeOpen] {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            for other in ["wt", "here"] {
                git(&f.repo, &["worktree", "add", "-q", "--detach", &format!("../other/{other}")]);
            }
            std::fs::write(f.wt.join("work"), "x").unwrap();
            let relative = |r: &mut Recorded| r.task.workdir = Some("../wt".into());
            end_with(&f, verb, &f.root.join("other/here"), FAR_FUTURE, relative);
            assert!(f.wt.join("work").exists() && f.root.join("other/wt").exists(), "{verb:?}");
            assert!(f.branch_exists("phase"), "{verb:?}");
        }
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        end_with(&f, AbortOpen, &f.repo, FAR_FUTURE, |r| r.task.workdir = Some("../wt".into()));
        assert!(!f.wt.exists() && !f.branch_exists("phase"), "both readings agree there");
    }

    /// On a Mac the old name still finds the branch. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn finalize_keeps_the_commits_of_a_branch_renamed_only_in_case() {
        use darkmux_types::host_git::fixture::git;
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "only here"]);
        let tip = git(&f.wt, &["rev-parse", "HEAD"]);
        git(&f.wt, &["branch", "-M", "phase", "Phase"]);
        end_after(&f, FinalizeOpen);
        let refs = git(&f.repo, &["for-each-ref", "--contains", tip.trim(), "refs/heads"]);
        assert!(!refs.is_empty(), "the only copy of a commit was deleted");
    }

    /// Neither stops the launch, so there is nothing to wait for. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn only_an_abort_that_ends_a_phase_waits_for_the_launch() {
        use MissionTerminal::{Abort, Finalize};
        let cases = [
            (Abort, PhaseStatus::Complete, PhaseStatus::Complete),
            (Abort, PhaseStatus::Complete, PhaseStatus::Running),
            (Finalize, PhaseStatus::Running, PhaseStatus::Running),
        ];
        for (kind, status, read) in cases {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            seed_worktree_phase(&f, status, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
            let _launch = crew::lifecycle::hold_launch_lock("m").unwrap().unwrap();
            let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == "m").unwrap();
            let stop_wait = std::time::Duration::from_secs(60);
            let began = std::time::Instant::now();
            Teardown { root: Some(&f.repo), mission: &m, conv: None, kind, recorded_abort: false, stop_wait }.run(&[phase("p1", "m", read)], || {});
            assert!(began.elapsed() < stop_wait / 2, "{status:?}, read as {read:?}: it waited");
            assert!(f.wt.exists() && f.branch_exists("phase"), "{status:?}, read as {read:?}: the launch still runs");
        }
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn a_worktree_git_will_not_remove_keeps_its_branch() {
        use darkmux_types::host_git::fixture::git;
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        git(&f.wt, &["checkout", "-q", "--detach"]);
        git(&f.repo, &["worktree", "lock", f.wt.to_str().unwrap()]);
        end_after(&f, AbortOpen);
        assert!(f.wt.join("a.txt").exists() && f.branch_exists("phase"));
    }

    /// Its recorded branch is another mission's. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn a_phase_whose_worktree_step_failed_has_nothing_to_tear_down() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Abandoned, Some((crew::types::NodeStatus::Error, FAR_FUTURE)));
        std::fs::rename(&f.wt, f.root.join("elsewhere")).unwrap();
        let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == "m").unwrap();
        let p = phase("p1", "m", PhaseStatus::Abandoned);
        let stop_wait = std::time::Duration::ZERO;
        let teardown = Teardown { root: Some(&f.repo), mission: &m, conv: None, kind: MissionTerminal::Abort, recorded_abort: false, stop_wait };
        assert!(matches!(teardown.tear_down(&p, false, None), Found::Nothing));
    }

    /// A launch holds its lock until it exits. Why: #3743.
    #[test]
    #[serial_test::serial]
    fn an_abort_waits_for_the_launch_it_stops_and_keeps_its_worktree_when_it_does_not() {
        use std::time::Duration;
        for (holds_for, waits, removed) in [(Duration::from_millis(400), Duration::from_secs(60), true), (Duration::from_secs(60), Duration::from_millis(300), false)] {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
            let lock = crew::lifecycle::hold_launch_lock("m").unwrap().unwrap();
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            let wt = f.wt.clone();
            let launch = std::thread::spawn(move || {
                let _ = stopped.recv_timeout(holds_for);
                let there = wt.exists();
                drop(lock);
                there
            });
            let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == "m").unwrap();
            let p = phase("p1", "m", PhaseStatus::Running);
            let teardown = Teardown { root: Some(&f.repo), mission: &m, conv: None, kind: MissionTerminal::Abort, recorded_abort: false, stop_wait: waits };
            teardown.run(&[p], || assert_eq!(phase_status_now("p1"), PhaseStatus::Abandoned, "ended before the wait: that stops the launch"));
            assert_eq!(!f.wt.exists(), removed, "waited {waits:?} for a launch that holds {holds_for:?}");
            assert_eq!(!f.branch_exists("phase"), removed);
            let _ = stop.send(());
            assert!(launch.join().unwrap(), "the worktree was deleted under a running launch");
        }
    }

    /// The abort read the phase as running, and the launch ended it before, or because, the abort was recorded. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_mission_abort_keeps_the_unsaved_work_of_a_phase_that_ended_by_itself_first() {
        type End = fn(&str) -> Result<crew::types::Phase>;
        let ends: [(&str, End); 2] = [("completed", crew::lifecycle::phase_complete), ("failed", crew::lifecycle::phase_abandon)];
        for ((how, end), committed) in ends.into_iter().flat_map(|e| [(e, false), (e, true)]) {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
            std::fs::write(f.wt.join("work"), "x").unwrap();
            if committed {
                darkmux_types::host_git::fixture::git(&f.wt, &["add", "work"]);
                darkmux_types::host_git::fixture::git(&f.wt, &["commit", "-q", "-m", "work"]);
            }
            let (m, read_running) = load_mission_and_phases("m").unwrap();
            end("p1").unwrap();
            let _cwd = CwdGuard::enter(&f.repo);
            terminate(&m, read_running, MissionTerminal::Abort, None);
            assert_eq!(mission_status_now("m"), crew::types::MissionStatus::Aborted);
            assert!(f.wt.join("work").exists() && f.branch_exists("phase"), "{how} by itself, and its work was deleted (committed: {committed})");
        }

        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
        std::fs::write(f.wt.join("work"), "x").unwrap();
        let (m, read_running) = load_mission_and_phases("m").unwrap();
        let ending = Ending::begin("m", MissionTerminal::Abort);
        crew::lifecycle::phase_abandon("p1").unwrap();
        let stop_wait = std::time::Duration::ZERO;
        let teardown = Teardown { root: Some(&f.repo), mission: &m, conv: None, kind: MissionTerminal::Abort, recorded_abort: true, stop_wait };
        teardown.run(&ending.phases_as_found(read_running), || {});
        assert!(!f.wt.exists() && !f.branch_exists("phase"), "its launch ended it because of the abort");
    }

    /// The launch had named its stop a signal when the abort was recorded, and only then ended its phase. Why: #4045.
    #[test]
    #[serial_test::serial]
    fn a_mission_abort_recorded_before_a_signaled_launch_ended_the_phase_removes_its_work() {
        use crew::envelope::{MissionEnvelope, MissionOutcomeStatus};
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
        std::fs::write(f.wt.join("work"), "x").unwrap();
        let (m, read_running) = load_mission_and_phases("m").unwrap();
        let lock = crew::lifecycle::hold_launch_lock("m").unwrap().unwrap();
        let _cwd = CwdGuard::enter(&f.repo);
        std::thread::scope(|s| {
            s.spawn(move || {
                while mission_status_now("m") != crew::types::MissionStatus::Aborted {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                crew::lifecycle::phase_abandon("p1").unwrap();
                let mut envelope = MissionEnvelope::new("m", MissionOutcomeStatus::Error, &[]);
                envelope.stop_reason = Some("SIGINT".to_string());
                crew::lifecycle::save_envelope("m", &envelope).unwrap();
                drop(lock);
            });
            terminate(&m, read_running, MissionTerminal::Abort, None);
        });
        assert!(!f.wt.exists() && !f.branch_exists("phase"), "the abort was asked for while the phase was open");
    }

    /// Two processes that both close the mission can leave the envelope of the wrong one. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_phase_abort_leaves_the_mission_to_a_launch_that_still_runs() {
        use crew::types::MissionStatus::{Active, Finalized};
        let _g = CrewEnvGuard::new();
        seed_finalize_mission("m", &[("p1", PhaseStatus::Abandoned)]);
        let launch = crew::lifecycle::hold_launch_lock("m").unwrap().unwrap();
        close_without_its_launch("m");
        assert_eq!((mission_status_now("m"), crew::lifecycle::load_envelope("m").unwrap().is_none()), (Active, true));
        drop(launch);
        close_without_its_launch("m");
        assert_eq!(mission_status_now("m"), Finalized);

        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
        let launch = crew::lifecycle::hold_launch_lock("m").unwrap().unwrap();
        let _cwd = CwdGuard::enter(&f.repo);
        let while_it_ran = std::thread::scope(|s| {
            let ending = s.spawn(move || {
                while phase_status_now("p1") != PhaseStatus::Abandoned {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
                let status = mission_status_now("m");
                drop(launch);
                status
            });
            abort("m", Some("p1")).unwrap();
            ending.join().unwrap()
        });
        assert_eq!((while_it_ran, mission_status_now("m")), (Active, Finalized), "it closed the mission once the launch had gone");
    }

    /// git has not registered the worktree yet, so the folder there reads as another's. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_folder_git_does_not_know_yet_is_left_to_the_launch_that_still_runs() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Running, FAR_FUTURE)));
        assert!(matches!(what_is_at(&f.repo, &f.wt), AtPath::Ours { .. }));
        std::fs::remove_file(f.admin.join("gitdir")).unwrap();
        let at = what_is_at(&f.repo, &f.wt);
        let git = |record| PhaseGit { root: f.repo.clone(), wt: f.wt.clone(), record, branch: None, ended_here: true, by_request: true };
        let why = |writing| git(worktree_record("m", "p1")).why_left(&at, writing).unwrap();
        assert_eq!(why(Some("its launch is still running")), "its launch is still running");
        assert!(why(None).contains("has no worktree registered"), "{}", why(None));
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn nothing_is_deleted_under_a_launch_that_may_still_run() {
        use crew::types::NodeStatus::{Abandoned, Complete, Running};
        let leaves = |coder, lock: bool, kind| {
            let _g = CrewEnvGuard::new();
            let f = PlantedWorktree::new();
            seed_worktree_phase(&f, PhaseStatus::Running, Some((Complete, FAR_FUTURE)));
            seed_coder_step(coder);
            let held = lock.then(|| crew::lifecycle::hold_launch_lock("m").unwrap());
            let m = crew::loader::load_missions().unwrap().into_iter().find(|m| m.id == "m").unwrap();
            tear_down_now(&f.repo, &m, &phase("p1", "m", PhaseStatus::Running), None, kind);
            drop(held);
            assert_eq!(f.wt.exists(), f.branch_exists("phase"));
            f.wt.exists()
        };
        assert!(leaves(Running, true, MissionTerminal::Finalize), "a finalize never stops a launch, so it deletes nothing under one");
        assert!(leaves(Running, false, MissionTerminal::Abort), "a launch by a darkmux that took no lock");
        assert!(!leaves(Abandoned, false, MissionTerminal::Abort), "an old launch whose steps all ended");
    }

    /// `proj/.bare` with `proj/.git` pointing at it: no main checkout, and `proj` is where the operator works. Why: #3800.
    #[test]
    #[serial_test::serial]
    fn a_bare_layout_launches_from_the_folder_that_holds_it() {
        use darkmux_types::host_git::fixture::git;
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        let proj = f.root.join("proj");
        std::fs::create_dir_all(proj.join("notes")).unwrap();
        git(&f.root, &["clone", "-q", "--bare", "repo", "proj/.bare"]);
        std::fs::write(proj.join(".git"), "gitdir: ./.bare\n").unwrap();
        let wt = f.root.join("bare-wt");
        git(&proj.join(".bare"), &["worktree", "add", "-q", "../a", "-b", "a", "main"]);
        std::fs::create_dir(proj.join("a/.darkmux")).unwrap();
        std::fs::write(proj.join("a/.darkmux/conventions.json"), r#"{"branch_template":"feat/{ticket}"}"#).unwrap();
        {
            let _cwd = CwdGuard::enter(&proj.join("a"));
            assert!(repo_conventions().is_some(), "the checkout's file, which the bare repository does not hold");
        }
        for here in [proj.clone(), proj.join("notes"), proj.join(".bare"), proj.join("a")] {
            let _cwd = CwdGuard::enter(&here);
            let root = launch_repo_root(&wt).unwrap();
            assert_eq!(root, proj.join(".bare"), "a checkout the operator may remove, from {}", here.display());
            add_worktree(&root, &wt, "feat/bare", "main").unwrap();
            assert!(worktree_admin_dir(&root, &wt).is_ok());
            assert_eq!(remove_worktree(&root, &wt, false), Ok(()));
            settle_branch(&root, "feat/bare", true, false);
            assert!(!wt.exists(), "from {}", here.display());
            assert!(git(&proj, &["branch", "--list", "feat/bare"]).trim().is_empty());
        }
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn unreadable_step_files_count_as_a_worktree_not_made() {
        let _g = CrewEnvGuard::new();
        let f = PlantedWorktree::new();
        seed_worktree_phase(&f, PhaseStatus::Running, Some((crew::types::NodeStatus::Complete, FAR_FUTURE)));
        assert_eq!(worktree_record("m", "p1"), WorktreeRecord::Made(Some((LONG_AGO, FAR_FUTURE))));
        let file = crew::lifecycle::step_path("m", "p1", "p1-worktree-step");
        std::fs::write(&file, "{ not json").unwrap();
        assert_eq!(worktree_record("m", "p1"), WorktreeRecord::NotMade);
    }

    /// Why: #3457.
    #[test]
    fn checked_out_branch_reads_only_a_real_branch_from_the_admin_record() {
        let f = PlantedWorktree::new();
        assert_eq!(checked_out_branch(&f.repo, &f.admin).as_deref(), Some("phase"));
        std::fs::write(f.admin.join("HEAD"), "ref: refs/heads/no-such-branch\n").unwrap();
        assert_eq!(checked_out_branch(&f.repo, &f.admin), None, "a branch that does not exist");
        darkmux_types::host_git::fixture::git(&f.repo, &["update-ref", "refs/heads/-D", "HEAD"]);
        std::fs::write(f.admin.join("HEAD"), "ref: refs/heads/-D\n").unwrap();
        assert_eq!(checked_out_branch(&f.repo, &f.admin), None, "an option-like name, though the ref exists");
        let sha = darkmux_types::host_git::fixture::git(&f.repo, &["rev-parse", "HEAD"]);
        std::fs::write(f.admin.join("HEAD"), sha).unwrap();
        assert_eq!(checked_out_branch(&f.repo, &f.admin), None, "a detached HEAD");
    }

    /// Why: #2869.
    #[test]
    fn current_file_blake3_does_not_follow_a_workspace_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let host = tmp.path().join("host.rs");
        std::fs::write(&host, b"fn host() {}").unwrap();
        std::os::unix::fs::symlink(&host, ws.join("widget.rs")).unwrap();
        assert_eq!(current_file_blake3(&ws, "widget.rs"), None, "the symlink was followed");

        std::fs::remove_file(ws.join("widget.rs")).unwrap();
        std::fs::write(ws.join("widget.rs"), b"fn host() {}").unwrap();
        assert_eq!(
            current_file_blake3(&ws, "widget.rs"),
            Some(blake3::hash(b"fn host() {}").to_hex().to_string())
        );
    }

    /// Why: #3457.
    #[test]
    fn restore_worktree_pointer_replaces_whatever_the_run_left() {
        let dir = tempfile::tempdir().unwrap();
        let admin = dir.path().join("repo/.git/worktrees/wt");
        let target = dir.path().join("elsewhere");
        std::fs::create_dir_all(target.join("keep")).unwrap();
        let wt = dir.path().join("wt");
        let pointer = format!("gitdir: {}\n", admin.display());
        type Leave<'a> = &'a dyn Fn(&Path);
        let cases: [(&str, Leave); 4] = [
            ("a directory", &|g| std::fs::create_dir_all(g.join("hooks")).unwrap()),
            ("a file", &|g| std::fs::write(g, "gitdir: /somewhere/else\n").unwrap()),
            ("a symlink", &|g| std::os::unix::fs::symlink(&target, g).unwrap()),
            ("nothing", &|_| {}),
        ];
        for (what, leave) in cases {
            std::fs::create_dir_all(&wt).unwrap();
            leave(&wt.join(".git"));
            restore_worktree_pointer(&wt, &admin).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(std::fs::read_to_string(wt.join(".git")).unwrap(), pointer, "{what}");
            std::fs::remove_dir_all(&wt).unwrap();
        }
        assert!(target.join("keep").is_dir(), "a symlink's target is never touched");
        std::fs::write(dir.path().join("file"), "").unwrap();
        assert!(restore_worktree_pointer(&dir.path().join("file/wt"), &admin).is_err());
    }

    // Colors forced off, so the only control bytes the output could hold are the hostile text's.
    #[test]
    #[serial_test::serial]
    fn review_findings_and_debrief_bullets_print_hostile_text_inert() {
        darkmux_types::style::set_colorize_override(Some(false));
        let _restore = RestoreColor;
        let hostile = "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}";
        let inert = |t: &str| !t.chars().any(|c| c.is_control() || c == '\u{202e}');
        let line = review_finding_line(&crate::phase_review::ReviewFinding {
            severity: "flag".into(),
            text: format!("x{hostile}"),
        });
        assert!(inert(&line), "{line:?}");
        let bullets = bullet_lines(&[format!("- first{hostile}\nsecond{hostile}")]);
        assert!(bullets.iter().all(|l| inert(l)), "{bullets:?}");
        assert_eq!(bullet_lines(&["- café 日本語\nmore".to_string()]), vec!["  - café 日本語", "    more"]);
        let plain = review_finding_line(&crate::phase_review::ReviewFinding { severity: "flag".into(), text: "café 🇺🇸".into() });
        assert!(plain.ends_with(" café 🇺🇸"), "{plain:?}");
    }

    /// Why: #3703.
    #[test]
    fn the_qa_summary_says_an_unmeasured_file_count_is_not_measured() {
        assert_eq!(files_changed_text(None), "files changed: not measured");
        assert_eq!(files_changed_text(Some(0)), "0 files changed");
        assert_eq!(files_changed_text(Some(3)), "3 files changed");
    }

    struct RestoreColor;
    impl Drop for RestoreColor {
        fn drop(&mut self) {
            darkmux_types::style::set_colorize_override(None);
        }
    }

    #[test]
    fn the_debrief_description_prints_hostile_text_inert() {
        let line = debrief_description_line(&format!("Fix it{}\nsecond", "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}")).unwrap();
        assert!(!line.chars().any(|c| c.is_control() || c == '\u{202e}'), "{line:?}");
        assert_eq!(debrief_description_line("  café 日本語 \nmore").as_deref(), Some("  café 日本語"));
        assert_eq!(debrief_description_line("  \n"), None);
    }
