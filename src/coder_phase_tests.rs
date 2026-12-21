    use super::*;
    use crew::types::{NodeStatus, Phase, PhaseStatus, Task};
    use std::process::Command;

    /// (#1402) `darkmux-serve`'s `mission_graph::mission_step_kind_display_name`
    /// is a STATIC literal table (that crate can't depend on this root
    /// binary crate — see its own doc for why) for the three `mission.*`
    /// Tier 3 kinds this module owns. This is the "conformance test in a
    /// crate that sees both" #1352's tiering doctrine asks for instead of
    /// unguarded duplication: THIS crate depends on `darkmux-serve` (to
    /// embed the daemon) AND owns these kinds, so it's the one place that
    /// can pin the static table against the REAL `StepKind::display_name()`
    /// each kind returns.
    #[test]
    fn mission_step_kind_display_names_match_this_crates_static_table() {
        // (#1530 Packet 3b-1) All three kinds are now stateless unit
        // structs — no per-run fields to fill in.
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

    /// The seat class of each coder-phase kind, pinned by value: the worktree
    /// kind runs no model (`NoModel`, so it schedules under the dispatch-free
    /// cap, #2394); the coder and the verify (code-reviewer) seats need a local
    /// model, and with no run context on the artifact bus say so as an
    /// unresolved local seat rather than claiming no model.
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

    /// The coder's tokens are the dispatch result's fold, never a second read
    /// of the model-writable out-dir: here the out-dir holds a trajectory
    /// reporting 999 tokens and the fold 130. With no fold the count is zero,
    /// whatever the out-dir holds.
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
            execution: None,
            out_dir: Some(tmp.path().to_path_buf()),
            trajectory: Some(darkmux_trajectory::TrajectoryFold::from_lines(&completed(120, 10))),
        };
        let tokens = coder_tokens(&result);
        assert_eq!((tokens.prompt, tokens.completion, tokens.total), (120, 10, 130));

        result.trajectory = None;
        assert_eq!(coder_tokens(&result).total, 0, "no fold: the out-dir is never read");
    }

    /// (#816) conventions_branch: template + ticket → conventioned ref;
    /// ticketless mission or invalid expansion → darkmux default (soft
    /// fallback, never an error).
    #[test]
    fn conventions_branch_expands_and_falls_back() {
        let s = phase("s1-fix", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", "desc");
        let conv: crate::conventions::Conventions =
            serde_json::from_str(r#"{"branch_template":"{ticket}/{phase}"}"#).unwrap();
        // ticketless → default
        assert_eq!(conventions_branch(&s, &m, Some(&conv)), "darkmux/s1-fix");
        // ticketed → conventioned
        m.ticket = Some("SAMPLE-4101".into());
        assert_eq!(conventions_branch(&s, &m, Some(&conv)), "SAMPLE-4101/s1-fix");
        // no conventions at all → default
        assert_eq!(conventions_branch(&s, &m, None), "darkmux/s1-fix");
        // template expanding to an invalid ref → default
        let bad: crate::conventions::Conventions =
            serde_json::from_str(r#"{"branch_template":"-{phase}"}"#).unwrap();
        assert_eq!(conventions_branch(&s, &m, Some(&bad)), "darkmux/s1-fix");
    }

    /// (#815) With a mission-level source_input, the coder brief carries the
    /// compiled description AND the verbatim operator prose under the
    /// provenance-tagged block; without one (hand-authored / pre-#815
    /// missions) the brief is the bare description, unchanged.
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
        // The preamble must read as clean prose — no literal space-runs from
        // string-continuation mistakes (QA caught exactly this on the first
        // cut; the model-facing text is the product here).
        assert!(
            !brief.contains("  "),
            "brief preamble contains a literal space-run: {brief:?}"
        );
        assert!(brief.contains("unabridged request that produced this phase"));
    }

    #[test]
    fn coder_brief_is_bare_description_without_source() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let m = mission("m1", "compiled summary");
        assert_eq!(coder_brief(&s, &m, &[], &[], &[]), "desc s1");
        // Whitespace-only source_input behaves as absent.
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
        // (#453) Corrections are framed as findings-to-verify, not directives —
        // the reframe of the prior "Honor them — do not re-make these mistakes"
        // anchoring framing. Assert the verify-against-workspace framing is present.
        assert!(
            brief.contains("not a fact about your current workspace"),
            "hypothesis-to-verify framing present: {brief:?}"
        );
        assert!(
            !brief.contains("Honor them"),
            "old anchoring framing must be gone: {brief:?}"
        );
        // Injected preamble prose must read clean — no literal space-runs from
        // string-continuation slips (the source-input block has the same guard;
        // the test notes here are space-run-free, so this covers the framing).
        assert!(!brief.contains("  "), "injected block has a space-run: {brief:?}");
        // Empty corrections leave the brief unchanged — the no-op the dispatch
        // hits on an honest first run with no prior adjudication.
        assert_eq!(coder_brief(&s, &m, &[], &[], &[]), "desc s1");
    }

    /// (#994 retrieve+inject) The detected-cautions block injects independently
    /// of the corrections block (either / both / neither), names the firing's
    /// file as the "where", carries the findings-to-verify framing (#453), and
    /// orders authored corrections before auto-detected cautions.
    #[test]
    fn coder_brief_injects_detected_cautions() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let m = mission("m1", "compiled summary");
        let cautions = vec![
            "- [cycle] `edit` called 3× in the last 10 tool calls (in `src/x.rs`)".to_string(),
            "- [reasoning-loop] same reasoning repeated 3× in 6 turns".to_string(),
        ];

        // Cautions alone (no corrections).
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
        // Model-facing prose must read clean — no string-continuation space-runs.
        assert!(!brief.contains("  "), "cautions block has a space-run: {brief:?}");

        // Both blocks coexist; authored corrections precede auto-detected cautions.
        let corrections = vec!["Do not rename the field.".to_string()];
        let both = coder_brief(&s, &m, &[], &corrections, &cautions);
        let corr_at = both.find("<prior-adjudication-corrections>").unwrap();
        let caut_at = both.find("<detected-cautions>").unwrap();
        assert!(corr_at < caut_at, "corrections (authored) precede detected cautions: {both:?}");

        // Neither → bare description.
        assert_eq!(coder_brief(&s, &m, &[], &[], &[]), "desc s1");
    }

    /// (#994) The lessons block injects independently, carries the FOLLOW
    /// framing (authoritative, not verify — distinct from cautions), and orders
    /// base → lessons → corrections → cautions.
    #[test]
    fn coder_brief_injects_lessons_authoritative_and_first() {
        let s = phase("s1", "m1", PhaseStatus::Planned);
        let m = mission("m1", "compiled summary");
        let lessons =
            vec!["- American English: house style across all work, no British spellings.".to_string()];
        let corrections = vec!["Do not rename the field.".to_string()];
        let cautions = vec!["- [cycle] looped on src/x.rs".to_string()];

        // Lessons alone.
        let brief = coder_brief(&s, &m, &lessons, &[], &[]);
        assert!(brief.starts_with("desc s1"), "task leads: {brief:?}");
        assert!(brief.contains("<lessons>"), "lessons block present: {brief:?}");
        assert!(brief.contains("American English"), "{brief:?}");
        assert!(
            brief.contains("Treat them as authoritative"),
            "FOLLOW framing present (distinct from cautions' verify framing): {brief:?}"
        );
        assert!(!brief.contains("  "), "lessons block has a space-run: {brief:?}");

        // All three present: base → lessons → corrections → cautions.
        let all = coder_brief(&s, &m, &lessons, &corrections, &cautions);
        let less_at = all.find("<lessons>").unwrap();
        let corr_at = all.find("<prior-adjudication-corrections>").unwrap();
        let caut_at = all.find("<detected-cautions>").unwrap();
        assert!(
            less_at < corr_at && corr_at < caut_at,
            "authored lessons lead, then corrections, then auto-detected cautions: {all:?}"
        );

        // Empty lessons → no block.
        assert!(!coder_brief(&s, &m, &[], &corrections, &cautions).contains("<lessons>"));
    }

    /// (#1256 frozen-text / #1426 ship-4) GOLDEN: the FULLY-ASSEMBLED coder
    /// brief with the operator source-input and ALL THREE injected blocks
    /// populated, byte-locked. The launch coder-phase path is now the ONLY
    /// producer of this model-facing text; per the frozen-model-facing-text
    /// contract, "frozen" means one hash — a drive-by rewording of any block's
    /// framing (or a lost block, the class of the retired-verb collapse's
    /// near-miss) fails here, not in production dispatches.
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

    /// (#994) `engagement_lessons` reads the lessons.db store and formats
    /// entries as bullets — the file scope rendered as the "where", the why in
    /// the body. `#[serial]` — mutates DARKMUX_HOME (which collapses both
    /// lessons tiers to one db, so the read is exercised single-store).
    #[test]
    #[serial_test::serial]
    fn engagement_lessons_reads_lessons_db() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };

        {
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path()).unwrap();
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

    /// (#1002) A lesson scoped to a file this dispatch will touch sorts ahead of
    /// an engagement-level one, even when the engagement-level lesson is newer
    /// (so the boost — not mere recency — is what flips the order). `#[serial]`
    /// — mutates DARKMUX_HOME.
    #[test]
    #[serial_test::serial]
    fn engagement_lessons_boosts_file_in_play() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        {
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path()).unwrap();
            // file-scoped lesson added FIRST (older updated_ts)...
            crew::lessons::add(&conn, "Target rule", "why", Some("./src/target.rs"), None).unwrap();
            // ...engagement-level lesson added SECOND (newer) — by recency this
            // would come first; the file-in-play boost must put the target first.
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

    /// (#1004) The loop-lab A/B context builder wraps the repo's authored
    /// lessons in the real `<lessons>` block (no mission → no cautions). The
    /// block is the same one a coder dispatch would inject (shared
    /// `append_injected_blocks`). `#[serial]` — mutates DARKMUX_HOME.
    /// (#2902 re-review C4) The lab A/B brief is budgeted for the model that
    /// reads it: with the workload's role, the selected model's window.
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
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path()).unwrap();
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

    /// (#994 retrieve+inject) The caution reader: collects detector telemetry
    /// firings for a mission's EXACT dispatch session ids, deduped + ranked
    /// severity-then-recency, naming the firing's file. Excludes non-detector
    /// telemetry, non-telemetry categories, and sibling missions (same
    /// exact-set scope + sibling-bleed guard as the adjudication notes).
    /// `#[serial]` — mutates the shared DARKMUX_FLOWS_DIR.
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
        // Empty intent + a root with no matching files: no file-in-play boost
        // and (no code_hash on these records) no staleness reorder, so this
        // exercises the severity-then-recency fallthrough unchanged.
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

    /// (#2887 F5) `repetition` (the degeneracy gate + reasoning checkpoint,
    /// #2887) is darkmux-internal vocabulary about THIS run's own output —
    /// not a finding about a file or pattern the next dispatch should be
    /// cautioned about. Before this exclusion, a mission whose gate fired
    /// repeatedly would inject up to one bullet per flagged observation into
    /// every future dispatch's brief.
    #[test]
    #[serial_test::serial]
    fn mission_cautions_excludes_repetition_kind() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("2026-06-22.jsonl"),
            concat!(
                r#"{"ts":"2026-06-22T10:00:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"rep.phase.s1","handle":"coder","payload":{"kind":"cycle","severity":"warn","detail":"`edit` called 3×","area":{"files":["src/x.rs"]}}}"#, "\n",
                r#"{"ts":"2026-06-22T10:01:00Z","category":"telemetry","source":"detector","action":"telemetry.detector","session_id":"rep.phase.s1","handle":"coder","payload":{"kind":"repetition","severity":"warn","detail":"observation 17: tail_ratio=0.242 over 68000 characters: the degeneracy gate judged this repeating (#2836)"}}"#, "\n",
                // (#2799) A refused compaction is the same class: never a caution.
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

    // ─── (#1002) intent extraction + file-in-play / staleness ranking ────

    #[test]
    fn intent_files_extracts_path_like_tokens() {
        let got = intent_files(
            "Refactor the parser in `crates/darkmux-crew/src/lessons.rs` and bump Cargo.toml; \
             e.g. tidy up. Touch ./src/main.rs too.",
        );
        assert!(got.contains("crates/darkmux-crew/src/lessons.rs"));
        assert!(got.contains("Cargo.toml"));
        assert!(got.contains("src/main.rs"), "normalized ./src/main.rs: {got:?}");
        // Prose with a trailing dot is not a path.
        assert!(!got.iter().any(|f| f == "e.g" || f == "g"));
    }

    #[test]
    fn normalize_path_lexical_folds_equivalent_paths() {
        assert_eq!(normalize_path_lexical("./src/x.rs"), "src/x.rs");
        assert_eq!(normalize_path_lexical("src/../src/x.rs"), "src/x.rs");
        assert_eq!(normalize_path_lexical("src/x.rs/"), "src/x.rs");
    }

    /// (#1002) A caution about a file this dispatch will touch (intent match)
    /// outranks an engagement-level / other-file one, even when the other is
    /// newer. `#[serial]` — mutates the shared DARKMUX_FLOWS_DIR.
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
        // workspace_root has no such files → no code_hash on records anyway → no
        // staleness reorder; this isolates the file-in-play boost.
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

    /// (#1002 + #1001) A caution whose firing-time `code_hash` no longer matches
    /// the file's current content (stale) is de-prioritized below a fresh one.
    /// `#[serial]` — mutates the shared DARKMUX_FLOWS_DIR.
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
        // No intent match for either (neither file is in play) so the only
        // discriminator is freshness.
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

    // ─── (#1011) proportional injected-context budget + distribution ─────

    #[test]
    fn budget_chars_scales_with_window_and_floors_at_min() {
        // fraction × window × 4 chars/token.
        assert_eq!(budget_chars_for(Some(100_000), 0.15), (100_000f64 * 0.15) as usize * 4);
        // A bigger window → a bigger budget (auto-scaling from one fraction).
        assert!(budget_chars_for(Some(100_000), 0.15) > budget_chars_for(Some(8_000), 0.15));
        // A pathologically small window still floors at the minimum.
        assert_eq!(budget_chars_for(Some(10), 0.15), 2_000);
        // Unresolved window → the default fallback (non-zero, above the floor).
        assert!(budget_chars_for(None, 0.15) > 2_000);
    }

    fn bullets(prefix: &str, n: usize, len: usize) -> Vec<String> {
        // Each bullet is exactly `len` chars (prefix + padding) for predictable
        // budget math.
        (0..n)
            .map(|i| {
                let head = format!("{prefix}{i}:");
                format!("{head}{}", "x".repeat(len.saturating_sub(head.len())))
            })
            .collect()
    }

    #[test]
    fn allocate_gives_each_nonempty_category_its_floor() {
        // Generous budget: everything fits, nothing is dropped.
        let corr = bullets("c", 3, 50);
        let caut = bullets("a", 3, 50);
        let less = bullets("l", 3, 50);
        let (rc, rca, rl) =
            allocate_injected_context(corr.clone(), caut.clone(), less.clone(), 100_000);
        assert_eq!((rc.len(), rca.len(), rl.len()), (3, 3, 3), "all fit under a big budget");
    }

    #[test]
    fn allocate_caps_cautions_so_they_cannot_flood() {
        // Only cautions have content, and a LOT of it. The cautions cap (35% of
        // budget) bounds them even though the whole pool is otherwise free.
        let caut = bullets("a", 100, 100); // 100 bullets × 100 chars ≈ 10 100 chars demand
        let budget = 10_000;
        let (_, rca, _) = allocate_injected_context(Vec::new(), caut, Vec::new(), budget);
        let used: usize = rca.iter().map(|s| s.len() + 1).sum::<usize>().saturating_sub(1);
        // ≤ 35% of budget (+ one bullet's slack for the boundary item).
        assert!(used <= (budget * 35 / 100) + 101, "cautions capped near 35%: used={used}");
        assert!(!rca.is_empty(), "but still get their floor");
    }

    #[test]
    fn allocate_reallocates_empty_floors_and_prioritizes_corrections() {
        // No lessons, no cautions → their floors return to the pool, so the
        // high-authority corrections can use the whole budget.
        let corr = bullets("c", 50, 100); // 50 × 100 ≈ 5 049 chars demand
        let budget = 6_000;
        let (rc, rca, rl) =
            allocate_injected_context(corr, Vec::new(), Vec::new(), budget);
        assert!(rca.is_empty() && rl.is_empty());
        assert!(rc.len() >= 40, "corrections claim the freed pool: got {}", rc.len());
    }

    #[test]
    fn allocate_floor_protects_corrections_from_a_caution_flood() {
        // Cautions demand far exceeds budget, but corrections' floor guarantees
        // it lands regardless (the doom-loop's named failure: a correction
        // evaporating under a flood).
        let corr = bullets("c", 2, 100);
        let caut = bullets("a", 200, 100);
        let (rc, _, _) = allocate_injected_context(corr, caut, Vec::new(), 8_000);
        assert_eq!(rc.len(), 2, "both corrections survive the caution flood");
    }

    /// (#849 half 1) The brief-injection reader: collects adjudication notes
    /// for a mission's EXACT dispatch session ids, dedups, and excludes other
    /// sources + sibling missions. The load-bearing case is the sibling-mission
    /// regression QA caught: `auth-v2`'s notes must NOT bleed into `auth` (a
    /// prefix match on `auth` would, since `auth-v2.phase.s1` starts with
    /// `auth`). `#[serial]` — mutates the shared DARKMUX_FLOWS_DIR.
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
                // SIBLING mission `auth-v2` (id is a hyphen-extension of `auth`)
                // — a prefix match would bleed this in; the exact-set match must
                // NOT (the #849 QA regression).
                r#"{"ts":"2026-06-21T11:45:00Z","action":"operator.note","source":"adjudication","session_id":"auth-v2.phase.s1","handle":"Belongs to auth-v2 ONLY."}"#, "\n",
                // an ORCHESTRATOR (dashboard) note for `auth` — wrong source, skip
                r#"{"ts":"2026-06-21T12:00:00Z","action":"operator.note","source":"orchestrator","session_id":"auth.phase.s1","handle":"crew shipped it!"}"#, "\n",
            ),
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };

        // `auth`'s EXACT dispatch session ids — as run() builds them from the
        // mission's phases. Note `auth-v2`'s session id is deliberately absent.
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

    /// (#1000) The debrief gather assembles a mission's review material from
    /// on-disk mission/phase state + the flow stream: the mission identity, its
    /// phases + how each ended, the detector cautions, and the reviewer's
    /// corrections — all scoped to THIS mission's exact dispatch sessions.
    /// `#[serial]` — mutates DARKMUX_HOME (mission/phase loaders) + the
    /// DARKMUX_FLOWS_DIR (the collectors read it live per-access).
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
        // The legacy `"closed"` on disk (above) reads as `Finalized` via the
        // alias, and `MissionStatus` serializes the canonical new word.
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

    /// (#2406) The debrief names a DEGRADED phase, and names the mix.
    ///
    /// The defect: `Degraded` drives `lifecycle::phase_complete` on purpose
    /// (a degraded phase IS terminal-and-produced-output, and `PhaseStatus`
    /// has no third terminal), so a phase with 2 completed and 2
    /// cascade-abandoned steps persists as `complete` — and the debrief,
    /// which reads only disk, called it plainly `complete`. #2406's display
    /// fix had moved that phase from wrong-and-loud (`abandoned`) to
    /// wrong-and-quiet.
    ///
    /// The `reason` half is pure wiring: the launcher has been WRITING
    /// `PhaseOutcome::reason` for some time and nothing ever read it back.
    /// `#[serial]` — mutates DARKMUX_HOME.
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
        // BOTH phases are `complete` ON DISK — which is exactly the point:
        // nothing about the persisted record distinguishes them.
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

    /// (#2406) The overlay is one-way and narrow: an envelope `Degraded`
    /// refines a persisted `Complete` and NOTHING else. Same
    /// monotone-authority shape the graph lens applies, so a stale or
    /// hand-edited envelope can never contradict a persisted terminal.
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
        // No envelope row at all (never finalized, or an envelope written
        // before `Degraded` existed) → disk, unchanged.
        assert_eq!(phase_label_with_outcome(PhaseStatus::Complete, None), DebriefPhaseStatus::Complete);
        assert_eq!(
            phase_label_with_outcome(PhaseStatus::Complete, Some(PhaseOutcomeKind::Complete)),
            DebriefPhaseStatus::Complete
        );
    }

    /// (#2421) `gather_debrief` reads `records_emitted` off a persisted
    /// `envelope.json` — separate from `finalize_mission`'s own wiring test
    /// in `darkmux-crew::envelope` (which proves the block gets COMPUTED
    /// correctly); this proves the debrief command's READ path picks up
    /// whatever finalize already wrote. `#[serial]` — mutates DARKMUX_HOME.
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
        // The human-readable rendering: top actions by count (highest
        // first), then the totals line naming dispatch/wall seconds.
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

    /// (#1000) Closing a mission nudges the debrief — and that nudge emits a
    /// `Stage::Debrief` flow record (the variant's first real emission; #999
    /// added it unemitted). `#[serial]` — mutates DARKMUX_FLOWS_DIR.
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
                // (#1847) A flow file may hold a line that is not one record
                // (a partial write, a blank); skip it rather than panic.
                let Ok(r) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                if r.get("stage").and_then(|v| v.as_str()) == Some("debrief")
                    && r.get("action").and_then(|v| v.as_str()) == Some("mission.debrief.prompt")
                    && r.get("mission_id").and_then(|v| v.as_str()) == Some("m-x")
                {
                    found = true;
                    // The prompt joins the mission's own run session, the one
                    // its close record lands under.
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

    /// A no-assignment Task fixture for `StepKind::run` tests that don't
    /// exercise Task-sourced `role_id`/`profile_name`/`workdir`/`image`
    /// (#1230/#1341) — the assignment-carrying coder-phase graph shape is now
    /// covered by `darkmux-crew`'s `mission_config` interpret tests (which
    /// materialize the built-in `coder-phase.json` and assert the
    /// `mission.worktree`/`mission.coder`/`mission.verify` kinds).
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
        // (#1341) Phases are strictly linear — `s2` sits after `s1` in
        // `phase_ids` order, so it's blocked until `s1` completes; `s3`
        // belongs to a different mission (`phases`' own `mission_id`
        // scopes it out regardless of list order).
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

    /// (#1230 Packet 2, revised #1341) A phase whose predecessor in
    /// `phase_ids` order has already completed is auto-selected.
    #[test]
    fn select_phase_auto_picks_phase_whose_predecessor_is_complete() {
        let phases = vec![
            phase("s1", "m1", PhaseStatus::Complete),
            phase("s2", "m1", PhaseStatus::Planned),
        ];
        let chosen = select_phase(&phases, &ids(&["s1", "s2"]), "m1", None).unwrap();
        assert_eq!(chosen.id, "s2", "s2's predecessor (s1) is Complete: it's ready");
    }

    /// Companion negative case: same shape, but the predecessor is only
    /// `Running` (not yet `Complete`) — s2 must NOT be selected.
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

    /// `worktree_path` joins `worktrees_base_dir()` — which reads the shared
    /// `DARKMUX_HOME` env var live, uncached, on every call. This test
    /// never sets `DARKMUX_HOME` itself, but the two `worktree_path` calls
    /// below straddle a window in which *another* test can: without
    /// `#[serial]` this test can interleave with any of the many
    /// `#[serial]`-marked tests elsewhere in this binary that
    /// `set_var("DARKMUX_HOME", ...)` then restore it, so the first call can
    /// observe the operator's real `~/.darkmux` and the second call can
    /// observe a concurrent test's tempdir — same repo-relative path, two
    /// different bases, spurious inequality. `#[serial]` closes the window by
    /// excluding this test from running while any other `#[serial]` test
    /// (the full set of `DARKMUX_HOME` mutators in this binary) is active.
    #[test]
    #[serial_test::serial]
    fn worktree_path_is_deterministic_under_repo_name() {
        let p = worktree_path(Path::new("/home/k/proj/darkmux-public"), "s1");
        assert!(p.ends_with("darkmux-public/s1"), "{}", p.display());
        // Recomputable: same inputs → same path.
        assert_eq!(p, worktree_path(Path::new("/home/k/proj/darkmux-public"), "s1"));
    }

    #[test]
    fn parse_main_worktree_picks_first_entry() {
        // The first `worktree` line is the main working tree; a linked
        // worktree follows. #846: ship from inside the linked one must still
        // resolve the repo name from the FIRST entry, not the current tree.
        let porcelain = "worktree /home/k/proj/darkmux-public\n\
                         HEAD 1111111111111111111111111111111111111111\n\
                         branch refs/heads/main\n\
                         \n\
                         worktree /home/k/.darkmux/worktrees/darkmux-public/s2-foo\n\
                         HEAD 2222222222222222222222222222222222222222\n\
                         branch refs/heads/darkmux/s2-foo\n";
        assert_eq!(
            parse_main_worktree(porcelain),
            Some(PathBuf::from("/home/k/proj/darkmux-public"))
        );
        // The repo-name component derived from it is stable regardless of which
        // tree `mission ship` was invoked from.
        let root = parse_main_worktree(porcelain).unwrap();
        assert!(worktree_path(&root, "s2-foo").ends_with("darkmux-public/s2-foo"));
    }

    #[test]
    fn parse_main_worktree_handles_empty_and_blank() {
        assert_eq!(parse_main_worktree(""), None);
        assert_eq!(parse_main_worktree("worktree \nHEAD abc\n"), None);
        assert_eq!(parse_main_worktree("HEAD abc\nbranch refs/heads/main\n"), None);
    }

    #[test]
    fn parse_main_worktree_unquoted_path_roundtrips_verbatim() {
        // No special chars → git emits the path unquoted; trailing space kept.
        assert_eq!(
            parse_main_worktree("worktree /home/me/repo \nHEAD abc\n"),
            Some(PathBuf::from("/home/me/repo "))
        );
    }

    #[test]
    fn parse_main_worktree_decodes_c_quoted_path() {
        // (#907) git C-quotes paths with special chars: a space-containing or
        // non-ASCII path is wrapped in quotes with escapes. The leading `"`
        // signals the quoted form.
        assert_eq!(
            parse_main_worktree("worktree \"/home/me/my repo\"\nHEAD abc\n"),
            Some(PathBuf::from("/home/me/my repo"))
        );
        // Escaped tab + backslash + quote.
        assert_eq!(
            parse_main_worktree("worktree \"/tmp/a\\tb\\\\c\\\"d\"\n"),
            Some(PathBuf::from("/tmp/a\tb\\c\"d"))
        );
        // Octal-escaped UTF-8 (é = 0xC3 0xA9 = \303\251).
        assert_eq!(
            parse_main_worktree("worktree \"/tmp/caf\\303\\251\"\n"),
            Some(PathBuf::from("/tmp/café"))
        );
    }

    #[test]
    fn git_lists_main_worktree_first_from_inside_a_linked_worktree() {
        // Locks the load-bearing #846 contract against REAL git: invoked from
        // INSIDE a linked worktree, `git worktree list --porcelain` still lists
        // the MAIN working tree first — so repo_root() (= this command +
        // parse_main_worktree) resolves the repo, not the phase dir. A future
        // git change or an output-ordering refactor that broke this is caught
        // here. No process-cwd mutation: git is invoked with `current_dir`.
        let tmp = tempfile::TempDir::new().unwrap();
        let main_repo = tmp.path().join("mainrepo");
        let linked = tmp.path().join("linked-phase");
        std::fs::create_dir_all(&main_repo).unwrap();

        let git = |dir: &Path, args: &[&str]| {
            let o = Command::new("git").current_dir(dir).args(args).output().unwrap();
            assert!(
                o.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        git(&main_repo, &["init", "-q"]);
        git(&main_repo, &["config", "user.email", "t@example.com"]);
        git(&main_repo, &["config", "user.name", "t"]);
        git(&main_repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&main_repo, &["worktree", "add", "-q", linked.to_str().unwrap(), "-b", "phase-x"]);

        // Invoked FROM the linked worktree — the exact #846 scenario.
        let out = Command::new("git")
            .current_dir(&linked)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        assert!(out.status.success(), "git worktree list failed");
        let parsed = parse_main_worktree(&String::from_utf8_lossy(&out.stdout))
            .expect("parse a main worktree from porcelain");
        assert_eq!(
            parsed.canonicalize().unwrap(),
            main_repo.canonicalize().unwrap(),
            "expected the MAIN tree, got {}",
            parsed.display()
        );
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
        // (#1660) THE bug: #1627 made a teardown store `Aborted` so it stops
        // reading as a success — and the line printed right beside that
        // write still said "Finalized" for both verbs. Three tests pinned
        // the disk value; none read the echo, which is how one action came
        // to tell two stories.
        //
        // A frontier session parsing this stdout is the reader that matters:
        // it sees a green check plus the success terminal and concludes the
        // mission completed.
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

        // The control: the fix must not have broken the ordinary duration.
        assert!(finalized.contains("duration=60s"), "{finalized}");
    }

    #[test]
    fn a_mission_that_never_started_reports_no_duration_instead_of_56_years() {
        // (#1660) `started_ts.unwrap_or(0)` treated the epoch as a start
        // time, so a mission finalized without ever starting printed
        // `duration=1785…s` — about 56 years. A number that cannot be true
        // is worse than an honest absence, and this one appears in the same
        // line an agent parses for the outcome.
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

    // (#1463) `commit_subject_*` and `pr_body_*` tests retired with the
    // `commit_subject`/`pr_body` helpers — those only fed the retired `ship`
    // verb's commit/PR authoring, now the frontier orchestrator's job.

    // (#799 part 2) parse_failed_verifiers — the verifier-fabrication backstop's
    // consumer-side parse. The governing discipline is FALSE-ALARM avoidance:
    // anything unparseable or absent must read as "nothing failed", never as a
    // failure — a soft signal that cries wolf is worse than one that stays quiet.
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
        // An honest run stamps an empty array — the no-op case.
        assert!(parse_failed_verifiers(&envelope_with("[]")).is_empty());
    }

    #[test]
    fn parse_failed_verifiers_missing_field_is_empty() {
        // A pre-#799 runtime (or a non-success envelope) omits the field
        // entirely — must NOT be read as a failure.
        let env = r#"{"result":"stop","final_assistant":"done","metrics":{}}"#;
        assert!(parse_failed_verifiers(env).is_empty());
    }

    #[test]
    fn parse_failed_verifiers_malformed_json_is_empty() {
        // Garbage on stdout must fail OPEN to "nothing failed" — never a false
        // alarm that would hold a clean run's merge.
        assert!(parse_failed_verifiers("not json at all").is_empty());
        assert!(parse_failed_verifiers("").is_empty());
    }

    #[test]
    fn parse_failed_verifiers_last_line_fallback() {
        // Defense: if an unexpected leading line precedes the envelope, the
        // last-non-empty-line fallback still recovers the stamp.
        let env = envelope_with(r#"[{"command":"pytest","reason":"toolchain failed to load"}]"#);
        let stdout = format!("some stray log line\n{env}\n");
        let got = parse_failed_verifiers(&stdout);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].command, "pytest");
    }

    // (#1463) `session_failed_verifiers_latest_run_wins` retired with
    // `session_failed_verifiers` — that reader only served the retired `ship`
    // verb's pre-merge verifier-fabrication hold. The producer-side parse
    // (`parse_failed_verifiers`, tested above) survives: the coder-phase gate
    // still surfaces failed verifiers via `print_unverified_banner`.

    // ─── (#1230 Packet 3) Task/Step graph migration ─────────────────────


    /// `MissionWorktreeStepKind` against a REAL git repo (no LMStudio, no
    /// Docker — pure git plumbing) — proves the migrated worktree step
    /// reproduces `add_worktree`'s two real-world outcomes: a clean
    /// creation, and the "already exists" bail on a second run for the
    /// same phase (the exact scenario a resumed/un-shipped coder-phase run
    /// hits).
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
        // (#1530 Packet 3b-1) `MissionWorktreeStepKind` is now a stateless
        // unit struct — the run's identity comes off the run-scoped
        // `ArtifactBus` (`CODER_CONTEXT_ARTIFACT`), read via `run_streaming`.
        // Hand-build a bus seeded with the context, exactly the seam
        // `StepRunCtx::new`'s own doc names for out-of-scheduler unit tests.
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

        // A second run against the SAME phase (the resumed-run case) must
        // fail loud, not silently clobber — same contract `add_worktree`
        // always had.
        let err = kind
            .run(&step, &task, &std::collections::BTreeMap::new(), &run_ctx)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    /// Runs `MissionVerifyStepKind` over a real linked worktree with an empty
    /// diff, reviewing against `base`, with flow records in a temp dir. Returns
    /// the step's outcome and what it left in the verify-result slot.
    #[allow(clippy::type_complexity)]
    fn run_verify_step(
        base: &str,
    ) -> (Result<StepOutcome>, Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>) {
        // (#3457) A real linked worktree: the step refuses a "worktree" that
        // is the main checkout itself.
        let f = PlantedWorktree::new();

        let flows = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows.path()) };

        // (#1530 Packets 2/3b-1) `MissionVerifyStepKind` writes its result
        // onto the run-scoped `ArtifactBus` (via `run_streaming`), not a
        // constructor-field slot, and is now a stateless unit struct — the
        // run's identity comes off the SAME bus via `CODER_CONTEXT_ARTIFACT`.
        // Hand-build a bus seeded with both (the same `ArtifactBus::seed`
        // caller-seed path `register_coder_phase_kinds` uses in production)
        // and a `StepRunCtx` around it, exactly the seam `StepRunCtx::new`'s
        // own doc names for out-of-scheduler unit tests.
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

    /// (#3703) A base git cannot diff against fails the verify step: the
    /// slot holds the error naming the base, never a review, so the mission
    /// gate takes its "QA unavailable" exit rather than a pass.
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

    /// `MissionVerifyStepKind` against a REAL git repo with an EMPTY diff
    /// (no coder changes made yet). `phase_review_output_at` short-
    /// circuits an empty diff to a canned "clean" `PhaseReviewOutput`
    /// with ZERO reviewer dispatch — so this exercises the real verify
    /// step end to end with no LMStudio/Docker involved, matching the
    /// operator's no-live-dispatch constraint. `#[serial]` — mutates the
    /// shared `DARKMUX_FLOWS_DIR` (the empty-diff path still emits a
    /// "phase review begin"/"verdict: clean" flow record pair).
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

    // ─── (#1546) brief composition moves into the graph ──────────────────

    /// THE faithfulness pin this packet's PR is built on, mirroring #1545's
    /// `review_bundle_step_run_time_output_matches_the_retired_prelude_computation`.
    /// Before #1546, `mission_launch.rs::register_coder_phase_kinds` called
    /// `coder_brief_with_injected_context(mission_id, &mission, &phase,
    /// &workdir)` BEFORE the graph ran — the mission/phase records were
    /// already loaded, and the function resolved its own budget. This test
    /// proves relocating that composition into `MissionCoderStepKind::
    /// run_streaming` (which now calls the SAME function with only the
    /// build-time-known SPEC — mission id / phase id / worktree path /
    /// a pre-resolved budget — and lets the function load the records +
    /// walk corrections/cautions/lessons itself) computes BYTE-IDENTICAL
    /// output: the REFERENCE side below is the retired call site's own
    /// inline computation, invoked directly against the SAME mission/phase/
    /// worktree/budget this test wrote to disk (`mission_adjudication_notes`/
    /// `mission_cautions`/`engagement_lessons`/`allocate_injected_context`/
    /// `coder_brief` — the same private collectors the pre-#1546 function
    /// body called, unchanged by this packet); the RUN-TIME side is the
    /// actual `coder_brief_with_injected_context` call
    /// `MissionCoderStepKind::run_streaming` now makes. `#[serial]` —
    /// mutates DARKMUX_HOME/DARKMUX_FLOWS_DIR.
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

        // A REAL worktree with real content — the staleness check
        // (`mission_cautions`) reads it, mirroring the graph's real order
        // (the worktree step runs before the coder step, so by the time
        // composition runs the worktree genuinely exists).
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

        // One recorded adjudication correction (#849) + one detector
        // caution (#994), scoped to this mission's exact session id — the
        // SAME flow-record shapes `mission_adjudication_notes_reads_family_
        // and_filters` / `mission_cautions_filters_scopes_and_ranks` pin.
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

        // One engagement lesson.
        {
            let conn = crew::lessons::open_at(&crew::lessons::repo_db_path()).unwrap();
            crew::lessons::add(&conn, "American English", "house style across all work", None, None)
                .unwrap();
        }

        // The mission/phase records — the SAME disk records
        // `coder_brief_with_injected_context` now loads for itself.
        let mut m = mission(mission_id, "improve the widget pipeline");
        m.phase_ids = vec![phase_id.to_string()];
        m.source_input = Some("Operator: make the widget faster.".to_string());
        crew::lifecycle::save_mission(&m).unwrap();
        let p = phase(phase_id, mission_id, PhaseStatus::Running);
        crew::lifecycle::save_phase(&p).unwrap();

        let budget = injected_budget_chars(Some(32_768));

        // REFERENCE: the retired pre-#1546 call site's own inline
        // computation, invoked directly against the SAME inputs.
        let mission_session_ids = crew::corrections::PhaseSessions::new(mission_id, m.phase_ids.iter().cloned());
        let intent = intent_files(&p.description);
        let corrections = mission_adjudication_notes(&mission_session_ids);
        let cautions = mission_cautions(&mission_session_ids, &intent, &wt_path);
        let authored = engagement_lessons(&intent);
        let (prior_corrections, detected_cautions, lessons) =
            allocate_injected_context(corrections, cautions, authored, budget);
        let expected = coder_brief(&p, &m, &lessons, &prior_corrections, &detected_cautions);

        // RUN-TIME PATH: the exact call `MissionCoderStepKind::run`
        // now makes — mission id / phase id / worktree path / a
        // pre-resolved budget only (the SPEC #1546 stamps).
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

    /// The degenerate no-context-to-inject case is unchanged: a mission with
    /// no recorded corrections/cautions/lessons still composes cleanly
    /// through the new run-time entry point, reducing to the bare
    /// `coder_brief` (plus the operator-source-input block when present) —
    /// same as calling `coder_brief` directly with empty slices.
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

        // No worktree at all — the staleness check must tolerate a
        // not-yet-existing dir the same way it always has (see
        // `current_file_blake3`'s doc: a missing file reads "unknown
        // freshness", never an error).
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

    /// `resolve_local_seat` — the best-effort role→profile→model
    /// classification `StepKind::seat` implementations use.
    ///
    /// (#2394) The three outcomes are now three DIFFERENT claims, and this
    /// test asserts each one by name. It used to assert `.is_none()` twice
    /// — once for a legitimately remote model, once for an unresolvable
    /// role — which is precisely the conflation #2394 removed: the first is
    /// correct and silent, the second is a lost residency lease that has to
    /// be surfaced. Uses an explicit `--profiles`-equivalent temp file path,
    /// so this never touches the real `~/.darkmux/profiles.json`.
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

        // A known role ("coder" — built-in) on the default profile's
        // default (local) model resolves to a real Placement.
        let SeatClaim::LocalModel(placement) = resolve_local_seat("coder", None, Some(path_str), "test-seat")
        else {
            panic!("a local default model must claim LocalModel");
        };
        assert_eq!(placement.model_key, "local-model");
        assert_eq!(placement.min_ctx, 32000);
        assert_eq!(placement.seat, "test-seat");
        assert!(placement.identifier.starts_with("darkmux:"), "{}", placement.identifier);

        // An explicit request for the remote-endpoint model — swap the
        // default so `select_model`'s no-vectors fallback picks it — must
        // classify UnmanagedEndpoint, never a Placement. This is the CORRECT
        // silent case: it was never going to touch local residency.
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

        // An unresolvable role still fails OPEN (no panic, no error) — but
        // as its OWN claim, so the scheduler can say so out loud. Sharing
        // the remote arm with the case above is what made a broken local
        // dispatch indistinguishable from a healthy hosted one.
        let claim = resolve_local_seat("no-such-role-xyz", None, Some(path_str), "seat");
        let SeatClaim::LocalModelUnresolved { reason } = claim else {
            panic!("an unresolvable role must claim LocalModelUnresolved, got {:?}", claim.class());
        };
        assert!(reason.contains("no-such-role-xyz"), "the reason names the role: {reason}");
    }

    // ── (#1426 ship-4 / #1433) ship/abort honest-finalize + workdir align ──

    /// Point `DARKMUX_HOME` + `DARKMUX_FLOWS_DIR` at fresh TempDirs and
    /// restore on drop. Every user MUST be `#[serial]` (global env mutation).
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

    /// Seed an Active mission + its phases at the given statuses.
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
        // ship completing the (single) phase leaves the mission all-terminal →
        // it closes honestly with a Clean envelope, not stranded Active.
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
        // abort abandoning the only phase → the mission closes (no strand), but
        // Degraded: real work happened yet no phase completed cleanly.
        let _g = CrewEnvGuard::new();
        let mid = "fin-abandoned";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Abandoned)]);
        finalize_mission_if_complete(mid);
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
        let env = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        assert_eq!(env.status, crew::envelope::MissionOutcomeStatus::Degraded);
    }

    #[test]
    #[serial_test::serial]
    fn finalize_leaves_mission_active_when_a_phase_is_still_open() {
        // A multi-phase mission where ship/abort closed only ONE phase: the
        // mission stays Active (the operator finishes the rest), no envelope.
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
        // A launched coder-phase run persists its worktree on Task.workdir;
        // ship/abort must target THAT, not the derived default.
        let _g = CrewEnvGuard::new();
        let mid = "wd-align";
        let mut t = test_task("p1-worktree");
        t.phase_id = "p1".to_string();
        t.workdir = Some(std::path::PathBuf::from("/custom/launch/wt"));
        crew::lifecycle::save_task(mid, &t).unwrap();

        let root = std::path::Path::new("/repo");
        assert_eq!(
            resolve_run_workdir(mid, "p1", root),
            std::path::PathBuf::from("/custom/launch/wt"),
            "reads the persisted launch workdir"
        );
        // A phase with no task record → the derived-path fallback.
        assert_eq!(
            resolve_run_workdir(mid, "p2", root),
            worktree_path(root, "p2"),
            "falls back to the derived worktree path"
        );
    }

    // ── (#1463) whole-mission finalize/abort state machine ──────────────────
    //
    // These pin `terminate_mission` (the engine behind `mission finalize` and
    // the default whole-mission `mission abort`). They run from a NON-git temp
    // cwd so `repo_root()` returns Err → the teardown runs with `root = None`
    // (the pure state-machine path, no git side effects against the real repo).
    // That is also exactly the "finalized/aborted from a non-git dir" case a
    // pure-planning mission hits. Every one MUST be `#[serial]` — both env vars
    // and the process cwd are global.

    /// Chdir into a fresh NON-git temp dir; restore the previous cwd on drop.
    struct NonGitCwdGuard {
        _dir: tempfile::TempDir,
        prev: std::path::PathBuf,
    }
    impl NonGitCwdGuard {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let prev = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();
            // Sanity: a temp dir must NOT resolve to a git repo, or the tests
            // below would touch the real repo. `repo_root()` failing is the
            // contract these tests depend on.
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

        // The Planned phase must reach Complete — this is the two-step
        // `phase_start`→`phase_complete` path (#1463). A regression to a bare
        // `phase_complete` would bail from Planned, warn-swallow, and leave p1
        // Planned; this assertion is what fails if that ever happens.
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

        // finalize must NOT re-stamp an already-Abandoned phase to Complete —
        // its recorded outcome stays honest.
        let fin = "fin-terminal-untouched";
        seed_finalize_mission(
            fin,
            &[("f1", PhaseStatus::Complete), ("f2", PhaseStatus::Abandoned)],
        );
        assert_eq!(finalize(fin, None).unwrap(), 0);
        assert_eq!(phase_status_now("f1"), PhaseStatus::Complete, "Complete stays Complete");
        assert_eq!(phase_status_now("f2"), PhaseStatus::Abandoned, "Abandoned is left as-is, never flipped to Complete");
        assert_eq!(mission_status_now(fin), crew::types::MissionStatus::Finalized);

        // abort must NOT re-stamp an already-Complete phase to Abandoned.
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
        // The `root = None` path explicitly: a pure-planning mission finalized
        // from a non-git dir flips its phases + closes with no panic and no git
        // teardown (there is nothing to remove).
        let _g = CrewEnvGuard::new();
        let _cwd = NonGitCwdGuard::new();
        let mid = "fin-no-git";
        seed_finalize_mission(mid, &[("p1", PhaseStatus::Planned)]);

        assert_eq!(finalize(mid, None).unwrap(), 0, "no panic without a git repo");
        assert_eq!(phase_status_now("p1"), PhaseStatus::Complete);
        assert_eq!(mission_status_now(mid), crew::types::MissionStatus::Finalized);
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

    #[test]
    fn finalizing_an_invalid_mission_id_is_refused_before_any_state_is_read() {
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

    #[test]
    fn each_terminal_verb_writes_its_own_mission_status() {
        assert_eq!(mission_terminal_status(MissionTerminal::Finalize), crew::types::MissionStatus::Finalized);
        assert_eq!(mission_terminal_status(MissionTerminal::Abort), crew::types::MissionStatus::Aborted);
    }

    #[test]
    #[serial_test::serial]
    fn finalize_leaves_no_phase_non_terminal_impossibility_pin() {
        // (#1463) The invariant the removed "Finalized + non-terminal phase" drift
        // detector used to guard: after finalize, NO phase is left non-terminal.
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

    /// (#1507 MUST-FIX 1) The impossibility pin above seeds an Active mission
    /// and calls finalize ONCE — it never seeds the shape `mission finalize`
    /// actually has to reconcile in production: a mission that is ALREADY
    /// terminal but still holds a Planned phase (`terminate_mission`'s own
    /// reconcile-steps comment names this exact on-disk shape). Before
    /// #1507's guard drew a reconcile-vs-re-liven distinction
    /// (`phase_start_for_reconcile`), `teardown_and_terminate_phase`'s
    /// Planned arm called the PLAIN `phase_start`, which the #1507 guard
    /// refuses on a terminal mission — stranding the phase Planned forever
    /// and making the operator's suggested remedy (re-run `mission
    /// finalize`) fail identically every time.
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
        // (#1463) Same invariant for the kill terminal: after abort, NO phase is
        // left non-terminal. A Finalized mission can no longer strand a Planned or
        // Running phase — the impossibility the removed detector arm asserted.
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

    // ── (#1463 CONSIDER 6) branch force-delete guard (pure) ──────────────────

    #[test]
    fn should_force_delete_branch_only_for_a_confirmed_branch() {
        // A branch darkmux recorded, or the one the main repository says the
        // worktree had checked out, is deletable. A DERIVED name is not, even
        // when the worktree exists: it may be an unrelated branch.
        assert!(should_force_delete_branch(true), "a recorded or checked-out branch");
        assert!(!should_force_delete_branch(false), "a derived name is never force-deleted");
    }

    // ── (#1463 CONSIDER 3) unsaved-work guard (real temp git repo) ───────────

    #[test]
    fn worktree_has_unsaved_work_detects_dirty_and_unpushed() {
        fn git(dir: &std::path::Path, args: &[&str]) {
            let out = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        }

        let repo = tempfile::TempDir::new().unwrap();
        let rp = repo.path();
        git(rp, &["init", "-q"]);
        git(rp, &["config", "user.email", "t@t.t"]);
        git(rp, &["config", "user.name", "t"]);
        git(rp, &["commit", "--allow-empty", "-q", "-m", "root"]);

        // 1. A committed-but-never-pushed HEAD = unsaved (unpushed).
        std::fs::write(rp.join("f.txt"), "one").unwrap();
        git(rp, &["add", "."]);
        git(rp, &["commit", "-q", "-m", "work"]);
        assert!(worktree_has_unsaved_work(&darkmux_types::host_git::HostGit::run_written(rp.join(".git"), rp)), "committed but unpushed → unsaved");

        // 2. Push to a bare remote → nothing unpushed, clean tree → saved.
        let remote = tempfile::TempDir::new().unwrap();
        git(remote.path(), &["init", "-q", "--bare"]);
        git(rp, &["remote", "add", "origin", &remote.path().to_string_lossy()]);
        git(rp, &["push", "-q", "origin", "HEAD"]);
        assert!(!worktree_has_unsaved_work(&darkmux_types::host_git::HostGit::run_written(rp.join(".git"), rp)), "clean tree, everything pushed → saved");

        // 3. Uncommitted change → unsaved (dirty tree), even when pushed.
        std::fs::write(rp.join("f.txt"), "two").unwrap();
        assert!(worktree_has_unsaved_work(&darkmux_types::host_git::HostGit::run_written(rp.join(".git"), rp)), "uncommitted changes → unsaved");
    }

    // ── (#3457) host git never reads a git dir the run could write ──────────

    use darkmux_types::host_git::fixture::{PlantedWorktree, TreeChange};

    /// The coder's worktree was mounted read-write: the run replaced its
    /// `.git` pointer with a directory whose config runs commands. finalize's
    /// unsaved-work check still sees the real change, and runs none of them.
    #[test]
    fn unsaved_work_check_runs_nothing_a_run_planted() {
        let f = PlantedWorktree::new();
        f.plant(TreeChange::Content);
        let git = worktree_host_git(&f.repo, &f.wt).expect("the main repo holds the worktree's git dir");
        assert_eq!(git, darkmux_types::host_git::HostGit::run_written(&f.admin, &f.wt));
        assert!(worktree_has_unsaved_work(&git), "a.txt changed: unsaved");
        assert!(!f.fsmonitor_ran(), "the planted fsmonitor ran on the host");
        assert!(!f.clean_ran(), "the planted clean filter ran on the host");
    }

    /// The `mission.verify` step reviews the worktree through the git dir
    /// the main repository holds: the planted HEAD (`keep-me`) and the
    /// planted commands never reach it. (`TouchOnly`, with the attributes in
    /// the planted git dir, keeps the tree free of new files and the diff
    /// empty, so no reviewer is dispatched; #3740 reviews a new
    /// `.gitattributes` like any other new file.)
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

    /// finalize's unsaved-work check on a worktree whose `.git` the run
    /// replaced: it reads the real index (the change is unsaved, so the
    /// worktree is spared) and runs nothing the run planted.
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
        teardown_and_terminate_phase(Some(&f.repo), &m, &p, None, MissionTerminal::Finalize);

        assert!(f.wt.join("a.txt").exists(), "unsaved work must be spared");
        assert!(f.branch_exists("phase") && f.branch_exists("keep-me"));
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    /// Points the process cwd at `dir` for the guard's life. `#[serial]` only.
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

    /// `mission finalize` run from INSIDE the coder's worktree, whose `.git`
    /// the run replaced, for a mission whose records name no main repo (one
    /// launched before they did): the cwd's "repository" is the planted one,
    /// so darkmux refuses it as the main repo and runs nothing it planted.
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

    /// A root resolved from inside the worktree, or from anywhere under the
    /// worktrees base, is never taken as the main repository.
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

    /// `mission launch coder-phase` from a cwd inside an earlier coder
    /// worktree (under the worktrees base) refuses to take it as the main repo.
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

    /// The same cwd, for a mission launched with this change: its worktree
    /// task records the main repo, so `mission abort` run from inside the
    /// planted worktree still tears it down through the real repository,
    /// deleting the recorded branch and running nothing the run planted.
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

    /// The run's `.git` names `keep-me` as HEAD. abort force-deletes the
    /// branch darkmux recorded at launch (`phase`), never the one the
    /// planted HEAD names, and runs nothing the run planted.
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
        teardown_and_terminate_phase(Some(&f.repo), &m, &p, None, MissionTerminal::Abort);

        assert!(f.branch_exists("keep-me"), "the planted HEAD chose the branch abort deleted");
        assert!(!f.branch_exists("phase"), "the recorded branch is the one to delete");
        assert!(!f.wt.exists(), "the worktree is torn down");
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    /// A worktree task an older darkmux wrote (no `Task.branch`), aborted
    /// under a conventions template that names an unrelated branch of the
    /// user's: abort deletes the branch the main repository says the
    /// worktree has checked out (`phase`), never the derived `feat/ABC-1`.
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
        teardown_and_terminate_phase(Some(&f.repo), &m, &p, Some(&conv), MissionTerminal::Abort);

        assert!(f.branch_exists("feat/ABC-1"), "an unrelated branch matching the template was deleted");
        assert!(!f.branch_exists("phase"), "the worktree's own branch is left behind");
        assert!(!f.wt.exists(), "the worktree is torn down");
    }

    /// The same older task with no conventions: the derived default name is
    /// not the worktree's branch, so abort reads the branch from the main
    /// repository's record of the worktree, never from the HEAD a run planted.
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
        teardown_and_terminate_phase(Some(&f.repo), &m, &p, None, MissionTerminal::Abort);

        assert!(!f.branch_exists("phase"), "the worktree's own branch is left behind");
        assert!(f.branch_exists("keep-me"), "the planted HEAD chose the branch abort deleted");
        assert!(!f.wt.exists(), "the worktree is torn down");
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    /// When the main repository's record of the worktree names no branch
    /// (a detached HEAD), an unrecorded branch cannot be confirmed: abort
    /// deletes no branch at all, and says which commands clean up.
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
        teardown_and_terminate_phase(Some(&f.repo), &m, &p, None, MissionTerminal::Abort);

        assert!(f.branch_exists(&derived), "a derived name was force-deleted");
        assert!(f.branch_exists("phase") && f.branch_exists("keep-me"));
        assert!(!f.wt.exists(), "the worktree is still torn down");
    }

    /// The branch an unrecorded teardown may delete is the one the main
    /// repository's admin record says is checked out, and only a real one.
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

    /// (#2869) The workspace is model-writable: a caution's file that the
    /// model replaced with a symlink to a host file reads as "unknown
    /// freshness", never as the host file's hash.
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

    /// (#3457) Whatever a run left at a worktree's `.git` (a directory, a
    /// file, a symlink, or nothing) is replaced by the pointer to its admin
    /// directory; a symlink's target is never touched, and a path that
    /// cannot be read is refused.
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

    /// A reviewer's finding and a recorded correction holding an OSC 0 title,
    /// a screen clear and an OSC 52 clipboard write print as text; plain text
    /// prints unchanged.
    // Colors forced off (a process-global override, hence serial), so the
    // only control bytes the output could hold are the hostile text's.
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

    /// (#3703) The QA summary says a file count git could not take is not
    /// measured, and never prints it as 0; a measured 0 still reads as 0.
    #[test]
    fn the_qa_summary_says_an_unmeasured_file_count_is_not_measured() {
        assert_eq!(files_changed_text(None), "files changed: not measured");
        assert_eq!(files_changed_text(Some(0)), "0 files changed");
        assert_eq!(files_changed_text(Some(3)), "3 files changed");
    }

    /// Puts the colorize override back on drop, even when an assertion fails.
    struct RestoreColor;
    impl Drop for RestoreColor {
        fn drop(&mut self) {
            darkmux_types::style::set_colorize_override(None);
        }
    }

    /// A mission description holding an OSC 0 title, a screen clear and an
    /// OSC 52 clipboard write prints as text in the debrief.
    #[test]
    fn the_debrief_description_prints_hostile_text_inert() {
        let line = debrief_description_line(&format!("Fix it{}\nsecond", "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}")).unwrap();
        assert!(!line.chars().any(|c| c.is_control() || c == '\u{202e}'), "{line:?}");
        assert_eq!(debrief_description_line("  café 日本語 \nmore").as_deref(), Some("  café 日本語"));
        assert_eq!(debrief_description_line("  \n"), None);
    }
