//! No model, no container: every test injects its dispatch and holds a `HomeGuard`.

use super::*;
use darkmux_crew::step_config::MAX_UNIT_DRAWS;
use darkmux_crew::types::{NodeStatus, Phase, PhaseStatus};
use darkmux_trajectory::TrajectoryFold;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

struct HomeGuard {
    /// Held only for its `Drop`, which restores every variable.
    _isolated: darkmux_types::test_isolation::IsolatedState,
}
impl HomeGuard {
    fn set(p: &Path) -> Self {
        // `IsolatedState` first, then re-point what these fixtures stage; it restores them all on drop.
        let isolated = darkmux_types::test_isolation::IsolatedState::new();
        std::env::set_var("DARKMUX_HOME", p);
        std::env::set_var("DARKMUX_FINDINGS_DIR", p.join("findings"));
        std::env::set_var("DARKMUX_MODS_DIR", p.join("mods"));
        Self { _isolated: isolated }
    }
}

const MISSION: &str = "crawl-2301";
const PHASE: &str = "crawl-2301-crawl";

fn save_phase(id: &str, mission: &str) {
    darkmux_crew::lifecycle::save_phase(&Phase {
        id: id.into(),
        mission_id: mission.into(),
        description: String::new(),
        display_name: None,
        status: PhaseStatus::Running,
        created_ts: 1,
        started_ts: None,
        completed_ts: None,
        abandoned_ts: None,
        task_ids: vec!["unit-task".into()],
    })
    .unwrap();
}

/// The source tree is `root/tree/app`, so the unit's workspace root is `root/tree`.
fn write_plan(root: &Path, rule: &str, unit_id: &str, sha: &str) -> PathBuf {
    write_plan_with_sources(root, rule, unit_id, &[("app", sha)])
}

/// Each source is a sibling checkout at its own sha; the unit works on the FIRST.
fn write_plan_with_sources(root: &Path, rule: &str, unit_id: &str, sources: &[(&str, &str)]) -> PathBuf {
    let mut plan_sources = Vec::new();
    for (id, sha) in sources {
        let tree = root.join("tree").join(id);
        fs::create_dir_all(&tree).unwrap();
        if !sha.is_empty() {
            point_head_at(&tree, sha);
        }
        plan_sources.push(serde_json::json!({
            "id": id, "sha": sha, "ref": "main",
            "tree": tree.to_string_lossy(), "files_walked": 1, "out_of_scope": 0
        }));
    }
    let plan = serde_json::json!({
        "schema_version": crate::crawl::plan::PLAN_SCHEMA_VERSION,
        "workspace": "fixture-ws",
        "planned_at": "2026-09-04T00:00:00Z",
        "rules": [rule],
        "sources": plan_sources,
        "units": [{
            "kind": "site", "id": unit_id, "rule": rule, "source": sources[0].0,
            "sites": [{"file": "src/a.ts", "line": 2, "start": 1, "end": 5, "hits": [2]}],
            "est_tokens": 400
        }],
        "totals": {"units": 1, "est_tokens": 400, "by_rule": {}, "skipped": [], "edges": []}
    });
    let p = root.join("plan.json");
    // Wrapped on disk, as `crawl.plan` writes it. Why: #2301.
    let wrapped = serde_json::json!({
        "schema_version": darkmux_crew::step_output::OUTPUT_SCHEMA_VERSION,
        "kind": darkmux_crew::step_output::labels::PLAN,
        "producer": {"mission": MISSION, "task": "plan-task", "step": "plan-step", "machine_id": "t"},
        "produced_at": "2026-09-04T00:00:00Z",
        // A real digest, so the integrity check runs instead of being skipped.
        "hash": darkmux_crew::step_output::body_hash(&plan),
        "body": plan
    });
    fs::write(&p, serde_json::to_string(&wrapped).unwrap()).unwrap();
    p
}

/// A detached HEAD naming an object the repo lacks, which `git rev-parse HEAD` still reports. Why: #3188.
fn point_head_at(tree: &Path, sha: &str) {
    if !tree.join(".git").exists() {
        let out = std::process::Command::new("git").current_dir(tree).args(["init", "-q"]).output().unwrap();
        assert!(out.status.success(), "git init: {}", String::from_utf8_lossy(&out.stderr));
    }
    fs::write(tree.join(".git/HEAD"), format!("{sha}\n")).unwrap();
}

fn unit_step(config: serde_json::Value) -> Step {
    Step {
        id: "unit-step".into(),
        task_id: "unit-task".into(),
        kind: DISPATCH_UNIT_KIND.into(),
        gate: None,
        status: NodeStatus::Planned,
        config,
        started_ts: None,
        completed_ts: None,
        output: None,
        stop_reason: None,
    }
}

fn unit_session(rule: &str, unit: &str) -> String {
    darkmux_types::session_id::SessionId::adhoc(
        darkmux_types::session_id::RunId::mission(MISSION).unwrap(),
        "crawler",
        format!("{rule}-{unit}"),
    )
    .wire()
}

fn unit_task() -> Task {
    Task {
        repo_root: None,
        branch: None,
        run_on: darkmux_crew::types::default_run_on(),
        id: "unit-task".into(),
        phase_id: PHASE.into(),
        description: String::new(),
        display_name: None,
        step_ids: vec!["unit-step".into()],
        depends_on: Vec::new(),
        reads: Vec::new(),
        role_id: Some("crawler".into()),
        profile_name: None,
        workdir: None,
        image: None,
    }
}

fn seeded_out_dir(dir: &Path, findings: usize) -> PathBuf {
    let out = dir.join("out");
    let rt = out.join(".darkmux-runtime");
    fs::create_dir_all(&rt).unwrap();
    let mut body = String::new();
    for i in 0..findings {
        body.push_str(&format!(
            "{{\"file\":\"/workspace/app/src/a.ts\",\"line\":{},\"pattern\":\"unnamed-predicate\",\"evidence\":\"if (a && b)\",\"why\":\"w\"}}\n",
            i + 1
        ));
    }
    if findings > 0 {
        fs::write(rt.join("findings.jsonl"), body).unwrap();
    }
    out
}

fn fold_of(lines: &[String]) -> TrajectoryFold {
    TrajectoryFold::from_lines(&lines.join("\n"))
}

fn idle_turns(n: u64) -> Vec<String> {
    (0..n).map(|seq| format!(r#"{{"type":"tool.completed","seq":{seq},"tool_name":"bash","ok":true}}"#)).collect()
}

fn rejected_findings(n: u64) -> Vec<String> {
    (0..n)
        .map(|seq| format!(r#"{{"type":"tool.completed","seq":{seq},"tool_name":"create_finding","ok":false}}"#))
        .collect()
}

fn envelope(result: &str, prompt: u64, completion: u64, wall_ms: u64) -> String {
    serde_json::json!({
        "result": result,
        "metrics": {"model": "m-1", "wall_ms": wall_ms, "prompt_tokens": prompt,
                    "completion_tokens": completion, "rest_ms": 0}
    })
    .to_string()
}

const UNIT_EXECUTION: &str = "exec-unit-test";

fn ok_result(stdout: String, out: PathBuf) -> Result<DispatchResult> {
    ok_result_with(stdout, out, TrajectoryFold::default())
}

fn ok_result_with(stdout: String, out: PathBuf, trajectory: TrajectoryFold) -> Result<DispatchResult> {
    Ok(DispatchResult {
        exit_code: 0,
        stdout,
        stderr: String::new(),
        session_id: darkmux_types::session_id::SessionId::run(darkmux_types::session_id::RunId::mission(MISSION).unwrap()),
        runtimes: Default::default(),
        execution: Some(darkmux_types::execution_id::ExecutionId::parse(UNIT_EXECUTION).unwrap()),
        out_dir: Some(out),
        trajectory: Some(trajectory),
        recorded: None,
    })
}

#[test]
fn interpret_dispatch_result_reads_the_envelope_metrics() {
    let res = DispatchResult {
        exit_code: 0,
        stdout: envelope("stop", 100, 20, 5_000),
        stderr: String::new(),
        session_id: darkmux_types::session_id::SessionId::run(darkmux_types::session_id::RunId::mission(MISSION).unwrap()),
        runtimes: Default::default(),
        execution: None,
        out_dir: None,
        trajectory: None,
        recorded: None,
    };
    let (result, wall_ms, prompt_tokens, completion_tokens, model, _, _, _) =
        interpret_dispatch_result("u-0001", &res);
    assert_eq!(result, "stop");
    assert_eq!(wall_ms, 5_000);
    assert_eq!(prompt_tokens, 100);
    assert_eq!(completion_tokens, 20);
    assert_eq!(model.as_deref(), Some("m-1"));
}


#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_clean_unit_dispatch_produces_a_typed_outcome_and_counts_its_findings() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 2);

    let seen: Arc<std::sync::Mutex<Option<DispatchOpts>>> = Arc::new(std::sync::Mutex::new(None));
    let captured = seen.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        *captured.lock().unwrap() = Some(opts);
        ok_result(envelope("stop", 100, 20, 5_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    let env = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .expect("the output IS a wrapped UnitOutcome");
    assert_eq!(env.producer.mission, MISSION, "the envelope names who produced it");
    let parsed = env.body;
    assert_eq!(parsed.schema_version, UNIT_OUTCOME_SCHEMA_VERSION);
    assert_eq!(parsed.unit, "u-0001");
    assert_eq!(parsed.result, "stop");
    assert_eq!(parsed.findings, 2, "counted from the seeded findings.jsonl");
    assert_eq!(parsed.findings_rejected, 0);
    assert_eq!(parsed.prompt_tokens, 100);
    assert_eq!(parsed.completion_tokens, 20);
    assert_eq!(parsed.wall_ms, 5_000);
    assert_eq!(parsed.rule.as_deref(), Some("unnamed-predicate"));
    assert_eq!(parsed.model.as_deref(), Some("m-1"));

    let opts = seen.lock().unwrap().take().unwrap();
    assert_eq!(opts.role_id, "crawler");
    assert!(opts.workspace_read_only, "the crawl never writes into the tree it reads");
    assert!(opts.json, "the classification reads a --json envelope");
    assert_eq!(
        opts.workdir.as_deref(),
        Some(ws.path().join("tree").as_path()),
        "the workspace root is the PARENT of the unit's source tree, so /workspace/app/... resolves"
    );
    assert_eq!(opts.max_turns_override, Some(12), "a 1-site unit floors at MIN_UNIT_MAX_TURNS");
    let ctx = opts.record_context.expect("provenance the runtime cannot know");
    assert_eq!(ctx.unit.as_deref(), Some("u-0001"));
    assert_eq!(ctx.source.as_deref(), Some("app"));
    assert_eq!(ctx.sha, Some("a".repeat(40)));
    assert_eq!(ctx.rule, Some(darkmux_flow::payload::RuleRef::One("unnamed-predicate".into())));
    // `record_context` is copied onto every flow record of the dispatch. Why: #2265.
    assert!(ctx.extras.get("sites").is_none(), "spans in the per-event context: {ctx:?}");
    assert_eq!(opts.finding_sites, Some(serde_json::json!([{"file": "src/a.ts", "start": 1, "end": 5}])));

    // Why: #2360.
    let stamped = fs::read_to_string(
        darkmux_crew::loader::missions_dir().join(MISSION).join("unnamed-predicate.u-0001.findings.jsonl"),
    )
    .unwrap();
    let first: Value = serde_json::from_str(stamped.lines().next().unwrap()).unwrap();
    assert_eq!(first["file"], serde_json::json!("src/a.ts"), "the container prefix is stripped");
    assert_eq!(first["file_raw"], serde_json::json!("/workspace/app/src/a.ts"), "the raw value survives");
    assert_eq!(first["sha"], serde_json::json!("a".repeat(40)));
    assert_eq!(first["rule"], serde_json::json!("unnamed-predicate"));
}

/// Why: #2542.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn config_timeout_seconds_routes_into_the_container_paths_override_field() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 0);

    let seen: Arc<std::sync::Mutex<Option<DispatchOpts>>> = Arc::new(std::sync::Mutex::new(None));
    let captured = seen.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        *captured.lock().unwrap() = Some(opts);
        ok_result(envelope("stop", 10, 5, 1_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate",
        "timeout_seconds": 45
    }));
    kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    let opts = seen.lock().unwrap().take().unwrap();
    assert_eq!(
        opts.timeout_override_seconds,
        Some(45),
        "an explicit config.timeout_seconds must land in the field the \
         container-agentic path actually reads — the fix for #2542"
    );
}

/// Why: #2542.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn omitted_config_timeout_seconds_leaves_the_override_field_absent() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 0);

    let seen: Arc<std::sync::Mutex<Option<DispatchOpts>>> = Arc::new(std::sync::Mutex::new(None));
    let captured = seen.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        *captured.lock().unwrap() = Some(opts);
        ok_result(envelope("stop", 10, 5, 1_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    let opts = seen.lock().unwrap().take().unwrap();
    assert_eq!(
        opts.timeout_override_seconds, None,
        "an omitted config.timeout_seconds must write no override — the operator's \
         standing inactivity-budget resolution must survive unclamped"
    );
}

/// A `--param` value arrives as a string. Why: #2542.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn config_timeout_seconds_string_form_routes_into_the_container_paths_override_field() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 0);

    let seen: Arc<std::sync::Mutex<Option<DispatchOpts>>> = Arc::new(std::sync::Mutex::new(None));
    let captured = seen.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        *captured.lock().unwrap() = Some(opts);
        ok_result(envelope("stop", 10, 5, 1_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate",
        "timeout_seconds": "45"
    }));
    kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    let opts = seen.lock().unwrap().take().unwrap();
    assert_eq!(
        opts.timeout_override_seconds,
        Some(45),
        "the STRING form of config.timeout_seconds — the shape a `--param timeout_seconds=45` \
         launch actually produces — must route identically to the literal-integer form"
    );
}

/// `0` would be a deadline already past, an instant kill, not "unbounded". Why: #2542.
#[test]
fn config_timeout_seconds_zero_is_refused_at_config_parse_time() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "timeout_seconds": 0
    }));
    let err = UnitStepConfig::from_step(&step).expect_err("a 0 timeout_seconds must be refused");
    let msg = format!("{err:#}");
    assert!(msg.contains("must be >= 1"), "the floor is named: {msg}");
    assert!(msg.to_lowercase().contains("instant kill"), "the WHY is named, not just the rule: {msg}");
}

/// Why: #2542.
#[test]
fn config_timeout_seconds_zero_is_refused_in_its_string_form_too() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "timeout_seconds": "0"
    }));
    let err = UnitStepConfig::from_step(&step).expect_err("the string form's 0 must be refused identically");
    assert!(format!("{err:#}").contains("must be >= 1"), "{err:#}");
}

/// The value is named by its type only: it may be a pasted credential. Why: #3642.
#[test]
fn config_timeout_seconds_garbage_value_is_refused_by_name() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "timeout_seconds": "soon"
    }));
    let err = UnitStepConfig::from_step(&step).expect_err("a non-numeric timeout_seconds must be refused");
    let msg = format!("{err:#}");
    assert!(msg.contains("`config.timeout_seconds` must be"), "{msg}");
    assert!(msg.contains("non-negative integer"), "{msg}");
    assert!(msg.contains("got a string that does not fit"), "the offending value's type is named: {msg}");
    assert!(!msg.contains("soon"), "the value itself is never quoted: {msg}");
}

/// Why: #2595.
#[test]
fn config_timeout_seconds_unresolved_empty_template_reads_as_absent() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "timeout_seconds": ""
    }));
    let cfg = UnitStepConfig::from_step(&step).expect("an empty-string timeout_seconds must not be refused");
    assert_eq!(cfg.timeout_seconds, None, "an unresolved template must read as absent, not as an error");
}

#[test]
fn config_timeout_seconds_whitespace_only_template_reads_as_absent() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "timeout_seconds": "   "
    }));
    let cfg = UnitStepConfig::from_step(&step).expect("a whitespace-only timeout_seconds must not be refused");
    assert_eq!(cfg.timeout_seconds, None);
}

/// Why: #2454.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_thermal_stop_file_prevents_the_unit_from_dispatching() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));

    let stop_dir = home.path().join("crawl").join("fixture-ws");
    fs::create_dir_all(&stop_dir).unwrap();
    fs::write(stop_dir.join("STOP"), b"thermal-critical\n").unwrap();

    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = called.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        ok_result(envelope("stop", 100, 20, 5_000), PathBuf::new())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    assert!(
        !called.load(std::sync::atomic::Ordering::SeqCst),
        "the STOP file must stop the unit BEFORE dispatch — the dispatcher must never be called"
    );

    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .expect("a skipped unit is still a typed UnitOutcome, just an unrun one")
        .body;
    assert_eq!(parsed.result, THERMAL_STOP);
    assert_eq!(parsed.unit, "u-0001");
    assert_eq!(parsed.rule.as_deref(), Some("unnamed-predicate"));
    assert_eq!(parsed.findings, 0);
    assert!(
        parsed.reason.as_deref().unwrap_or_default().contains("thermal breaker"),
        "the reason must name the breaker so the run says WHY: {:?}",
        parsed.reason
    );
    let reason = parsed.reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains(&format!("rm {}", stop_dir.join("STOP").display())),
        "the reason must tell the operator how to get unstuck, by exact path: {reason:?}"
    );
}

/// Why: #2774.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_tier4_episode_limit_stop_is_not_reported_as_a_breaker_trip() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));

    let stop_dir = home.path().join("crawl").join("fixture-ws");
    fs::create_dir_all(&stop_dir).unwrap();
    // Exactly what `ThermalGovernor`'s tier-4 hold writes.
    fs::write(
        stop_dir.join("STOP"),
        format!(
            "{} mission={MISSION}\n",
            darkmux_crew::thermal_governor::STOP_FILE_REASON_EPISODE_LIMIT
        ),
    )
    .unwrap();

    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = called.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        ok_result(envelope("stop", 100, 20, 5_000), PathBuf::new())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    assert!(
        !called.load(std::sync::atomic::Ordering::SeqCst),
        "a tier-4 hold still stops the unit - only the DESCRIPTION changes"
    );

    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;
    assert_eq!(parsed.result, THERMAL_STOP);
    let reason = parsed.reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("episode-count hold"),
        "the run artifact must say what actually happened: {reason:?}"
    );
    assert!(
        !reason.contains("breaker"),
        "...and must not call a count-based escalation a breaker trip on a machine that never \
         reported `critical`: {reason:?}"
    );
    assert!(
        reason.contains(&format!("rm {}", stop_dir.join("STOP").display())),
        "the reason must still tell the operator how to get unstuck: {reason:?}"
    );
}

/// Nothing deletes the file, so presence alone would block every later crawl. Why: #2473.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_stop_file_from_a_previous_mission_does_not_block_this_one() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 1);

    let stop_dir = home.path().join("crawl").join("fixture-ws");
    fs::create_dir_all(&stop_dir).unwrap();
    // What a breaker that knows its mission writes.
    fs::write(stop_dir.join("STOP"), b"thermal-critical mission=crawl-an-older-run
").unwrap();

    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = called.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        ok_result(envelope("stop", 100, 20, 5_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    assert!(
        called.load(std::sync::atomic::Ordering::SeqCst),
        "a STOP file from a PREVIOUS mission must not refuse this run — otherwise one thermal \
         event bricks the workspace forever, since nothing ever removes the file"
    );
    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;
    assert_eq!(parsed.result, "stop");
}

/// Keeps "ignore a foreign mission's stop" from becoming "ignore every stop". Why: #2473.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_stop_file_naming_this_mission_still_stops_it() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));

    let stop_dir = home.path().join("crawl").join("fixture-ws");
    fs::create_dir_all(&stop_dir).unwrap();
    fs::write(stop_dir.join("STOP"), format!("thermal-critical mission={MISSION}\n")).unwrap();

    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = called.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        ok_result(envelope("stop", 100, 20, 5_000), PathBuf::new())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    assert!(
        !called.load(std::sync::atomic::Ordering::SeqCst),
        "this mission's own breaker must still stop its remaining units"
    );
    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;
    assert_eq!(parsed.result, THERMAL_STOP);
}

/// Why: #2454.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn no_thermal_stop_file_dispatches_normally() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 1);

    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = called.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        ok_result(envelope("stop", 100, 20, 5_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    assert!(called.load(std::sync::atomic::Ordering::SeqCst), "no STOP file present — the unit must dispatch");
    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;
    assert_eq!(parsed.result, "stop");
    assert_eq!(parsed.findings, 1);
}

/// The stub repeats the real dispatch's own collision check on its out dir. Why: #2360.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn two_rules_growing_unit_u_0001_do_not_collide_on_disk() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);

    let ws_a = TempDir::new().unwrap();
    let ws_b = TempDir::new().unwrap();
    let plan_a = write_plan(ws_a.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let plan_b = write_plan(ws_b.path(), "swallowed-error", "u-0001", &"b".repeat(40));

    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|opts: DispatchOpts| {
        let dir = opts.host_out.clone().expect("dispatch.unit always names its host_out");
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!(
                    "darkmux dispatch: caller-provided out-dir already exists — refusing to \
                     reuse it: {}",
                    dir.display()
                );
            }
            Err(e) => return Err(e.into()),
        }
        let rt = dir.join(".darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        let rule = opts
            .record_context
            .as_ref()
            .and_then(|c| match &c.rule {
                Some(darkmux_flow::payload::RuleRef::One(id)) => Some(id.as_str()),
                _ => None,
            })
            .unwrap_or("unknown")
            .to_string();
        fs::write(
            rt.join("findings.jsonl"),
            format!(
                "{{\"file\":\"/workspace/app/src/a.ts\",\"line\":1,\"pattern\":\"{rule}\",\"evidence\":\"e\",\"why\":\"w\"}}\n"
            ),
        )
        .unwrap();
        Ok(DispatchResult {
            exit_code: 0,
            stdout: envelope("stop", 10, 5, 100),
            stderr: String::new(),
            session_id: opts.session,
            runtimes: Default::default(),
            execution: None,
            out_dir: Some(dir),
            trajectory: Some(TrajectoryFold::default()),
            recorded: None,
        })
    }));

    let step_a = unit_step(serde_json::json!({
        "plan": plan_a.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let step_b = unit_step(serde_json::json!({
        "plan": plan_b.to_string_lossy(), "unit": "u-0001", "rule": "swallowed-error"
    }));

    let outcome_a =
        kind.run(&step_a, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).expect("the first rule's unit is first to the dir");
    let outcome_b = kind
        .run(&step_b, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap()))
        .expect("a second rule naming the same unit id must get its OWN on-disk home (#2360)");

    let a = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome_a.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;
    let b = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome_b.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;
    assert_eq!(a.result, "stop");
    assert_eq!(b.result, "stop");
    assert_ne!(a.out_dir, b.out_dir, "each rule's unit must own a distinct out dir");
    assert!(a.out_dir.contains("unnamed-predicate"), "{}", a.out_dir);
    assert!(b.out_dir.contains("swallowed-error"), "{}", b.out_dir);

    let missions_dir = darkmux_crew::loader::missions_dir().join(MISSION);
    let findings_a =
        fs::read_to_string(missions_dir.join("unnamed-predicate.u-0001.findings.jsonl")).expect("rule A's findings");
    let findings_b =
        fs::read_to_string(missions_dir.join("swallowed-error.u-0001.findings.jsonl")).expect("rule B's findings");
    assert!(findings_a.contains("unnamed-predicate"));
    assert!(findings_b.contains("swallowed-error"));
}

/// Why: #2360.
#[test]
fn unit_rule_dir_refuses_when_nothing_names_a_rule() {
    let err = unit_rule_dir(None, &[]).expect_err("no declared rule and no plan rule id must refuse");
    assert!(err.to_string().contains("could not resolve a rule"), "{err:#}");
}

/// Why: #2360.
#[test]
fn unit_rule_dir_refuses_a_path_traversal_shaped_rule_id() {
    let err = unit_rule_dir(Some("../x"), &["../x".to_string()])
        .expect_err("a rule id shaped like a path traversal must be refused, not joined onto a path");
    assert!(err.to_string().contains("not a safe path component"), "{err:#}");
}

/// Why: #2357.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn draws_dispatches_the_unit_n_times_and_dedups_matching_finding_refs() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let draw1_dir = TempDir::new().unwrap();
    let draw2_dir = TempDir::new().unwrap();
    let out1 = seeded_out_dir(draw1_dir.path(), 1);
    let out2 = seeded_out_dir(draw2_dir.path(), 1);

    let calls: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = calls.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        let n = {
            let mut c = captured.lock().unwrap();
            c.push(Some(opts.session.wire()));
            c.len()
        };
        let out = if n == 1 { out1.clone() } else { out2.clone() };
        ok_result(envelope("stop", 50, 10, 1_000), out)
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate", "draws": 2
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;

    let seen = calls.lock().unwrap();
    assert_eq!(seen.len(), 2, "draws: 2 must dispatch exactly twice");
    assert_ne!(
        seen[0], seen[1],
        "two draws must never share a session id — the finding store addresses by <session>/<seq>"
    );
    assert_eq!(seen[0].as_deref(), Some(unit_session("unnamed-predicate", "u-0001").as_str()), "draw 0 is unchanged");

    assert_eq!(parsed.findings, 2, "the RAW total across both draws — every finding the store holds");
    assert_eq!(
        parsed.finding_refs.len(),
        1,
        "both draws reported the same (rule, file, line) — dedup collapses them to one: {:?}",
        parsed.finding_refs
    );
    assert_eq!(parsed.wall_ms, 2_000, "wall_ms sums across draws");
    assert_eq!(parsed.prompt_tokens, 100);

    // The only check that the second draw's file is named by rule. Why: #2360.
    let draw2_findings = fs::read_to_string(
        darkmux_crew::loader::missions_dir().join(MISSION).join("unnamed-predicate.u-0001.findings.jsonl.d2"),
    )
    .expect("draw 1's readback file must be rule-namespaced");
    assert!(draw2_findings.contains("unnamed-predicate"), "{draw2_findings}");
}

/// Why: #3763.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME
fn an_abort_of_its_phase_starts_no_further_draw_and_ends_the_unit_interrupted() {
    for draw_fails in [false, true] {
        let home = TempDir::new().unwrap();
        let _g = HomeGuard::set(home.path());
        save_phase(PHASE, MISSION);
        let ws = TempDir::new().unwrap();
        let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
        let out = seeded_out_dir(ws.path(), 1);
        let calls = Arc::new(std::sync::Mutex::new(0usize));
        let captured = calls.clone();
        let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
            *captured.lock().unwrap() += 1;
            darkmux_crew::lifecycle::phase_abort(PHASE).unwrap();
            anyhow::ensure!(!draw_fails, "the dispatch was stopped");
            ok_result(envelope("stop", 50, 10, 1_000), out.clone())
        }));
        let step = unit_step(serde_json::json!({
            "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate", "draws": 3
        }));
        let run = darkmux_types::session_id::RunId::mission(MISSION).unwrap();
        let ctx = darkmux_crew::step_kinds::StepRunCtx::solo(run.clone());
        let result = darkmux_crew::step_stop::within(&run, PHASE, || kind.run(&step, &unit_task(), &BTreeMap::new(), &ctx));
        assert_eq!(*calls.lock().unwrap(), 1, "draw fails: {draw_fails}: no draw may start after the abort");
        let err = format!("{:#}", result.expect_err("a unit the abort cut short never ends complete"));
        assert!(err.contains(INTERRUPTED_MARKER), "draw fails: {draw_fails}: the summary reads it interrupted: {err}");
        assert!(draw_fails || err.contains("`darkmux mission abort --phase`"), "{err}");
    }
}

/// Why: #3646.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME; raises the process-wide interrupt flag
fn a_stop_during_a_clean_draw_starts_no_further_draw() {
    // (#3100) It raises the process-wide interrupt flag.
    darkmux_types::run_in_own_process!();
    darkmux_types::interrupt::reset_for_test();
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 1);
    let calls = Arc::new(std::sync::Mutex::new(0usize));
    let captured = calls.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        *captured.lock().unwrap() += 1;
        darkmux_types::interrupt::raise_for_test();
        ok_result(envelope("stop", 50, 10, 1_000), out.clone())
    }));
    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate", "draws": 3
    }));
    let ctx = darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap());
    let result = kind.run(&step, &unit_task(), &BTreeMap::new(), &ctx);
    darkmux_types::interrupt::reset_for_test();
    assert_eq!(*calls.lock().unwrap(), 1, "no draw may start after the stop");
    let err = format!("{:#}", result.expect_err("a unit the stop cut short ends stopped, never complete"));
    assert!(err.contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{err}");
    assert!(err.contains(INTERRUPTED_MARKER), "the summary reads it interrupted: {err}");
    assert!(err.contains("1 of 3 draw(s)") && err.contains("\"findings\":1"), "{err}");
}

/// Why: #2357.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn draws_defaults_to_exactly_one_dispatch() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 1);

    let calls: Arc<std::sync::Mutex<usize>> = Arc::new(std::sync::Mutex::new(0));
    let captured = calls.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        *captured.lock().unwrap() += 1;
        ok_result(envelope("stop", 50, 10, 1_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    assert_eq!(*calls.lock().unwrap(), 1);
}

/// Why: #2310.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_task_naming_a_different_role_dispatches_as_that_role_and_stamps_its_confirm_form() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "swallowed-error", "u-0001", &"b".repeat(40));
    let out = seeded_out_dir(ws.path(), 1);

    let seen: Arc<std::sync::Mutex<Option<DispatchOpts>>> = Arc::new(std::sync::Mutex::new(None));
    let captured = seen.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        *captured.lock().unwrap() = Some(opts);
        ok_result(envelope("stop", 50, 10, 2_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "swallowed-error"
    }));
    let mut task = unit_task();
    task.role_id = Some("reviewer".to_string());
    kind.run(&step, &task, &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    let opts = seen.lock().unwrap().take().unwrap();
    assert_eq!(opts.role_id, "reviewer", "the Task's own role_id, not the hardcoded default");
    let ctx = opts.record_context.expect("provenance the runtime cannot know");
    assert_eq!(
        ctx.confirm.as_deref(),
        Some("mod"),
        "swallowed-error's built-in confirm form, stamped from the resolved rule: {ctx:?}"
    );
}

/// Why: #2310.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn an_intent_file_in_config_lands_in_the_dispatched_message() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "intent-vs-diff", "u-0001", &"c".repeat(40));
    let out = seeded_out_dir(ws.path(), 0);
    let intent_file = ws.path().join("intent.txt");
    const INTENT_MARKER: &str = "PR-INTENT-MARKER: fix the off-by-one in the pagination cursor";
    fs::write(&intent_file, INTENT_MARKER).unwrap();

    let seen: Arc<std::sync::Mutex<Option<DispatchOpts>>> = Arc::new(std::sync::Mutex::new(None));
    let captured = seen.clone();
    let out_for_dispatch = out.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        *captured.lock().unwrap() = Some(opts);
        ok_result(envelope("stop", 50, 10, 2_000), out_for_dispatch.clone())
    }));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "intent-vs-diff",
        "intent_file": intent_file.to_string_lossy()
    }));
    kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();

    let opts = seen.lock().unwrap().take().unwrap();
    assert!(
        opts.message.contains(INTENT_MARKER),
        "the dispatched message must carry the intent file's text: {}",
        opts.message
    );
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn max_turns_is_a_bound_not_a_failure_and_the_step_still_completes() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"b".repeat(40));
    let out = seeded_out_dir(ws.path(), 0);
    let kind =
        DispatchUnitStepKind::with_dispatch(Arc::new(move |_| ok_result(envelope("max_turns", 10, 5, 900), out.clone())));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;
    assert_eq!(parsed.result, "unit_budget_exhausted", "a BOUND, never `error`");
}

/// Why: #3039.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_budget_exhausted_unit_completes_degraded_and_a_stop_does_not() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"e".repeat(40));
    for (result, want_degraded) in [("max_turns", true), ("stop", false)] {
        let out = seeded_out_dir(ws.path(), 0);
        let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_| ok_result(envelope(result, 10, 5, 900), out.clone())));
        let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
        let outcome = kind
            .run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap()))
            .unwrap();
        assert_eq!(outcome.degraded.is_some(), want_degraded, "result={result}: {:?}", outcome.degraded);
        if want_degraded {
            let reason = outcome.degraded.unwrap();
            assert!(reason.contains("u-0001") && reason.contains("budget"), "{reason}");
        }
    }
}

/// Why: #3039.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_with_any_draw_cut_at_its_bound_is_degraded_in_either_order() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"f".repeat(40));
    for order in [["max_turns", "stop"], ["stop", "max_turns"]] {
        let out = seeded_out_dir(ws.path(), 0);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ok_result(envelope(order[n], 10, 5, 900), out.clone())
        }));
        let step = unit_step(serde_json::json!({
            "plan": plan.to_string_lossy(), "unit": "u-0001", "draws": 2
        }));
        let outcome = kind
            .run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap()))
            .unwrap();
        assert!(outcome.degraded.is_some(), "draws {order:?}: a cut draw must degrade the unit");
        let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
            .unwrap()
            .body;
        assert_eq!(parsed.result, UNIT_BUDGET_EXHAUSTED, "draws {order:?}");
    }
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_no_progress_tail_ends_a_clean_stop_as_budget_exhausted() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"c".repeat(40));
    let out = seeded_out_dir(ws.path(), 0);
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_| {
        ok_result_with(envelope("stop", 1, 1, 10), out.clone(), fold_of(&idle_turns(4)))
    }));
    // Four idle turns fill a window of 3 and not one of 5.
    for (n, want) in [(3u64, "unit_budget_exhausted"), (5, "stop")] {
        let step = unit_step(serde_json::json!({
            "plan": plan.to_string_lossy(), "unit": "u-0001", "no_progress_turns": n
        }));
        let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
        let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
            .unwrap()
            .body;
        assert_eq!(parsed.result, want, "no_progress_turns={n}");
    }
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_dispatch_error_fails_the_step_naming_the_unit() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"d".repeat(40));
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("container refused"))));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(err.contains("u-0001") && err.contains("container refused"), "{err}");
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_the_plan_does_not_hold_is_refused_before_any_dispatch() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"e".repeat(40));
    let dispatched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = dispatched.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Err(anyhow!("unreachable"))
    }));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-9999" }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(err.contains("u-9999") && err.contains("no unit"), "{err}");
    assert!(!dispatched.load(std::sync::atomic::Ordering::SeqCst), "nothing dispatched");
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_step_whose_rule_disagrees_with_the_plan_is_refused() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"f".repeat(40));
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("unreachable"))));
    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "swallowed-error"
    }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(err.contains("swallowed-error") && err.contains("disagree"), "{err}");
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn an_empty_sha_is_refused_rather_than_stamped_onto_findings() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", "");
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("unreachable"))));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(err.contains("empty sha") && err.contains("unversioned"), "{err}");
}

/// Why: #3188.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_whose_tree_holds_a_different_sha_than_its_plan_is_refused() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let planned = "a".repeat(40);
    let actual = "b".repeat(40);
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &planned);
    point_head_at(&ws.path().join("tree").join("app"), &actual);
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("dispatched against the wrong tree"))));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(!err.contains("dispatched against the wrong tree"), "the unit must refuse before dispatching: {err}");
    assert!(err.contains(&planned) && err.contains(&actual), "the refusal must name both shas: {err}");
}

/// Why: #3188.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_whose_sibling_tree_holds_a_different_sha_is_refused() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let lib_planned = "c".repeat(40);
    let plan =
        write_plan_with_sources(ws.path(), "unnamed-predicate", "u-0001", &[("app", &"a".repeat(40)), ("lib", &lib_planned)]);
    point_head_at(&ws.path().join("tree").join("lib"), &"d".repeat(40));
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("dispatched against the wrong tree"))));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(!err.contains("dispatched against the wrong tree"), "the unit must refuse before dispatching: {err}");
    assert!(err.contains("`lib`") && err.contains(&lib_planned), "the refusal must name the sibling: {err}");
}

/// Why: #3188.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_whose_tree_is_not_a_checkout_is_refused() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    fs::remove_dir_all(ws.path().join("tree").join("app").join(".git")).unwrap();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("dispatched against the wrong tree"))));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(!err.contains("dispatched against the wrong tree"), "the unit must refuse before dispatching: {err}");
    assert!(err.contains("no checkout"), "{err}");
}

#[test]
fn a_missing_required_field_is_refused_by_name() {
    let err = UnitStepConfig::from_step(&unit_step(serde_json::json!({ "unit": "u-1" }))).unwrap_err();
    assert!(format!("{err}").contains("config.plan"), "{err}");
    let err = UnitStepConfig::from_step(&unit_step(serde_json::json!({ "plan": "/p.json" }))).unwrap_err();
    assert!(format!("{err}").contains("config.unit"), "{err}");
}

#[test]
fn the_turn_ceiling_floors_clamps_and_scales_with_the_units_own_site_count() {
    let unit = |sites: usize| Unit::Site {
        id: "u".into(),
        rule: "r".into(),
        source: "app".into(),
        sites: (0..sites).map(|i| Site { file: "a.ts".into(), line: i + 1, start: 1, end: 2, hits: vec![i + 1] }).collect(),
        est_tokens: 1,
    };
    assert_eq!(default_unit_max_turns(&unit(1)), MIN_UNIT_MAX_TURNS, "floor");
    assert_eq!(default_unit_max_turns(&unit(6)), 18, "TURNS_PER_SITE per site");
    assert_eq!(default_unit_max_turns(&unit(500)), MAX_UNIT_MAX_TURNS, "ceiling");
}

/// Why: #2301, #2312.
#[test]
fn every_port_label_is_the_wrapper_kind_it_names() {
    use crate::crawl::plan_step::CrawlPlanStepKind;
    let labels = |ports: &[darkmux_crew::step_kinds::Port]| -> Vec<&'static str> {
        ports.iter().map(|p| p.name).collect()
    };
    assert_eq!(labels(CrawlPlanStepKind.provides()), vec![darkmux_crew::step_output::labels::PLAN]);
    assert!(CrawlPlanStepKind.requires().is_empty(), "the plan reads no step output");

    let unit = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("unused"))));
    assert_eq!(labels(unit.requires()), vec![darkmux_crew::step_output::labels::PLAN]);
    assert_eq!(labels(unit.provides()), vec![darkmux_crew::step_output::labels::UNIT_OUTCOME]);

    assert!(DispatchSummaryStepKind.requires().is_empty(), "the summary folds step records, it is not wired to a producer");
    assert_eq!(labels(DispatchSummaryStepKind.provides()), vec![darkmux_crew::step_output::labels::SUMMARY]);

    assert_eq!(darkmux_crew::step_output::labels::PLAN, "plan.sites");
    assert_eq!(darkmux_crew::step_output::labels::UNIT_OUTCOME, "dispatch.unit");
    assert_eq!(darkmux_crew::step_output::labels::SUMMARY, "dispatch.summary");
}

#[test]
fn the_kinds_register_beside_the_builtins() {
    let registry = StepKindRegistry::with_builtins();
    crate::crawl::plan_step::register_crawl_kinds(&registry).unwrap();
    let ids = registry.ids();
    for want in [DISPATCH_UNIT_KIND, DISPATCH_SUMMARY_KIND] {
        assert!(ids.iter().any(|id| id == want), "{want} missing from {ids:?}");
    }
}


fn save_unit_step(mission: &str, phase: &str, id: &str, status: NodeStatus, output: Option<&str>) {
    darkmux_crew::lifecycle::save_step(
        mission,
        phase,
        &Step {
            id: id.into(),
            task_id: format!("{id}-task"),
            kind: DISPATCH_UNIT_KIND.into(),
            gate: None,
            status,
            config: serde_json::json!({}),
            started_ts: None,
            completed_ts: None,
            output: output.map(String::from),
            stop_reason: None,
        },
    )
    .unwrap();
}

fn outcome_json(unit: &str, result: &str, findings: u64, tokens: u64, wall_ms: u64) -> String {
    darkmux_crew::step_output::Output::wrap(
        darkmux_crew::step_output::labels::UNIT_OUTCOME,
        UnitOutcome {
        schema_version: UNIT_OUTCOME_SCHEMA_VERSION.into(),
        unit: unit.into(),
        rule: Some("unnamed-predicate".into()),
        source: "app".into(),
        result: result.into(),
        findings,
        findings_rejected: 0,
        wall_ms,
        prompt_tokens: tokens,
        completion_tokens: tokens,
        model: Some("m-1".into()),
        out_dir: "/out".into(),
        rules: vec!["unnamed-predicate".into()],
        workspace: "fixture-ws".into(),
        sha: "a".repeat(40),
        rest_ms: 0,
            reason: None,
            detections: None,
            host: None,
            finding_refs: Vec::new(),
        },
        darkmux_crew::step_output::Producer::default(),
    )
    .to_output_string()
    .unwrap()
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn the_summary_totals_every_unit_and_keeps_the_retired_launchers_payload_keys() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 3, 100, 3_600_000)));
    save_unit_step(
        MISSION,
        PHASE,
        "u2",
        NodeStatus::Complete,
        Some(&outcome_json("u-0002", "unit_budget_exhausted", 0, 50, 0)),
    );
    // The scheduler's real shape: a failing kind's error text, never `None`. Why: #2313.
    save_unit_step(
        MISSION,
        PHASE,
        "u3",
        NodeStatus::Error,
        Some("`dispatch.unit`: unit `u-0003` ended `timeout`: dispatch ended `timeout`"),
    );

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_completed, 1);
    assert_eq!(s.units_budget_exhausted, 1);
    assert_eq!(s.units_errored, 1, "a step with no output is an honest error row");
    assert_eq!(s.findings, 3);
    assert_eq!(s.prompt_tokens, 150);
    assert_eq!(s.completion_tokens, 150);
    assert_eq!(s.wall_ms, 3_600_000);
    assert_eq!(s.tokens_per_hour, 300, "300 tokens over exactly one hour");
    assert_eq!(s.stopped_by, "error");
    assert_eq!(s.model.as_deref(), Some("m-1"));
    assert_eq!(s.units_skipped, 0);
    assert_eq!(s.mission_id, MISSION);
    assert_eq!(s.units.len(), 3);
    let errored = s.units.iter().find(|u| u.result == "error").expect("the errored unit has a row");
    assert!(
        errored.reason.as_deref().is_some_and(|r| r.contains("timeout")),
        "the scheduler's error text is carried as the row's reason: {errored:?}"
    );
}

/// Why: #2454.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_thermal_stop_gets_its_own_bucket_and_names_the_run_without_hiding_the_error_count() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 1, 100, 1_000)));
    save_unit_step(
        MISSION,
        PHASE,
        "u2",
        NodeStatus::Error,
        Some("`dispatch.unit`: unit `u-0002` ended `timeout`: dispatch ended `timeout`"),
    );
    save_unit_step(MISSION, PHASE, "u3", NodeStatus::Complete, Some(&outcome_json("u-0003", THERMAL_STOP, 0, 0, 0)));
    save_unit_step(MISSION, PHASE, "u4", NodeStatus::Complete, Some(&outcome_json("u-0004", THERMAL_STOP, 0, 0, 0)));

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_skipped, 2, "the two never-dispatched units are their own bucket");
    assert_eq!(s.units_errored, 1, "and are NOT folded into the error count — nothing broke");
    assert_eq!(s.units_completed, 1);
    assert_eq!(
        s.stopped_by, "thermal",
        "the breaker is what ended the run, so it is what `stopped_by` names — even with an \
         earlier error present"
    );
}

/// The control: a bug that named a stop on every run would pass its neighbors. Why: #2569.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_clean_run_still_reads_done() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 1, 100, 1_000)));
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Complete, Some(&outcome_json("u-0002", "stop", 2, 200, 2_000)));

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_skipped, 0);
    assert_eq!(s.units_errored, 0);
    assert_eq!(s.units_interrupted, 0);
    assert_eq!(s.stopped_by, "done", "nothing stopped this run early — it must read as a clean finish");
}

/// Why: #2569.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn an_interrupted_run_is_named_not_read_as_done() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 1, 100, 1_000)));
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Abandoned, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_interrupted, 1, "the abandoned step landed in its own bucket");
    assert_eq!(s.units_errored, 0, "an abandoned unit is not folded into the error count");
    assert_eq!(
        s.stopped_by, "interrupted",
        "the operator stopped this run — it must not read as a clean finish"
    );
}

/// Why: #2569.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn an_interrupt_outranks_an_earlier_error_the_same_way_thermal_does() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(
        MISSION,
        PHASE,
        "u1",
        NodeStatus::Error,
        Some("`dispatch.unit`: unit `u-0001` ended `timeout`: dispatch ended `timeout`"),
    );
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Abandoned, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_errored, 1);
    assert_eq!(s.units_interrupted, 1);
    assert_eq!(
        s.stopped_by, "interrupted",
        "the interrupt is what ended the run; the earlier error did not"
    );
}

/// Why: #2569.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn thermal_still_outranks_an_interrupt_alongside_it() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", THERMAL_STOP, 0, 0, 0)));
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Abandoned, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_skipped, 1);
    assert_eq!(s.units_interrupted, 1);
    assert_eq!(
        s.stopped_by, "thermal",
        "the breaker outranks an interrupt that happened alongside it"
    );
}

/// No `..`: a new counter must fail to compile here until someone decides whether `stopped_by` reads it.
/// Why: #2569.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn every_terminal_state_counter_on_the_summary_is_accounted_for_in_stopped_by() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 0, 0, 0)));
    let s = summarize_mission(MISSION).unwrap();

    let CrawlSummary {
        schema_version: _,
        mission_id: _,
        workspace: _,
        units_in_plan: _,
        units_selected: _,
        // Consulted: behind thermal, ahead of interrupted. Why: #2603.
        units_not_run: _,
        // Not a stop cause.
        units_completed: _,
        // Consulted: the lowest-ranked stop cause.
        units_errored: _,
        // Consulted. Why: #2569.
        units_interrupted: _,
        // Not consulted: one unit out of budget does not end the run. Why: #2193.
        units_budget_exhausted: _,
        // Consulted: the highest-ranked stop cause. Why: #2454.
        units_skipped: _,
        findings: _,
        prompt_tokens: _,
        completion_tokens: _,
        wall_ms: _,
        tokens_per_hour: _,
        stopped_by: _,
        est_tokens: _,
        model: _,
        profile: _,
        sources: _,
        units: _,
        finding_refs: _,
        plans_errored: _,
    } = s;
}

/// Why: #2573.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_still_pending_unit_is_named_not_run_not_folded_into_errored() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let run_dir = darkmux_crew::loader::missions_dir().join(MISSION);
    fs::create_dir_all(run_dir.join("plan")).unwrap();
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    fs::copy(&plan, run_dir.join("plan").join("unnamed-predicate.json")).unwrap();
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Running, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_in_plan, 1);
    assert_eq!(s.units_not_run, 1, "the pending unit's row is counted by name, not lost to subtraction");
    assert_eq!(s.units_errored, 0, "a unit that never ran is not folded into the error count");
    assert_eq!(
        s.stopped_by, "not_run",
        "a truncated run must not read as either a clean finish or a genuine failure"
    );
}

/// Why: #2573.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_the_plan_named_with_no_step_ever_grown_also_counts_as_not_run() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let run_dir = darkmux_crew::loader::missions_dir().join(MISSION);
    fs::create_dir_all(run_dir.join("plan")).unwrap();
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    fs::copy(&plan, run_dir.join("plan").join("unnamed-predicate.json")).unwrap();

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_in_plan, 1);
    assert_eq!(s.units.len(), 0, "no row exists for the ungrown unit");
    assert_eq!(s.units_not_run, 1, "counted via plan-minus-rows, disjoint from a named row");
    assert_eq!(s.stopped_by, "not_run");
}

/// Why: #2603.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_completed_steps_empty_row_does_not_outrank_a_genuine_interrupt() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, None);
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Abandoned, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_not_run, 0, "a completed step's empty row is not a never-ran unit");
    assert_eq!(s.units_interrupted, 1);
    assert_eq!(s.units_errored, 1, "the completed-but-empty row lands where it did before #2573");
    assert_eq!(
        s.stopped_by, "interrupted",
        "a step that completed must not hide a genuine, attributed operator abort"
    );
    let empty_row = s.units.iter().find(|u| u.unit == "u1").expect("the completed step has a row");
    assert_eq!(empty_row.result, "empty", "named distinctly from `not_run` — it did run");
}

/// Why: #2603.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn not_run_outranks_an_earlier_error() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(
        MISSION,
        PHASE,
        "u1",
        NodeStatus::Error,
        Some("`dispatch.unit`: unit `u-0001` ended `timeout`: dispatch ended `timeout`"),
    );
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Running, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_errored, 1);
    assert_eq!(s.units_not_run, 1);
    assert_eq!(
        s.stopped_by, "not_run",
        "the never-ran unit is the more honest headline than an earlier error"
    );
}

/// Why: #2603.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn not_run_outranks_an_interrupt_alongside_it() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Abandoned, None);
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Planned, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_interrupted, 1);
    assert_eq!(s.units_not_run, 1);
    assert_eq!(
        s.stopped_by, "not_run",
        "reconciliation losing the race is a more honest headline than a partial interrupt"
    );
}

/// Why: #2603.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn thermal_still_outranks_a_not_run_unit_alongside_it() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", THERMAL_STOP, 0, 0, 0)));
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Running, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_skipped, 1);
    assert_eq!(s.units_not_run, 1);
    assert_eq!(s.stopped_by, "thermal", "the breaker outranks a not-run unit alongside it");
}

/// Why: #2603.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn eight_units_covering_every_outcome_reconcile_exactly_to_the_plan_total() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let run_dir = darkmux_crew::loader::missions_dir().join(MISSION);
    fs::create_dir_all(run_dir.join("plan")).unwrap();
    let ws = TempDir::new().unwrap();
    // The eighth rule, `r8`, never gets a step.
    for (i, rule) in ["r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8"].iter().enumerate() {
        let plan = write_plan(ws.path(), rule, &format!("u-000{}", i + 1), &"a".repeat(40));
        fs::copy(&plan, run_dir.join("plan").join(format!("{rule}.json"))).unwrap();
    }

    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 1, 10, 10)));
    save_unit_step(MISSION, PHASE, "u2", NodeStatus::Complete, Some(&outcome_json("u-0002", "stop", 2, 20, 20)));
    save_unit_step(
        MISSION,
        PHASE,
        "u3",
        NodeStatus::Complete,
        Some(&outcome_json("u-0003", UNIT_BUDGET_EXHAUSTED, 0, 5, 5)),
    );
    save_unit_step(
        MISSION,
        PHASE,
        "u4",
        NodeStatus::Error,
        Some("`dispatch.unit`: unit `u-0004` ended `error`: container refused"),
    );
    save_unit_step(MISSION, PHASE, "u5", NodeStatus::Abandoned, None);
    save_unit_step(MISSION, PHASE, "u6", NodeStatus::Complete, Some(&outcome_json("u-0006", THERMAL_STOP, 0, 0, 0)));
    save_unit_step(MISSION, PHASE, "u7", NodeStatus::Running, None);

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_in_plan, 8);
    assert_eq!(s.units_completed, 2);
    assert_eq!(s.units_budget_exhausted, 1);
    assert_eq!(s.units_errored, 1);
    assert_eq!(s.units_interrupted, 1);
    assert_eq!(s.units_skipped, 1);
    assert_eq!(s.units_not_run, 2, "one named `not_run` row plus one unit never grown at all");
    let reconciled = s.units_completed
        + s.units_budget_exhausted
        + s.units_errored
        + s.units_interrupted
        + s.units_skipped
        + s.units_not_run;
    assert_eq!(
        reconciled, s.units_in_plan,
        "every bucket, summed, must land exactly on the plan total when every planned unit got at \
         most one row — no unit double-counted or dropped. (This is NOT a general invariant: it \
         holds only under that one-row-per-planned-unit correspondence. See \
         `an_unreadable_plan_file_breaks_the_one_row_per_unit_correspondence_and_the_sum_over_counts` \
         for the case where it doesn't.)"
    );
    assert_eq!(s.stopped_by, "thermal", "the breaker still wins the naming even with every other bucket populated");

    // The counts alone would hold if two buckets swapped a row, so pin which unit landed where. Why: #2603.
    assert_eq!(s.units.len(), 7, "u8 never got a step grown for it at all, so it has no row");
    let by_unit = |id: &str| s.units.iter().find(|u| u.unit == id).unwrap_or_else(|| panic!("no row for unit {id}"));
    assert_eq!(by_unit("u-0001").result, "stop");
    assert_eq!(by_unit("u-0002").result, "stop");
    assert_eq!(by_unit("u-0003").result, UNIT_BUDGET_EXHAUSTED);
    // These rows never recorded an outcome, so `errored_row` names them by step id.
    assert_eq!(by_unit("u4").result, "error", "the errored step, not swapped with the abandoned one");
    assert_eq!(by_unit("u5").result, "interrupted", "the abandoned step, not swapped with the errored one");
    assert_eq!(by_unit("u-0006").result, THERMAL_STOP);
    assert_eq!(by_unit("u7").result, "not_run");
}

/// A known gap, not a guarantee: an unparseable plan file is skipped, so the buckets can sum past
/// `units_in_plan`. Why: #2603.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn an_unreadable_plan_file_breaks_the_one_row_per_unit_correspondence_and_the_sum_over_counts() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let run_dir = darkmux_crew::loader::missions_dir().join(MISSION);
    fs::create_dir_all(run_dir.join("plan")).unwrap();
    fs::write(run_dir.join("plan").join("r1.json"), "not valid json").unwrap();
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 1, 10, 10)));

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_in_plan, 0, "the unreadable plan file contributed nothing to the plan total");
    assert_eq!(s.units_completed, 1, "the step's own row still exists and is still counted correctly");
    assert_eq!(s.units_not_run, 0, "saturating_sub floors at zero rather than going negative");
    let reconciled = s.units_completed
        + s.units_budget_exhausted
        + s.units_errored
        + s.units_interrupted
        + s.units_skipped
        + s.units_not_run;
    assert!(
        reconciled > s.units_in_plan,
        "the sum ({reconciled}) exceeds the plan total ({}) — the partition invariant does not hold \
         here, by construction, because the row-per-unit correspondence itself is broken",
        s.units_in_plan
    );
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn an_errored_unit_never_refuses_the_whole_summary() {
    // Why: #2313.
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 2, 10, 10)));
    let mut errored = Step {
        id: "u2".into(),
        task_id: "u2-task".into(),
        kind: DISPATCH_UNIT_KIND.into(),
        gate: None,
        status: NodeStatus::Error,
        config: serde_json::json!({"unit": "u-0002", "rule": "swallowed-error"}),
        started_ts: None,
        completed_ts: None,
        output: Some("`dispatch.unit`: unit `u-0002` ended `error`: container refused".into()),
        stop_reason: None,
    };
    darkmux_crew::lifecycle::save_step(MISSION, PHASE, &errored).unwrap();

    let s = summarize_mission(MISSION).expect("one errored unit must not refuse the run's summary");
    assert_eq!(s.units_completed, 1);
    assert_eq!(s.units_errored, 1);
    assert_eq!(s.findings, 2, "the good unit's numbers still count");
    assert_eq!(s.stopped_by, "error");
    let row = s.units.iter().find(|u| u.result == "error").unwrap();
    assert_eq!(row.unit, "u-0002", "the row names the UNIT (from config), not the step id");
    assert_eq!(row.rule.as_deref(), Some("swallowed-error"));
    assert!(row.reason.as_deref().is_some_and(|r| r.contains("container refused")), "{row:?}");

    errored.id = "u3".into();
    errored.task_id = "u3-task".into();
    errored.status = NodeStatus::Running;
    errored.output = None;
    errored.config = serde_json::json!({"unit": "u-0003"});
    darkmux_crew::lifecycle::save_step(MISSION, PHASE, &errored).unwrap();
    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units.iter().filter(|u| u.result == "not_run").count(), 1);
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_malformed_unit_output_is_refused_naming_the_missing_field() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(
        MISSION,
        PHASE,
        "u1",
        // Only a `Complete` step's output is read typed.
        NodeStatus::Complete,
        // A correctly-wrapped envelope whose BODY is missing `findings`.
        Some(
            &serde_json::json!({
                "schema_version": "1.0", "kind": darkmux_crew::step_output::labels::UNIT_OUTCOME, "producer": {},
                "produced_at": "", "body": {
                    "schema_version": "1.0", "unit": "u-0001", "rule": "r", "source": "app",
                    "result": "stop", "findings_rejected": 0, "wall_ms": 1, "prompt_tokens": 1,
                    "completion_tokens": 1, "model": null, "out_dir": "/out"
                }
            })
            .to_string(),
        ),
    );
    let err = format!("{:#}", summarize_mission(MISSION).unwrap_err());
    assert!(err.contains("findings"), "the refusal names the missing field: {err}");
    assert!(err.contains("UnitOutcome"), "and the struct it failed to read as: {err}");
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_step_holding_someone_elses_output_is_refused_naming_both_kinds() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    save_unit_step(
        MISSION,
        PHASE,
        "u1",
        NodeStatus::Complete,
        Some(
            &serde_json::json!({
                "schema_version": "1.0", "kind": "dispatch.summary", "producer": {},
                "produced_at": "", "body": {}
            })
            .to_string(),
        ),
    );
    let err = format!("{:#}", summarize_mission(MISSION).unwrap_err());
    assert!(err.contains("dispatch.summary") && err.contains(darkmux_crew::step_output::labels::UNIT_OUTCOME), "{err}");
    // Asserts the KIND refusal, since the body-parse error would satisfy a looser check. Why: #2313.
    assert!(
        err.contains("the graph wires this step to the wrong producer"),
        "the refusal must be the kind check, not a body-parse error: {err}"
    );
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_step_reading_a_plan_wired_to_the_wrong_producer_is_refused() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let wrong = ws.path().join("wrong.json");
    fs::write(
        &wrong,
        serde_json::json!({
            "schema_version": "1.0", "kind": darkmux_crew::step_output::labels::UNIT_OUTCOME, "producer": {},
            "produced_at": "", "body": {}
        })
        .to_string(),
    )
    .unwrap();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("unreachable"))));
    let step = unit_step(serde_json::json!({ "plan": wrong.to_string_lossy(), "unit": "u-0001" }));
    let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap_err());
    assert!(err.contains(darkmux_crew::step_output::labels::UNIT_OUTCOME) && err.contains(darkmux_crew::step_output::labels::PLAN), "{err}");
}


/// One shared host, so a factory asked for a host per call still records every op in one place.
struct SharedHost(Arc<std::sync::Mutex<darkmux_gestalt::mock::MockHost>>);
impl darkmux_gestalt::ModelHost for SharedHost {
    fn list_resident(&mut self) -> std::result::Result<Vec<darkmux_gestalt::ResidentFact>, darkmux_gestalt::HostError> {
        self.0.lock().unwrap().list_resident()
    }
    fn list_catalog(&mut self) -> std::result::Result<Vec<darkmux_gestalt::CatalogFact>, darkmux_gestalt::HostError> {
        self.0.lock().unwrap().list_catalog()
    }
    fn load(
        &mut self,
        model_key: &str,
        identifier: &str,
        min_ctx: u32,
        deadline: darkmux_gestalt::Deadline,
    ) -> std::result::Result<darkmux_gestalt::LoadReport, darkmux_gestalt::HostError> {
        self.0.lock().unwrap().load(model_key, identifier, min_ctx, deadline)
    }
    fn unload(
        &mut self,
        target: &darkmux_gestalt::plan::OwnedTarget,
        deadline: darkmux_gestalt::Deadline,
    ) -> std::result::Result<(), darkmux_gestalt::HostError> {
        self.0.lock().unwrap().unload(target, deadline)
    }
}
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn the_summary_reads_the_runs_own_plan_files_for_what_was_planned() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let run_dir = darkmux_crew::loader::missions_dir().join(MISSION);
    fs::create_dir_all(run_dir.join("plan")).unwrap();
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    fs::copy(&plan, run_dir.join("plan").join("unnamed-predicate.json")).unwrap();
    save_unit_step(MISSION, PHASE, "u1", NodeStatus::Complete, Some(&outcome_json("u-0001", "stop", 1, 10, 10)));

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.units_in_plan, 1);
    assert_eq!(s.units_selected, 1);
    assert_eq!(s.units_not_run, 0);
    assert_eq!(s.est_tokens, 400);
    assert_eq!(s.workspace, "fixture-ws");
    assert_eq!(s.sources[0].id, "app");
    assert!(s.plans_errored.is_empty(), "a clean plan step names nothing errored: {:?}", s.plans_errored);
}

/// Why: #2357.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn the_summary_names_the_rule_whose_plan_step_errored() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    darkmux_crew::lifecycle::save_step(
        MISSION,
        PHASE,
        &Step {
            id: "plan-swallowed-error-step".into(),
            task_id: "plan-swallowed-error".into(),
            kind: crate::crawl::plan_step::CRAWL_PLAN_KIND.into(),
            gate: None,
            status: NodeStatus::Error,
            config: serde_json::json!({ "rule": "swallowed-error" }),
            started_ts: None,
            completed_ts: None,
            output: Some("workspace_spec::materialize failed: no such source".into()),
            stop_reason: None,
        },
    )
    .unwrap();

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.plans_errored, vec!["swallowed-error".to_string()], "{:?}", s.plans_errored);
}

/// Why: #2406.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn the_summary_names_the_rule_whose_plan_sites_step_errored() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    darkmux_crew::lifecycle::save_step(
        MISSION,
        PHASE,
        &Step {
            id: "plan-swallowed-error-step".into(),
            task_id: "plan-swallowed-error".into(),
            kind: crate::crawl::plan_sites_step::PLAN_SITES_KIND.into(),
            gate: None,
            status: NodeStatus::Error,
            config: serde_json::json!({ "rule": "swallowed-error" }),
            started_ts: None,
            completed_ts: None,
            output: Some("workspace_spec::materialize failed: no such source".into()),
            stop_reason: None,
        },
    )
    .unwrap();

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.plans_errored, vec!["swallowed-error".to_string()], "{:?}", s.plans_errored);
}

// Through `run_step_graph`: only the scheduler writes a failing kind's error text as its output. Why: #2313.


fn graph_task(id: &str, step_id: &str, depends_on: &[&str]) -> Task {
    Task {
        repo_root: None,
        branch: None,
        run_on: darkmux_crew::types::default_run_on(),
        id: id.into(),
        phase_id: PHASE.into(),
        description: String::new(),
        display_name: None,
        step_ids: vec![step_id.into()],
        depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
        reads: Vec::new(),
        role_id: Some("crawler".into()),
        profile_name: None,
        workdir: None,
        image: None,
    }
}

fn graph_step(id: &str, task_id: &str, kind: &str, config: serde_json::Value) -> Step {
    Step {
        id: id.into(),
        task_id: task_id.into(),
        kind: kind.into(),
        gate: None,
        status: NodeStatus::Planned,
        config,
        started_ts: None,
        completed_ts: None,
        output: None,
        stop_reason: None,
    }
}

/// Why: #2394.
#[test]
fn the_crawl_kinds_that_run_no_model_claim_no_model() {
    use darkmux_crew::step_kinds::{SeatClaim, StepKind, StepRunCtx};
    let kinds: [(&dyn StepKind, &str); 3] = [
        (&super::super::plan_step::CrawlPlanStepKind, "crawl.plan"),
        (&super::super::plan_sites_step::PlanSitesStepKind, "plan.sites"),
        (&DispatchSummaryStepKind, "dispatch.summary"),
    ];
    let ctx = StepRunCtx::new(
        darkmux_types::session_id::RunId::mission("seat-table").unwrap(),
        None,
        None,
        std::sync::Arc::new(darkmux_crew::step_kinds::ArtifactBus::new()),
    );
    for (kind, id) in kinds {
        assert_eq!(kind.id(), id);
        let step = graph_step("s1", "t1", id, serde_json::json!({}));
        let claim = kind.seat(&step, &graph_task("t1", "s1", &[]), &BTreeMap::new(), &ctx);
        assert!(matches!(claim, SeatClaim::NoModel), "`{id}` must claim NoModel");
    }
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn two_units_and_a_summary_run_through_the_real_scheduler() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    // The mock host already has the model, so both units pack into one wave with no load. Why: #2321.
    let registry_path = home.path().join("profiles.json");
    let _p = ProfilesGuard::set(&registry_path);
    fs::write(
        &registry_path,
        serde_json::json!({
            "default_profile": "p",
            "profiles": {"p": {"models": [{"id": "m-local", "n_ctx": 8192}]}}
        })
        .to_string(),
    )
    .unwrap();
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 1);

    let dispatched: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = dispatched.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        seen.lock().unwrap().push(opts.session.wire());
        ok_result(envelope("stop", 40, 8, 1_234), out.clone())
    }));

    let registry = StepKindRegistry::with_builtins();
    registry.register(Arc::new(kind)).unwrap();
    registry.register(Arc::new(DispatchSummaryStepKind)).unwrap();

    // `u-0002` is not in the plan, so its step fails. The summary gets its own phase call, as in `crawl.json`: a
    // dependent of a dead step is skipped, and the run would lose its close payload. Why: #3953.
    let tasks: Vec<Task> = vec![
        graph_task("unit-a", "unit-a-step", &[]),
        graph_task("unit-b", "unit-b-step", &[]),
        graph_task("summary", "summary-step", &[]),
    ];
    let mut steps: BTreeMap<String, Step> = [
        graph_step(
            "unit-a-step",
            "unit-a",
            DISPATCH_UNIT_KIND,
            serde_json::json!({"plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"}),
        ),
        graph_step(
            "unit-b-step",
            "unit-b",
            DISPATCH_UNIT_KIND,
            serde_json::json!({"plan": plan.to_string_lossy(), "unit": "u-0002", "rule": "unnamed-predicate"}),
        ),
        graph_step("summary-step", "summary", DISPATCH_SUMMARY_KIND, serde_json::json!({})),
    ]
    .into_iter()
    .map(|s| (s.id.clone(), s))
    .collect();
    let tasks_by_id: BTreeMap<String, Task> = tasks.into_iter().map(|t| (t.id.clone(), t)).collect();

    // One host behind the factory: a fresh one per call would lose its op log.
    let shared_host = Arc::new(std::sync::Mutex::new(
        darkmux_gestalt::mock::MockHost::new().resident("darkmux:m-local", "m-local", 8192, Some(1 << 30)),
    ));
    let facts = shared_host.lock().unwrap().facts(Default::default(), Default::default());
    let host_for_factory = shared_host.clone();
    let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> { Box::new(SharedHost(host_for_factory.clone())) };
    let est = darkmux_gestalt::FixedEstimator(Default::default());

    // One call per phase, as the launcher does. Why: #2300.
    let run_phase = |steps: &mut BTreeMap<String, Step>| {
        darkmux_crew::scheduler::run_step_graph(
            &darkmux_types::session_id::RunId::mission(MISSION).unwrap(),
            steps,
            &tasks_by_id,
            &registry,
            &facts,
            &est,
            &host_factory,
            &mut |_record| {},
            &mut |step| {
                let _ = darkmux_crew::lifecycle::save_step(MISSION, PHASE, step);
            },
            None,
            None,
            &[],
        )
        .expect("the graph run itself completes — a failed STEP is not a failed run");
    };
    let summary_step_only = steps.remove("summary-step").expect("seeded above");
    run_phase(&mut steps);
    steps.insert("summary-step".into(), summary_step_only);
    run_phase(&mut steps);

    // The wave path ran, on the resident model, and loaded nothing. Why: #2321.
    let ops = shared_host.lock().unwrap().ops.clone();
    assert!(
        ops.iter().any(|op| matches!(op, darkmux_gestalt::mock::HostOp::ListResident)),
        "the scheduler took the wave path (it consulted the host): {ops:?}"
    );
    assert!(
        !ops.iter().any(|op| matches!(op, darkmux_gestalt::mock::HostOp::Load { .. })),
        "the model was already resident, so the wave must not load: {ops:?}"
    );
    let unit_b = &steps["unit-b-step"];
    assert_eq!(unit_b.status, NodeStatus::Error);
    let text = unit_b.output.as_deref().expect("the scheduler records the error text as the output");
    assert!(text.contains("u-0002"), "{text}");
    assert!(serde_json::from_str::<serde_json::Value>(text).is_err(), "and it is not JSON: {text}");

    assert_eq!(steps["unit-a-step"].status, NodeStatus::Complete);
    assert_eq!(dispatched.lock().unwrap().len(), 1, "only the unit that resolved ever dispatched");

    let summary_step = &steps["summary-step"];
    assert_eq!(summary_step.status, NodeStatus::Complete, "output: {:?}", summary_step.output);
    let summary = darkmux_crew::step_output::Output::<CrawlSummary>::read(
        summary_step.output.as_deref().expect("the summary produced output"),
        darkmux_crew::step_output::labels::SUMMARY,
    )
    .expect("the summary's own output is a typed CrawlSummary")
    .body;
    assert_eq!(summary.units_completed, 1);
    assert_eq!(summary.units_errored, 1);
    assert_eq!(summary.findings, 1, "the converged unit's finding still counts");
    assert_eq!(summary.stopped_by, "error");
    let bad = summary.units.iter().find(|u| u.result == "error").expect("the failed unit has a row");
    assert_eq!(bad.unit, "u-0002");
    assert!(bad.reason.as_deref().is_some_and(|r| r.contains("u-0002")), "{bad:?}");
}


fn run_one_failing_unit_through_the_real_scheduler(
    plan: &Path,
    dispatch: UnitDispatchFn,
) -> (BTreeMap<String, Step>, CrawlSummary) {
    let kind = DispatchUnitStepKind::with_dispatch(dispatch);
    let registry = StepKindRegistry::with_builtins();
    registry.register(Arc::new(kind)).unwrap();
    registry.register(Arc::new(DispatchSummaryStepKind)).unwrap();

    let tasks: Vec<Task> =
        vec![graph_task("unit-a", "unit-a-step", &[]), graph_task("summary", "summary-step", &[])];
    let mut steps: BTreeMap<String, Step> = [
        graph_step(
            "unit-a-step",
            "unit-a",
            DISPATCH_UNIT_KIND,
            serde_json::json!({"plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"}),
        ),
        graph_step("summary-step", "summary", DISPATCH_SUMMARY_KIND, serde_json::json!({})),
    ]
    .into_iter()
    .map(|s| (s.id.clone(), s))
    .collect();
    let tasks_by_id: BTreeMap<String, Task> = tasks.into_iter().map(|t| (t.id.clone(), t)).collect();

    let shared_host = Arc::new(std::sync::Mutex::new(
        darkmux_gestalt::mock::MockHost::new().resident("darkmux:m-local", "m-local", 8192, Some(1 << 30)),
    ));
    let facts = shared_host.lock().unwrap().facts(Default::default(), Default::default());
    let host_for_factory = shared_host.clone();
    let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> { Box::new(SharedHost(host_for_factory.clone())) };
    let est = darkmux_gestalt::FixedEstimator(Default::default());

    let run_phase = |steps: &mut BTreeMap<String, Step>| {
        darkmux_crew::scheduler::run_step_graph(
            &darkmux_types::session_id::RunId::mission(MISSION).unwrap(),
            steps,
            &tasks_by_id,
            &registry,
            &facts,
            &est,
            &host_factory,
            &mut |_record| {},
            &mut |step| {
                let _ = darkmux_crew::lifecycle::save_step(MISSION, PHASE, step);
            },
            None,
            None,
            &[],
        )
        .expect("the graph run itself completes — a failed STEP is not a failed run");
    };
    let summary_step_only = steps.remove("summary-step").expect("seeded above");
    run_phase(&mut steps);
    steps.insert("summary-step".into(), summary_step_only);
    run_phase(&mut steps);

    let summary_step = &steps["summary-step"];
    assert_eq!(summary_step.status, NodeStatus::Complete, "output: {:?}", summary_step.output);
    let summary = darkmux_crew::step_output::Output::<CrawlSummary>::read(
        summary_step.output.as_deref().expect("the summary produced output"),
        darkmux_crew::step_output::labels::SUMMARY,
    )
    .expect("the summary's own output is a typed CrawlSummary")
    .body;
    (steps, summary)
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME + the process-global interrupt flag
fn an_interrupt_coincident_dispatch_failure_reads_interrupted_through_the_real_scheduler() {
    // (#3100) It raises the process-wide interrupt flag.
    darkmux_types::run_in_own_process!();
    darkmux_types::interrupt::reset_for_test();

    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"1".repeat(40));

    // Set inside the dispatch: after a signal the scheduler starts no ordinary step. Why: #2593, #3074.
    let (steps, summary) = run_one_failing_unit_through_the_real_scheduler(
        &plan,
        Arc::new(|_| {
            darkmux_types::interrupt::simulate_sigint_for_test();
            Err(anyhow!("darkmux-runtime container dispatch interrupted by an operator signal"))
        }),
    );
    assert!(darkmux_types::interrupt::is_set(), "the simulated SIGINT must have set the flag");

    // The scheduler abandons a step the operator's signal cut off. Why: #2593.
    let unit_a = &steps["unit-a-step"];
    assert_eq!(unit_a.status, NodeStatus::Abandoned, "an operator's stop abandons the step");
    assert_eq!(unit_a.stop_reason.as_deref(), Some("SIGINT"), "naming the stop");
    let text = unit_a.output.as_deref().expect("the scheduler records the error text as the output");
    assert!(text.contains(INTERRUPTED_MARKER), "the interrupted label must ride in the persisted text: {text}");

    assert_eq!(summary.units_interrupted, 1, "the SIGINT-coincident unit must count as interrupted, not errored");
    assert_eq!(summary.units_errored, 0, "it must not ALSO be double-counted as an ordinary error");
    assert_eq!(summary.stopped_by, "interrupted", "#2588's branch now fires on a real operator interrupt");
    let row = summary.units.iter().find(|u| u.unit == "u-0001").expect("the failed unit has a row");
    assert_eq!(row.result, "interrupted");

    darkmux_types::interrupt::reset_for_test();
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME + the process-global interrupt flag
fn an_ordinary_dispatch_failure_still_reads_error_through_the_real_scheduler() {
    // The control: the same failure with no interrupt still reads `error`. Why: #2593.
    darkmux_types::interrupt::reset_for_test();
    assert!(!darkmux_types::interrupt::is_set(), "must start clean");

    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"2".repeat(40));

    let (steps, summary) = run_one_failing_unit_through_the_real_scheduler(
        &plan,
        Arc::new(|_| Err(anyhow!("container refused"))),
    );

    let unit_a = &steps["unit-a-step"];
    assert_eq!(unit_a.status, NodeStatus::Error);
    let text = unit_a.output.as_deref().expect("the scheduler records the error text as the output");
    assert!(
        !text.contains(INTERRUPTED_MARKER),
        "no interrupt was ever observed, so the text must not carry the interrupted marker: {text}"
    );

    assert_eq!(summary.units_interrupted, 0);
    assert_eq!(summary.units_errored, 1, "an ordinary failure keeps reading error");
    assert_eq!(summary.stopped_by, "error");
    let row = summary.units.iter().find(|u| u.unit == "u-0001").expect("the failed unit has a row");
    assert_eq!(row.result, "error");

    darkmux_types::interrupt::reset_for_test();
}


/// Why: #2302.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_units_outcome_names_every_finding_it_recorded_by_store_key() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = seeded_out_dir(ws.path(), 2);
    let kind =
        DispatchUnitStepKind::with_dispatch(Arc::new(move |_| ok_result(envelope("stop", 1, 1, 10), out.clone())));

    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    let body = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;

    assert_eq!(body.findings, 2, "the count and the roster come from ONE read");
    assert_eq!(body.finding_refs.len(), 2, "one ref per accepted finding");
    let session = UNIT_EXECUTION;
    assert_eq!(
        body.finding_refs.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
        vec![format!("{session}/1"), format!("{session}/2")],
        "`<execution>/<emit_seq>`, 1-based over non-empty lines: the runtime's own ordinal"
    );
    assert_eq!(
        body.finding_refs[0].id,
        format!("{UNIT_EXECUTION}-1"),
        "`/` swapped for `-`: the id becomes a task id suffix"
    );
    assert_eq!(body.finding_refs[0].file.as_deref(), Some("src/a.ts"), "the container prefix is stripped");
    assert_eq!(body.finding_refs[0].line, Some(1));
    assert_eq!(body.finding_refs[1].line, Some(2), "each line's own number, in record order");
    assert_eq!(body.finding_refs[0].rule, "unnamed-predicate");
    assert_eq!(
        body.finding_refs[0].tree_root,
        ws.path().join("tree").to_string_lossy(),
        "the materialized root a create-mods step names as its workdir"
    );

    let store = TempDir::new().unwrap();
    for r in &body.finding_refs {
        let (execution, seq) =
            darkmux_crew::findings::parse_key(&r.key).unwrap_or_else(|| panic!("`{}` must be a finding key", r.key));
        assert_eq!(execution, session);
        darkmux_crew::findings::materialize(
            store.path(),
            &darkmux_crew::findings::FindingRecord {
                key: r.key.clone(),
                execution: execution.clone(),
                seq,
                ts: "2026-09-04T00:00:00Z".into(),
                tool_name: "create_finding".into(),
                proposer: darkmux_crew::findings::Proposer {
                    handle: "crawler".into(),
                    model: "m-1".into(),
                    machine_id: None,
                },
                mission_id: Some(MISSION.into()),
                phase_id: Some(PHASE.into()),
                step_id: Some("unit-step".into()),
                context: Some(serde_json::from_value(serde_json::json!({"unit": "u-0001"})).unwrap()),
                emitted: serde_json::json!({"why": "w"}),
                source: None,
                schema_version: darkmux_crew::findings::FINDING_SCHEMA_VERSION.into(),
                extras: serde_json::Map::new(),
            },
        )
        .expect("the tailer's own write");
        let back = darkmux_crew::findings::load_at(store.path(), &execution, seq)
            .unwrap()
            .unwrap_or_else(|| panic!("`{}` must resolve — `brief_refs` refuses a key that does not", r.key));
        assert_eq!(back.key, r.key);
    }
}

/// Why: #2302.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn the_summary_unions_the_units_finding_refs_in_unit_order() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);

    let mk = |unit: &str, refs: usize| {
        let body: Vec<serde_json::Value> = (1..=refs)
            .map(|i| {
                serde_json::json!({
                    "key": format!("crawl-{MISSION}-{unit}/{i}"),
                    "id": format!("crawl-{MISSION}-{unit}-{i}"),
                    "file": "src/a.ts", "line": i, "rule": "unnamed-predicate", "tree_root": "/t"
                })
            })
            .collect();
        serde_json::json!({
            "schema_version": UNIT_OUTCOME_SCHEMA_VERSION, "unit": unit, "rule": "unnamed-predicate",
            "source": "app", "result": "stop", "findings": refs, "findings_rejected": 0,
            "wall_ms": 1, "prompt_tokens": 1, "completion_tokens": 1, "model": "m-1",
            "out_dir": "/o", "finding_refs": body
        })
    };
    let wrap = |v: serde_json::Value| {
        darkmux_crew::step_output::Output::wrap(
            darkmux_crew::step_output::labels::UNIT_OUTCOME,
            v,
            darkmux_crew::step_output::Producer::default(),
        )
        .to_output_string()
        .unwrap()
    };
    save_unit_step(MISSION, PHASE, "s-a", NodeStatus::Complete, Some(&wrap(mk("u-0001", 2))));
    save_unit_step(MISSION, PHASE, "s-b", NodeStatus::Complete, Some(&wrap(mk("u-0002", 1))));

    let s = summarize_mission(MISSION).unwrap();
    assert_eq!(s.findings, 3, "the count is the sum");
    assert_eq!(
        s.finding_refs.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
        vec![
            format!("crawl-{MISSION}-u-0001/1"),
            format!("crawl-{MISSION}-u-0001/2"),
            format!("crawl-{MISSION}-u-0002/1"),
        ],
        "the union, in unit order"
    );
    assert_eq!(s.schema_version, CRAWL_SUMMARY_SCHEMA_VERSION);
}

/// Why: #3953.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_key_keeps_the_runtimes_ordinal_even_when_a_line_does_not_parse() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let out = ws.path().join("out");
    let rt = out.join(".darkmux-runtime");
    fs::create_dir_all(&rt).unwrap();
    // Line 2 is not JSON: the runtime counted it, this reader cannot use it.
    fs::write(
        rt.join("findings.jsonl"),
        "{\"file\":\"/workspace/app/src/a.ts\",\"line\":1,\"pattern\":\"unnamed-predicate\",\"evidence\":\"e\",\"why\":\"w\"}\n\
         {truncated\n\
         {\"file\":\"/workspace/app/src/c.ts\",\"line\":3,\"pattern\":\"unnamed-predicate\",\"evidence\":\"e\",\"why\":\"w\"}\n",
    )
    .unwrap();

    let kind =
        DispatchUnitStepKind::with_dispatch(Arc::new(move |_| ok_result(envelope("stop", 1, 1, 10), out.clone())));
    let step = unit_step(serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    let body = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;

    assert_eq!(body.findings, 2, "only the readable lines are counted");
    let session = UNIT_EXECUTION;
    assert_eq!(
        body.finding_refs.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
        vec![format!("{session}/1"), format!("{session}/3")],
        "the second ref keys /3 — the unreadable line took /2 in the container"
    );
}

/// Resolves the seat from a fixture registry, never the operator's.
struct ProfilesGuard(Option<String>);
impl ProfilesGuard {
    fn set(p: &Path) -> Self {
        let prior = std::env::var("DARKMUX_PROFILES").ok();
        std::env::set_var("DARKMUX_PROFILES", p);
        Self(prior)
    }
}
impl Drop for ProfilesGuard {
    fn drop(&mut self) {
        match &self.0 {
            Some(v) => std::env::set_var("DARKMUX_PROFILES", v),
            None => std::env::remove_var("DARKMUX_PROFILES"),
        }
    }
}

/// Why: #2321.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME + DARKMUX_PROFILES, process-globals
fn a_unit_declares_the_crawler_seats_residency_so_siblings_wave_pack() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    let registry = home.path().join("profiles.json");
    let _p = ProfilesGuard::set(&registry);
    fs::write(
        &registry,
        serde_json::json!({
            "default_profile": "p",
            "profiles": {"p": {"models": [{"id": "m-local", "n_ctx": 8192}]}}
        })
        .to_string(),
    )
    .unwrap();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("residency never dispatches"))));
    let ctx = darkmux_crew::step_kinds::StepRunCtx::new(darkmux_types::session_id::RunId::mission(MISSION).unwrap(), None, None, Arc::new(darkmux_crew::step_kinds::ArtifactBus::new()));
    let SeatClaim::LocalModel(placement) =
        kind.seat(&unit_step(serde_json::json!({})), &unit_task(), &BTreeMap::new(), &ctx)
    else {
        panic!("a local crawler dispatch claims a LOCAL model seat");
    };
    assert_eq!(placement.model_key, "m-local");
    assert_eq!(placement.min_ctx, 8192);
    assert_eq!(placement.seat, "step:unit-step");
}

/// Roles cannot be told apart by model here: a test build's config is empty, so every role gets the default
/// profile. A role with no manifest is what differs. Why: #2310, #811.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME + DARKMUX_PROFILES, process-globals
fn residency_resolves_the_tasks_own_role_not_a_hardcoded_crawler() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    let registry = home.path().join("profiles.json");
    let _p = ProfilesGuard::set(&registry);
    fs::write(
        &registry,
        serde_json::json!({
            "default_profile": "p",
            "profiles": {"p": {"models": [{"id": "m-local", "n_ctx": 8192}]}}
        })
        .to_string(),
    )
    .unwrap();

    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| Err(anyhow!("residency never dispatches"))));
    let ctx = darkmux_crew::step_kinds::StepRunCtx::new(darkmux_types::session_id::RunId::mission(MISSION).unwrap(), None, None, Arc::new(darkmux_crew::step_kinds::ArtifactBus::new()));

    let mut task = unit_task();
    task.role_id = Some("crawler".to_string());
    assert!(
        matches!(
            kind.seat(&unit_step(serde_json::json!({})), &task, &BTreeMap::new(), &ctx),
            SeatClaim::LocalModel(_)
        ),
        "a Task declaring a real, registered role must resolve"
    );

    // Why: #2394.
    task.role_id = Some("no-such-role-in-the-registry".to_string());
    let claim = kind.seat(&unit_step(serde_json::json!({})), &task, &BTreeMap::new(), &ctx);
    let SeatClaim::LocalModelUnresolved { reason } = claim else {
        panic!(
            "a Task naming a role the registry has no manifest for must not silently resolve as \
             if it were \"crawler\": expected LocalModelUnresolved, got {:?}",
            claim.class()
        );
    };
    assert!(
        reason.contains("no-such-role-in-the-registry"),
        "the reason names the role that could not be found: {reason}"
    );
}

fn base_rule(id: &str, confirm: darkmux_crew::rules::ConfirmForm) -> darkmux_crew::rules::Rule {
    darkmux_crew::rules::Rule {
        schema_version: None,
        id: id.to_string(),
        kind: darkmux_crew::rules::RuleKind::Site,
        title: None,
        applies_to: vec![],
        exclude: vec![],
        prefilter: vec![],
        window: None,
        chunk_tokens: None,
        edge: None,
        matches: None,
        no_match: None,
        evidence: None,
        why_hint: None,
        scope: vec![],
        confirm,
        search: None,
        compare: None,
        extras: Default::default(),
    }
}

#[test]
fn pattern_block_mod_confirm_appends_nothing() {
    let rule = base_rule("r", darkmux_crew::rules::ConfirmForm::Mod);
    let block = pattern_block(&rule);
    assert!(!block.contains("search"), "{block}");
    assert!(!block.contains("QUESTION"), "{block}");
}

#[test]
fn pattern_block_search_confirm_with_fixed_patterns_names_them() {
    let mut rule = base_rule("r", darkmux_crew::rules::ConfirmForm::Search);
    rule.search = Some(darkmux_crew::rules::SearchRecipe {
        patterns: vec!["fooBar(".to_string()],
        path: None,
        note: Some("every caller".to_string()),
        extras: Default::default(),
    });
    let block = pattern_block(&rule);
    assert!(block.contains("\"fooBar(\""), "{block}");
    assert!(block.contains("every caller"), "{block}");
    assert!(block.contains("SEARCHING"), "{block}");
}

#[test]
fn pattern_block_search_confirm_with_no_fixed_patterns_still_reads_as_one_instruction() {
    let mut rule = base_rule("r", darkmux_crew::rules::ConfirmForm::Search);
    rule.search = Some(darkmux_crew::rules::SearchRecipe {
        patterns: vec![],
        path: None,
        note: Some("search for the same verbs/nouns as the new routine's name".to_string()),
        extras: Default::default(),
    });
    let block = pattern_block(&rule);
    assert!(
        !block.contains("patterns over the tree (not just the window you were given): ."),
        "an empty pattern list must not render as a dangling, punctuated empty list: {block}"
    );
    assert!(block.contains("same verbs/nouns"), "{block}");
}

#[test]
fn pattern_block_question_confirm_renders_the_compare_question_and_an_optional_search_first() {
    let mut rule = base_rule("r", darkmux_crew::rules::ConfirmForm::Question);
    rule.compare = Some("does an existing helper do this already?".to_string());
    let block = pattern_block(&rule);
    assert!(block.contains("QUESTION"), "{block}");
    assert!(block.contains("does an existing helper do this already?"), "{block}");
    assert!(!block.contains("SEARCHING"), "a question-only rule with no search block gets no search instruction: {block}");

    rule.search = Some(darkmux_crew::rules::SearchRecipe {
        patterns: vec![],
        path: None,
        note: Some("look for a similar helper".to_string()),
        extras: Default::default(),
    });
    let block = pattern_block(&rule);
    assert!(block.contains("look for a similar helper"), "{block}");
    assert!(
        block.find("look for a similar helper").unwrap() < block.find("QUESTION").unwrap(),
        "the search instruction must precede the question instruction: {block}"
    );
}

// Generated from the shipped built-ins, since a fixture would leave the shipped prose unpinned. To regenerate, set
// the update variable to `1`, rerun, and READ the diff. Why: #2310.

const UNIT_MESSAGE_GOLDEN_UPDATE: &str = "DARKMUX_UNIT_MESSAGE_GOLDEN_UPDATE";

fn unit_message_golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/unit-message")
}

/// Compared as bytes: whitespace and order are part of the text.
fn assert_text_golden(name: &str, actual: &str) {
    assert_text_golden_at(
        &unit_message_golden_dir(),
        name,
        actual,
        std::env::var(UNIT_MESSAGE_GOLDEN_UPDATE).ok().as_deref(),
    );
}

/// The regenerate value is passed in, so the gate is testable without touching this process's environment.
fn assert_text_golden_at(dir: &Path, name: &str, actual: &str, update_raw: Option<&str>) {
    let path = dir.join(name);
    if update_raw == Some("1") {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        eprintln!("{UNIT_MESSAGE_GOLDEN_UPDATE}=1: rewrote golden {}", path.display());
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "read {} ({e}) — run with {UNIT_MESSAGE_GOLDEN_UPDATE}=1 to generate it",
            path.display()
        )
    });
    assert_eq!(
        actual,
        expected,
        "\nthe model-facing text at {} drifted.\n\
         This is measured prose a model is dispatched with, so a diff here is a REVIEW item, \
         not a rebase: read the change, and if it is intended regenerate with\n  \
         {UNIT_MESSAGE_GOLDEN_UPDATE}=1 cargo test -p darkmux-lab --lib crawl::unit_step::tests::the_\n",
        path.display()
    );
}

/// A variable left set but empty must compare, never rewrite. Why: #2379.
#[test]
fn the_golden_gate_only_regenerates_on_the_literal_one() {
    let dir = TempDir::new().unwrap();
    let golden = dir.path().join("probe.txt");
    fs::write(&golden, "committed").unwrap();

    for raw in [Some(""), Some("0"), Some("true"), None] {
        let fired = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_text_golden_at(dir.path(), "probe.txt", "drifted", raw);
        }))
        .is_err();
        assert!(fired, "`{raw:?}` must compare, and a drifted `actual` must fail that comparison");
        assert_eq!(
            fs::read_to_string(&golden).unwrap(),
            "committed",
            "`{raw:?}` must not rewrite the golden — only the documented `1` regenerates",
        );
    }

    assert_text_golden_at(dir.path(), "probe.txt", "drifted", Some("1"));
    assert_eq!(
        fs::read_to_string(&golden).unwrap(),
        "drifted",
        "the documented `1` must still regenerate",
    );
}

fn builtin_rule(id: &str) -> Rule {
    let (rules, _warnings) = darkmux_crew::rules::resolve_default(&[id.to_string()])
        .unwrap_or_else(|e| panic!("built-in rule `{id}` must resolve: {e}"));
    rules.into_iter().next().unwrap()
}

/// One built-in per confirm form, plus `existing-solution`, whose recipe has no patterns. Why: #2310.
#[test]
fn the_pattern_block_text_is_frozen_per_confirm_form() {
    for (rule_id, golden) in [
        ("swallowed-error", "pattern-block-confirm-mod.txt"),
        ("shared-symbol-callers", "pattern-block-confirm-search.txt"),
        ("intent-vs-diff", "pattern-block-confirm-question.txt"),
        ("existing-solution", "pattern-block-confirm-question-with-search.txt"),
    ] {
        assert_text_golden(golden, &pattern_block(&builtin_rule(rule_id)));
    }
}

/// Four identical goldens would make the per-form freeze vacuous.
#[test]
fn the_pattern_block_forms_are_distinguishable() {
    let mod_form = pattern_block(&builtin_rule("swallowed-error"));
    let search_form = pattern_block(&builtin_rule("shared-symbol-callers"));
    let question_form = pattern_block(&builtin_rule("intent-vs-diff"));
    assert!(
        !mod_form.contains("Before you call create_finding"),
        "the `mod` form appends no confirmation instruction: {mod_form}"
    );
    assert!(search_form.contains("Run the `search` tool"), "{search_form}");
    assert!(question_form.contains("answer this question"), "{question_form}");
}

/// Why: #2310.
#[test]
fn the_unit_dispatch_message_is_frozen_with_and_without_intent() {
    let rule = builtin_rule("swallowed-error");
    let mut rules_by_id = BTreeMap::new();
    rules_by_id.insert(rule.id.clone(), rule.clone());
    let unit = Unit::Site {
        id: "u-golden-1".into(),
        rule: rule.id.clone(),
        source: "app".into(),
        sites: vec![
            Site { file: "src/orders.ts".into(), line: 41, start: 30, end: 55, hits: vec![41] },
            Site { file: "src/util.ts".into(), line: 7, start: 1, end: 20, hits: vec![7] },
        ],
        est_tokens: 120,
    };

    let plain = build_message(&rules_by_id, &unit, None).unwrap();
    assert_text_golden("build-message-site-no-intent.txt", &plain);

    let with_intent =
        build_message(&rules_by_id, &unit, Some("Tighten error handling in the orders path.")).unwrap();
    assert_text_golden("build-message-site-with-intent.txt", &with_intent);

    assert!(
        with_intent.ends_with(&plain),
        "`intent` must only PREPEND its block — the rest of the message is unchanged",
    );
    assert_ne!(plain, with_intent, "the intent block must actually render");
}

fn an_edge_unit(rule: &Rule, library_surface: Vec<String>) -> Unit {
    Unit::Edge {
        id: "u-golden-edge".into(),
        rule: rule.id.clone(),
        source: "app".into(),
        library: "lib".into(),
        package: "left-pad".into(),
        pinned: "^1.2.0".into(),
        library_version: "1.3.0".into(),
        range_admits: false,
        sites: vec![Site { file: "src/pad.ts".into(), line: 3, start: 1, end: 12, hits: vec![3] }],
        library_tree: PathBuf::from("/ws/lib"),
        library_surface,
        note: None,
        est_tokens: 80,
    }
}

/// Why: #1959.
#[test]
fn the_edge_unit_dispatch_message_is_frozen() {
    let rule = builtin_rule("stale-consumer");
    let rules_by_id = BTreeMap::from([(rule.id.clone(), rule.clone())]);
    let surface = vec!["index.js".to_string(), "CHANGELOG.md".to_string()];
    let message = build_message(&rules_by_id, &an_edge_unit(&rule, surface), None).unwrap();
    assert_text_golden("build-message-edge.txt", &message);
    let bare = build_message(&rules_by_id, &an_edge_unit(&rule, Vec::new()), None).unwrap();
    assert_eq!(
        bare,
        message.replace("are: index.js, CHANGELOG.md.", "are: (none)."),
        "an empty surface changes only its list"
    );
}

/// Why: #2310.
#[test]
fn a_unit_naming_a_rule_no_longer_declared_is_refused() {
    let rule = builtin_rule("stale-consumer");
    let rules_by_id = BTreeMap::from([(rule.id.clone(), rule.clone())]);
    let gone = builtin_rule("swallowed-error");
    let site = Unit::Site {
        id: "u-1".into(),
        rule: gone.id.clone(),
        source: "app".into(),
        sites: vec![Site { file: "src/a.ts".into(), line: 1, start: 1, end: 2, hits: vec![1] }],
        est_tokens: 1,
    };
    let read = Unit::Read {
        id: "u-2".into(),
        rules: vec![rule.id.clone(), gone.id.clone()],
        source: "app".into(),
        files: vec![ReadFileEntry::Whole("src/a.ts".into())],
        est_tokens: 1,
    };
    for unit in [site, read, an_edge_unit(&gone, Vec::new())] {
        let why = build_message(&rules_by_id, &unit, None).unwrap_err().to_string();
        assert_eq!(
            why,
            format!(
                "dispatch.unit: no rule resolved for id `{}`: the plan names a rule the current rule set no longer \
                 declares; re-plan this rule",
                gone.id
            ),
            "{unit:?}"
        );
    }
}

/// Why: #3112, #3654.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME and DARKMUX_SANDBOX, process-globals
fn a_units_dispatch_is_briefed_with_the_tree_where_the_selected_sandbox_sees_it() {
    let dispatched = |sandbox: Option<&str>| {
        let home = TempDir::new().unwrap();
        let _g = HomeGuard::set(home.path());
        save_phase(PHASE, MISSION);
        let ws = TempDir::new().unwrap();
        let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
        let out = seeded_out_dir(ws.path(), 0);
        let seen: Arc<std::sync::Mutex<Option<DispatchOpts>>> = Arc::new(std::sync::Mutex::new(None));
        let captured = seen.clone();
        let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
            *captured.lock().unwrap() = Some(opts);
            ok_result(envelope("stop", 100, 20, 5_000), out.clone())
        }));
        let step = unit_step(serde_json::json!({"plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"}));
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        if let Some(v) = sandbox {
            unsafe { std::env::set_var("DARKMUX_SANDBOX", v) };
        }
        let ran = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap()));
        unsafe {
            match prev { Some(v) => std::env::set_var("DARKMUX_SANDBOX", v), None => std::env::remove_var("DARKMUX_SANDBOX") }
        }
        ran.unwrap();
        let opts = seen.lock().unwrap().take().unwrap();
        (opts, ws.path().join("tree").canonicalize().unwrap().display().to_string(), ws)
    };
    let (docker, _, _ws) = dispatched(None);
    assert!(docker.message.contains("- /workspace/app/src/a.ts"), "{}", docker.message);
    assert_eq!(docker.record_context.as_ref().unwrap().root, None);
    if !darkmux_sandbox::SeatbeltBackend::available() {
        return;
    }
    let (seatbelt, tree, _ws) = dispatched(Some("seatbelt"));
    assert!(seatbelt.message.contains("- ./app/src/a.ts") && !seatbelt.message.contains("/workspace"), "{}", seatbelt.message);
    assert!(!seatbelt.message.contains(&tree), "{}", seatbelt.message);
    assert_eq!(seatbelt.record_context.as_ref().unwrap().root.as_deref(), Some(tree.as_str()));
}

/// Why: #3112.
#[test]
fn a_unit_brief_names_the_tree_where_the_sandbox_sees_it() {
    let rule = builtin_rule("swallowed-error");
    let mut rules_by_id = BTreeMap::new();
    rules_by_id.insert(rule.id.clone(), rule.clone());
    let site = Unit::Site {
        id: "u-1".into(),
        rule: rule.id.clone(),
        source: "app".into(),
        sites: vec![Site { file: "src/orders.ts".into(), line: 41, start: 30, end: 55, hits: vec![41] }],
        est_tokens: 120,
    };
    let read = Unit::Read {
        id: "u-2".into(),
        rules: vec![rule.id.clone()],
        source: "app".into(),
        files: vec![ReadFileEntry::Whole("src/util.ts".into())],
        est_tokens: 10,
    };
    for unit in [&site, &read] {
        let docker = build_message_at("/workspace", &rules_by_id, unit, None).unwrap();
        assert_eq!(docker, build_message(&rules_by_id, unit, None).unwrap(), "Docker is the frozen message");
        let host = build_message_at(".", &rules_by_id, unit, None).unwrap();
        assert!(!host.contains("/workspace"), "{host}");
        assert!(host.contains("`./app`") && host.contains("- ./app/src/"), "{host}");
        assert!(host.contains("starting with `./`"), "{host}");
    }
}

/// Why: #3654.
#[test]
fn a_units_brief_names_its_tree_as_its_model_sees_it() {
    use darkmux_sandbox::BackendKind;
    let tree = TempDir::new().unwrap();
    assert_eq!(tree_named(Some(BackendKind::Docker), tree.path()), "/workspace");
    for kind in [BackendKind::Seatbelt, BackendKind::Landlock] {
        assert_eq!(tree_named(Some(kind), tree.path()), ".", "{kind:?}");
    }
    let src = include_str!("unit_step.rs");
    assert!(src.contains("let message = build_message_at(&ctx.tree_named, &rules_by_id, unit, intent_text.as_deref())?;"));
}

/// Why: #3112.
#[test]
fn a_units_dispatch_stamps_the_host_seen_root_on_its_context() {
    let src = include_str!("unit_step.rs");
    let ctx_at = src.find("record_context: Some(RecordContext {").expect("the unit's record context");
    let block = &src[ctx_at..ctx_at + 400];
    assert!(
        block.contains("root: darkmux_crew::findings::host_root(Some(&ctx.tree_seen)).map(str::to_string),"),
        "the unit's context must carry the host-seen root: {block}"
    );
    assert_eq!(darkmux_crew::findings::host_root(Some("/workspace")), None);
    assert_eq!(darkmux_crew::findings::host_root(Some("/Users/op/tree/")), Some("/Users/op/tree"));
}

/// Why: #3112.
#[test]
fn a_units_readback_maps_a_host_seen_finding_like_a_workspace_one() {
    let stored = |tree_seen: &str, file: &str| {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join(".darkmux-runtime")).unwrap();
        fs::write(out.join(".darkmux-runtime/findings.jsonl"), format!("{}\n", json!({"file": file, "line": 3}))).unwrap();
        let run = RunId::lab("r3112").unwrap();
        let ctx = UnitContext {
            workspace: "ws".into(),
            unit_id: "u-1".into(),
            source: "app".into(),
            sha: "abc".into(),
            rule_ids: vec!["r".into()],
            sites: json!([]),
            session_id: SessionId::adhoc(run, "crawler", "u-1"),
            tree_root: tmp.path().join("tree"),
            tree_seen: tree_seen.to_string(),
            tree_named: if tree_seen == "/workspace" { "/workspace" } else { "." }.to_string(),
            sandbox: Err("not read in this test".into()),
        };
        let into = tmp.path().join("findings.jsonl");
        let session = ctx.session_id.clone();
        readback_findings(&ctx, &out, &into, None, &session, None);
        let line: Value = serde_json::from_str(fs::read_to_string(&into).unwrap().lines().next().unwrap()).unwrap();
        line[FINDING_FILE_KEY].clone()
    };
    assert_eq!(stored("/workspace", "/workspace/app/src/x.ts"), json!("src/x.ts"));
    assert_eq!(stored("/Users/op/tree", "/Users/op/tree/app/src/x.ts"), json!("src/x.ts"));
    // Why: #3654.
    assert_eq!(stored("/Users/op/tree", "./app/src/x.ts"), json!("src/x.ts"));
    assert_eq!(stored("/Users/op/tree", "app/src/x.ts"), json!("src/x.ts"));
    assert_eq!(stored("/workspace", "./app/src/x.ts"), json!("src/x.ts"));
}


/// Each draw is a whole extra dispatch, and nothing else would bound a typo. Why: #2310.
#[test]
fn draws_above_the_cap_is_refused_at_config_parse_time() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "draws": MAX_UNIT_DRAWS + 1
    }));
    let err = UnitStepConfig::from_step(&step).expect_err("draws above the cap must be refused");
    let msg = format!("{err:#}");
    assert!(msg.contains(&format!("{}", MAX_UNIT_DRAWS + 1)), "the offending value is named: {msg}");
    assert!(msg.contains(&format!("cap of {MAX_UNIT_DRAWS}")), "the cap is named: {msg}");
}

/// Fails if the comparison tightens to `>=`, which the refusal test would miss.
#[test]
fn draws_exactly_at_the_cap_is_accepted() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "draws": MAX_UNIT_DRAWS
    }));
    let cfg = UnitStepConfig::from_step(&step).expect("the cap itself is legal");
    assert_eq!(cfg.draws, MAX_UNIT_DRAWS);
}

/// A `--param` value arrives as a string. Why: #2310.
#[test]
fn draws_above_the_cap_is_refused_in_its_string_form_too() {
    let step = unit_step(serde_json::json!({
        "plan": "/nonexistent/plan.json", "unit": "u-0001", "rule": "r", "draws": "99"
    }));
    let err = UnitStepConfig::from_step(&step).expect_err("the string form must be capped identically");
    assert!(format!("{err:#}").contains("cap of"), "{err:#}");
}

/// Why: #2379.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn one_draw_keeps_two_distinct_findings_that_share_a_file_and_line() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));

    let out = ws.path().join("out");
    let rt = out.join(".darkmux-runtime");
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        rt.join("findings.jsonl"),
        "{\"file\":\"/workspace/app/src/a.ts\",\"line\":7,\"pattern\":\"unnamed-predicate\",\"evidence\":\"if (a && b)\",\"why\":\"first problem\"}\n\
         {\"file\":\"/workspace/app/src/a.ts\",\"line\":7,\"pattern\":\"unnamed-predicate\",\"evidence\":\"if (a && b)\",\"why\":\"second, different problem\"}\n",
    )
    .unwrap();

    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        ok_result(envelope("stop", 50, 10, 1_000), out.clone())
    }));
    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate"
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;

    assert_eq!(parsed.findings, 2, "the store holds both");
    assert_eq!(
        parsed.finding_refs.len(),
        2,
        "a single draw never dedups — both findings must reach create-mods: {:?}",
        parsed.finding_refs
    );
}

/// Why: #2379.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn two_draws_dedup_only_across_draws_never_within_one() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));

    let write_out = |name: &str, lines: &str| -> std::path::PathBuf {
        let out = ws.path().join(name);
        let rt = out.join(".darkmux-runtime");
        fs::create_dir_all(&rt).unwrap();
        fs::write(rt.join("findings.jsonl"), lines).unwrap();
        out
    };
    let out0 = write_out(
        "out-draw0",
        "{\"file\":\"/workspace/app/src/a.ts\",\"line\":7,\"pattern\":\"unnamed-predicate\",\"evidence\":\"if (a && b)\",\"why\":\"first problem\"}\n\
         {\"file\":\"/workspace/app/src/a.ts\",\"line\":7,\"pattern\":\"unnamed-predicate\",\"evidence\":\"if (a && b)\",\"why\":\"second, different problem\"}\n",
    );
    let out1 = write_out(
        "out-draw1",
        "{\"file\":\"/workspace/app/src/a.ts\",\"line\":7,\"pattern\":\"unnamed-predicate\",\"evidence\":\"if (a && b)\",\"why\":\"the same problem again\"}\n\
         {\"file\":\"/workspace/app/src/b.ts\",\"line\":9,\"pattern\":\"unnamed-predicate\",\"evidence\":\"if (c && d)\",\"why\":\"only draw 1 saw this\"}\n",
    );

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_opts: DispatchOpts| {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let out = if n == 0 { out0.clone() } else { out1.clone() };
        ok_result(envelope("stop", 50, 10, 1_000), out)
    }));
    let step = unit_step(serde_json::json!({
        "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": "unnamed-predicate", "draws": 2
    }));
    let outcome = kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME)
        .unwrap()
        .body;

    assert_eq!(parsed.findings, 4, "the store holds every draw's findings: {parsed:?}");
    let mut windows: Vec<(String, Option<u64>)> =
        parsed.finding_refs.iter().map(|r| (r.file.clone().unwrap_or_default(), r.line)).collect();
    windows.sort();
    assert_eq!(
        windows.len(),
        3,
        "draw 0's two distinct findings both survive and draw 1 contributes only its NEW window: {:?}",
        parsed.finding_refs
    );
    assert_eq!(
        windows.iter().filter(|(f, l)| f.ends_with("a.ts") && *l == Some(7)).count(),
        2,
        "within ONE draw, two problems on one line are two findings: {:?}",
        parsed.finding_refs
    );
    assert_eq!(
        windows.iter().filter(|(f, l)| f.ends_with("b.ts") && *l == Some(9)).count(),
        1,
        "the window only draw 1 saw must survive: {:?}",
        parsed.finding_refs
    );
}

/// Why: #2383.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn two_rules_first_units_never_share_a_dispatch_session_id() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws_a = TempDir::new().unwrap();
    let ws_b = TempDir::new().unwrap();
    let plan_a = write_plan(ws_a.path(), "unnamed-predicate", "u-0001", &"a".repeat(40));
    let plan_b = write_plan(ws_b.path(), "swallowed-error", "u-0001", &"b".repeat(40));
    let out_dir = TempDir::new().unwrap();
    let out = seeded_out_dir(out_dir.path(), 0);

    let calls: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = calls.clone();
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |opts: DispatchOpts| {
        captured.lock().unwrap().push(Some(opts.session.wire()));
        ok_result(envelope("stop", 50, 10, 1_000), out.clone())
    }));
    for (plan, rule) in [(&plan_a, "unnamed-predicate"), (&plan_b, "swallowed-error")] {
        let step = unit_step(serde_json::json!({
            "plan": plan.to_string_lossy(), "unit": "u-0001", "rule": rule
        }));
        kind.run(&step, &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    }
    let seen = calls.lock().unwrap();
    assert_eq!(seen.len(), 2, "one dispatch per unit");
    assert_ne!(
        seen[0], seen[1],
        "two rules' `u-0001` share a mission: same session id = same container name = the live 5/5 collision"
    );
    assert_eq!(seen[0].as_deref(), Some(unit_session("unnamed-predicate", "u-0001").as_str()));
    assert_eq!(seen[1].as_deref(), Some(unit_session("swallowed-error", "u-0001").as_str()));
}

/// Why: #2902.
#[test]
#[serial_test::serial] // points DARKMUX_PROFILES at a scratch registry
fn the_crawler_seat_stamp_names_the_selected_model() {
    let tmp = TempDir::new().unwrap();
    let pf = tmp.path().join("profiles.json");
    fs::write(
        &pf,
        r#"{"profiles":{"mixed":{"default_model":"generalist","models":[
                {"id":"generalist","n_ctx":32000,"capabilities":{"reasoning":1.0}},
                {"id":"codestar","n_ctx":128000,"capabilities":{"code":1.0}}]}},
            "default_profile":"mixed"}"#,
    )
    .unwrap();
    let prev = std::env::var("DARKMUX_PROFILES").ok();
    unsafe { std::env::set_var("DARKMUX_PROFILES", &pf) };
    let seat = resolve_crawler_seat("coder");
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_PROFILES", v),
            None => std::env::remove_var("DARKMUX_PROFILES"),
        }
    }
    assert_eq!(seat.model.as_deref(), Some("codestar"));
    assert_eq!(seat.locality, "local");
    assert_eq!(seat.profile_name.as_deref(), Some("mixed"));
}


/// Disagrees with the dispatch's fold, so a re-read of the out-dir shows in the count.
fn out_dir_with_trajectory(dir: &Path, lines: &[String]) -> PathBuf {
    let out = seeded_out_dir(dir, 0);
    fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), lines.join("\n") + "\n").unwrap();
    out
}

fn run_unit(kind: &DispatchUnitStepKind, plan: &Path, extra: Value) -> UnitOutcome {
    let mut config = serde_json::json!({ "plan": plan.to_string_lossy(), "unit": "u-0001" });
    config.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let outcome = kind.run(&unit_step(config), &unit_task(), &BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap())).unwrap();
    darkmux_crew::step_output::Output::<UnitOutcome>::read(&outcome.output, darkmux_crew::step_output::labels::UNIT_OUTCOME).unwrap().body
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn rejected_findings_come_from_the_dispatch_fold_not_the_out_dir() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"e".repeat(40));
    let out = out_dir_with_trajectory(ws.path(), &rejected_findings(5));
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_| {
        ok_result_with(envelope("stop", 1, 1, 10), out.clone(), fold_of(&rejected_findings(2)))
    }));
    assert_eq!(run_unit(&kind, &plan, serde_json::json!({})).findings_rejected, 2);
}

#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn the_no_progress_bound_judges_the_dispatch_fold_not_the_out_dir() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    let plan = write_plan(ws.path(), "unnamed-predicate", "u-0001", &"f".repeat(40));
    let out = out_dir_with_trajectory(ws.path(), &idle_turns(4));
    let kind = DispatchUnitStepKind::with_dispatch(Arc::new(move |_| {
        ok_result_with(envelope("stop", 1, 1, 10), out.clone(), fold_of(&rejected_findings(4)))
    }));
    let unit = run_unit(&kind, &plan, serde_json::json!({ "no_progress_turns": 3 }));
    assert_eq!(unit.result, "stop", "a finding attempt every turn is progress");
}

#[test]
fn every_config_the_gate_accepts_is_one_from_step_reads() {
    for (what, config) in darkmux_crew::step_config::sweep::gate_accepted(ConfigKind::DispatchUnit) {
        UnitStepConfig::from_step(&unit_step(config)).unwrap_or_else(|e| panic!("{what}: {e}"));
    }
}

/// Why: #3741.
#[test]
#[serial_test::serial] // scopes DARKMUX_HOME, a process-global
fn a_unit_id_that_is_not_a_safe_path_segment_is_refused_before_anything_is_written() {
    let home = TempDir::new().unwrap();
    let _g = HomeGuard::set(home.path());
    save_phase(PHASE, MISSION);
    let ws = TempDir::new().unwrap();
    for id in ["../../../../escaped", "a/b", "..", "U.1"] {
        let plan = write_plan(ws.path(), "unnamed-predicate", id, &"a".repeat(40));
        let kind = DispatchUnitStepKind::with_dispatch(Arc::new(|_| panic!("a refused unit is never dispatched")));
        let step = unit_step(serde_json::json!({"plan": plan.to_string_lossy(), "unit": id, "rule": "unnamed-predicate"}));
        let ctx = darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission(MISSION).unwrap());

        let err = format!("{:#}", kind.run(&step, &unit_task(), &BTreeMap::new(), &ctx).unwrap_err());

        assert!(err.contains("unit id contains invalid char"), "{id}: {err}");
        assert!(!home.path().join("escaped").exists(), "{id}");
        assert!(!home.path().join("missions").join(MISSION).join("units").exists(), "{id}");
    }
}
