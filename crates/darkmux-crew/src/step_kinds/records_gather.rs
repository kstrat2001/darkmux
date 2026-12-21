//! (#2310) `records.gather`: this mission's finding and mod records, a diff and a scope summary in the shape `DeliverConfig`
//! reads. Coverage counts only completed units (#2361); `refused` is runtime rejections, never a gate-failed mod.

use crate::findings::{self, FindingRecord};
use crate::mods;
use crate::step_config::{crawl_identity, load, non_blank, ConfigKind, RecordsGatherConfig};
use crate::step_kinds::deliver_github_review::{DeliverScope, GatedMod};
use crate::step_kinds::registry::StepKindRegistry;
use crate::step_kinds::types::{CwdPolicy, Port, SeatClaim, StepKind, StepOutcome, StepRunCtx};
use crate::types::{Step, Task};
use darkmux_types::session_id::SessionScope;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const RECORDS_GATHER_KIND: &str = ConfigKind::RecordsGather.id();

/// The content id both the `provides()` port and the envelope's `kind` use.
pub const RECORDS_GATHER_OUTPUT_KIND: &str = "records.gather";

pub const GATHER_OUTPUT_SCHEMA_VERSION: &str = "1.0";

/// `darkmux_lab`'s `DISPATCH_UNIT_KIND`, from the same id (this crate cannot depend on it); `mission_launch.rs` pins each.
pub const SCANNED_DISPATCH_UNIT_KIND: &str = ConfigKind::DispatchUnit.id();
/// `darkmux_lab`'s `PLAN_SITES_KIND`, from the same [`ConfigKind`] id.
pub const SCANNED_PLAN_SITES_KIND: &str = ConfigKind::PlanSites.id();
/// `darkmux_lab`'s `CRAWL_PLAN_KIND`, from the same [`ConfigKind`] id.
pub const SCANNED_CRAWL_PLAN_KIND: &str = ConfigKind::CrawlPlan.id();

/// What [`RecordsGatherStepKind`] produces: everything `render_github_review` needs, from this mission's own stores.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatherOutput {
    pub schema_version: String,
    pub findings: Vec<FindingRecord>,
    pub mods: Vec<GatedMod>,
    pub diff: String,
    pub scope: DeliverScope,
    /// What [`scan_unit_and_plan_steps`] could not read; `deliver.github_review` folds it into `DeliverScope::unreadable`
    /// (#2425), so the run is never a clean noop.
    #[serde(default)]
    pub unreadable: Vec<String>,
    /// (#1748) The absence-claim backstop's notes, one per finding key it contradicted. Additive: never removes a finding.
    #[serde(default)]
    pub absence_backstop: BTreeMap<String, crate::absence_backstop::AbsenceBackstopNote>,
}

pub struct RecordsGatherStepKind;

impl StepKind for RecordsGatherStepKind {
    /// (#2394) [`SeatClaim::NoModel`]: reads records from disk and dispatches nothing.
    fn seat(
        &self,
        _step: &Step,
        _task: &Task,
        _input: &std::collections::BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        SeatClaim::NoModel
    }

    fn id(&self) -> &'static str {
        RECORDS_GATHER_KIND
    }

    fn display_name(&self) -> &'static str {
        "Gather records"
    }

    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 1] = [Port::data(RECORDS_GATHER_OUTPUT_KIND)];
        &PORTS
    }

    /// (#1979) No model work, no dispatch session.
    fn session_scope(&self) -> SessionScope {
        SessionScope::None
    }

    /// (#2577) Spawns no subprocess: reads darkmux's own records through their resolved paths. Audited by hand.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(&self, step: &Step, task: &Task, _input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
        let mission_id = mission_id_for(task)?;

        let cfg: RecordsGatherConfig = load(step, ConfigKind::RecordsGather)?;
        let diff = match non_blank(cfg.diff_file) {
            Some(p) => std::fs::read_to_string(&p)
                .with_context(|| format!("step `{}`: `{RECORDS_GATHER_KIND}` reading config.diff_file {p}", step.id))?,
            None => String::new(),
        };
        let mut not_attempted: Vec<String> = cfg.not_attempted.unwrap_or_default();

        let findings: Vec<FindingRecord> = findings::load_all_at(&findings::findings_dir())
            .context("loading the finding store")?
            .into_iter()
            .filter(|f| f.mission_id.as_deref() == Some(mission_id.as_str()))
            .collect();

        let mods: Vec<GatedMod> = mods::load_all_at(&mods::mods_dir())
            .context("loading the mod store")?
            .into_iter()
            .filter(|m| mods::names_mission(m, &mission_id))
            .map(|record| {
                let gate_passed = record.gate.as_ref().map(|g| g.passed);
                GatedMod { record, gate_passed }
            })
            .collect();

        let hunks = crate::diff::parse_diff(&diff);
        let hunks_total: usize = hunks.iter().map(|(_, file_hunks)| file_hunks.len()).sum();

        // (#2310) `refused` counts runtime-boundary rejections, never a gate-failed mod (already a double-check thread).
        let scan = scan_unit_and_plan_steps(&mission_id, &task.id);
        // (#2361) Coverage counts what a completed unit reviewed, never what a plan intended.
        let (rules_run, hunks_covered, not_reviewed) = plan_totals(&mission_id, &hunks, &scan.completed_units);
        not_attempted.extend(scan.not_attempted);
        // (#2310) The rules the run never minted a task for.
        let declared = declared_rules(&mission_id);
        not_attempted.extend(pruned_rules(&mission_id, &declared));
        // The denominator is distinct rule ids, not tasks: a config declares several tasks per rule (#2374).
        let rules_total = declared.values().collect::<std::collections::BTreeSet<_>>().len();
        not_attempted.sort();
        not_attempted.dedup();

        let scope = DeliverScope {
            rules_run,
            // (#2310) The denominator, from the config snapshot that still names pruned rules; `0` when unreadable.
            rules_total,
            hunks_covered,
            hunks_total,
            refused: scan.findings_rejected,
            not_attempted,
            errored: scan.errored,
            // (#2425) Carried by `GatherOutput::unreadable` beside this scope;
            // `deliver.github_review` folds it in when it reads the envelope.
            unreadable: Vec::new(),
            not_reviewed,
        };
        // (#1748) Checks each absence claim against the whole file, annotating only the findings it contradicts.
        let absence_backstop = crate::absence_backstop::run_backstop(&mission_id, &findings);
        let out = GatherOutput {
            schema_version: GATHER_OUTPUT_SCHEMA_VERSION.to_string(),
            findings,
            mods,
            diff,
            scope,
            unreadable: scan.unreadable,
            absence_backstop,
        };
        let wrapped = crate::step_output::Output::wrap(
            RECORDS_GATHER_OUTPUT_KIND,
            out,
            crate::step_output::Producer::of(&mission_id, &task.id, &step.id),
        );
        Ok(StepOutcome { output: wrapped.to_output_string()?, flow_records: Vec::new(), degraded: None })
    }
}

/// The mission id a Task's own phase record names, a miniature of `darkmux-lab`'s `mission_id_for`.
fn mission_id_for(task: &Task) -> Result<String> {
    let phases = crate::loader::load_phases().context("loading phase records to locate the run")?;
    phases
        .iter()
        .find(|p| p.id == task.phase_id)
        .map(|p| p.mission_id.clone())
        .ok_or_else(|| {
            anyhow!(
                "records.gather: task `{}` names phase `{}`, which has no record — the run cannot be located",
                task.id,
                task.phase_id
            )
        })
}

/// (#2310) Every rule this run's config declared, `task id -> rule id`, from the unpruned config snapshot.
/// Empty when the snapshot is unreadable.
fn declared_rules(mission_id: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(Some(config)) = crate::lifecycle::load_config_snapshot(mission_id) else { return out };
    for phase in &config.phases {
        for task in &phase.tasks {
            if let Some(rule) = task.steps.iter().find_map(|s| crawl_identity(&s.kind, &s.config).rule) {
                out.insert(task.id.clone(), rule);
            }
        }
    }
    out
}

/// (#2310) Rules whose task was pruned before the mint (`enabled: false` or `--param rules=`), mapped from
/// `graph-report.json`'s task ids, so a run narrowed to 2 of 7 rules never reads as a complete review.
fn pruned_rules(mission_id: &str, declared: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    let Ok(Some(report)) = crate::lifecycle::load_graph_report(mission_id) else { return Vec::new() };
    report.pruned.iter().filter_map(|p| declared.get(&p.id).cloned()).collect()
}

/// `(rules_run, hunks_covered, not_reviewed)` from this mission's `plan/<rule>.json` files. A hunk is covered when a
/// completed unit's window overlaps it, so several windows on one hunk count once (#2310, #3171).
fn plan_totals(
    mission_id: &str,
    hunks: &[(String, Vec<crate::diff::Hunk>)],
    completed_units: &std::collections::BTreeSet<(String, String)>,
) -> (Vec<String>, usize, Vec<String>) {
    let plan_dir = crate::loader::missions_dir().join(mission_id).join("plan");
    let mut rules: Vec<String> = Vec::new();
    let mut not_reviewed: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut covered: std::collections::BTreeSet<(String, usize)> = std::collections::BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(&plan_dir) else {
        return (rules, 0, Vec::new());
    };
    let mut paths: Vec<std::path::PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    paths.sort();
    for path in paths.iter().filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let Ok(raw) = std::fs::read_to_string(path) else { continue };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        not_reviewed.extend(skipped_files(&value));
        let Some(units) = value.pointer("/body/units").and_then(|v| v.as_array()) else { continue };
        let mut reviewed_anything = false;
        for unit in units {
            // (#2361) A unit that did not complete, or matches no plan id, reviewed nothing: an undercount at worst.
            let unit_id = unit.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            if !completed_units.contains(&(stem.to_string(), unit_id.to_string())) {
                continue;
            }
            reviewed_anything = true;
            let Some(sites) = unit.get("sites").and_then(|v| v.as_array()) else { continue };
            for site in sites {
                let (Some(file), Some(start)) =
                    (site.get("file").and_then(|v| v.as_str()), site.get("start").and_then(|v| v.as_u64()))
                else {
                    continue;
                };
                let end = site.get("end").and_then(|v| v.as_u64()).unwrap_or(start);
                covered.extend(hunks_overlapping(hunks, file, start, end).map(|i| (file.to_string(), i)));
            }
        }
        if reviewed_anything {
            rules.push(stem.to_string());
        }
    }
    // Every covered entry is a real hunk of the diff, so the count can
    // never exceed it; no diff (`hunks` empty) covers nothing.
    (rules, covered.len(), not_reviewed.into_iter().collect())
}

/// (#3171) A plan's `totals.skipped` entries as `<file> (<reason>)`.
fn skipped_files(plan: &serde_json::Value) -> impl Iterator<Item = String> + '_ {
    plan.pointer("/body/totals/skipped")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|e| Some(format!("{} ({})", e.get("file")?.as_str()?, e.get("reason")?.as_str()?)))
}

/// The indexes of `file`'s hunks whose new-side lines overlap the window
/// `[start, end]` (a pure deletion's hunk is its `new_start` line).
fn hunks_overlapping<'a>(
    hunks: &'a [(String, Vec<crate::diff::Hunk>)],
    file: &'a str,
    start: u64,
    end: u64,
) -> impl Iterator<Item = usize> + 'a {
    let within = move |line: u32| (start..=end).contains(&u64::from(line));
    hunks
        .iter()
        .filter(move |(path, _)| path == file)
        .flat_map(|(_, file_hunks)| file_hunks.iter().enumerate())
        .filter(move |(_, h)| if h.new_lines.is_empty() { within(h.new_start) } else { h.new_lines.iter().any(|&l| within(l)) })
        .map(|(i, _)| i)
}

/// What [`scan_unit_and_plan_steps`] found in this mission's `Task`/`Step` records.
#[derive(Debug, Clone, Default)]
struct StepScan {
    /// Sum of every `dispatch.unit` step's `findings_rejected`, read as loose JSON off its output.
    findings_rejected: usize,
    /// Rule ids whose `plan.sites`/`crawl.plan` step did NOT reach
    /// `Complete` — never even attempted.
    not_attempted: Vec<String>,
    /// Human-readable names of `dispatch.unit`/`plan.sites`/`crawl.plan`
    /// steps that ended `Error`/`Abandoned` this run.
    errored: Vec<String>,
    /// (#2361) `(rule, unit id)` of every completed `dispatch.unit` step: the only units whose windows count as covered.
    completed_units: std::collections::BTreeSet<(String, String)>,
    /// Everything the scan could not read (phases, a phase's steps, a unit's output), named so an undercounting gather
    /// never renders as a clean, fully scanned run.
    unreadable: Vec<String>,
}

/// (#2454) `darkmux_lab`'s `THERMAL_STOP`, pinned by the `mission_launch.rs` conformance test: if it drifts, every
/// thermally skipped unit counts as reviewed again.
pub const UNIT_RESULT_THERMAL_STOP: &str = "thermal_stop";

/// (#2310) Scan this mission's steps for units (rejections, failures) and plan steps (unfinished rules). A closed match on
/// kind ids: a new review-shaped kind must be added here; any other kind's failure lands in `errored`.
fn scan_unit_and_plan_steps(mission_id: &str, exclude_task_id: &str) -> StepScan {
    let mut scan = StepScan::default();
    let phases = match crate::loader::load_phases() {
        Ok(p) => p,
        Err(e) => {
            scan.unreadable.push(format!("phase records: {e:#}"));
            return scan;
        }
    };
    for phase in phases.iter().filter(|p| p.mission_id == mission_id) {
        let steps = match crate::lifecycle::load_steps_for_phase(mission_id, &phase.id) {
            Ok(s) => s,
            Err(e) => {
                scan.unreadable.push(format!("phase `{}` steps: {e:#}", phase.id));
                continue;
            }
        };
        for step in &steps {
            // Skip the gather's own task: its steps are in flight (or stale from a retry) at scan time, not failures.
            if step.task_id == exclude_task_id {
                continue;
            }
            match step.kind.as_str() {
                SCANNED_DISPATCH_UNIT_KIND => {
                    if step.status != crate::types::NodeStatus::Complete {
                        scan.errored.push(format!("unit `{}` ({})", step.id, step.status.outcome_word(step.output.as_deref())));
                        continue;
                    }
                    // (#2454) Read the outcome first without changing the coverage decision: a missing or unparseable one keeps the
                    // benefit of the doubt.
                    let doc = match step.output.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        None => None,
                        Some(raw) => match crate::step_output::resolve_output_doc(raw) {
                            Ok((doc, _)) => Some(doc),
                            Err(e) => {
                                // Named, since a parse failure would otherwise read as `findings_rejected == 0`.
                                scan.unreadable.push(format!("unit `{}` output: {e:#}", step.id));
                                None
                            }
                        },
                    };
                    // (#2361, #2454) A completed unit covered its windows, unless it completed without dispatching (the thermal gate).
                    let never_dispatched = doc
                        .as_ref()
                        .and_then(|d| d.pointer("/body/result").or_else(|| d.get("result")))
                        .and_then(|v| v.as_str())
                        .is_some_and(|r| r == UNIT_RESULT_THERMAL_STOP);
                    // Not `errored` either: nothing failed; `dispatch.summary` names a thermally shortened run (#2454).
                    if !never_dispatched {
                        let identity = crawl_identity(&step.kind, &step.config);
                        if let (Some(rule), Some(unit)) = (identity.rule, identity.unit) {
                            scan.completed_units.insert((rule, unit));
                        }
                    }
                    let rejected = doc
                        .as_ref()
                        .and_then(|d| {
                            d.pointer("/body/findings_rejected").or_else(|| d.get("findings_rejected"))
                        })
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    scan.findings_rejected += rejected as usize;
                }
                SCANNED_PLAN_SITES_KIND | SCANNED_CRAWL_PLAN_KIND => {
                    if step.status == crate::types::NodeStatus::Complete {
                        continue;
                    }
                    let rule = crawl_identity(&step.kind, &step.config).rule.unwrap_or_else(|| step.id.clone());
                    scan.not_attempted.push(rule);
                    scan.errored.push(format!("plan `{}` ({})", step.id, step.status.outcome_word(step.output.as_deref())));
                }
                other => {
                    // Any other kind's step that failed (`Error`/`Abandoned`, not merely in flight) is named in `errored`.
                    if matches!(step.status, crate::types::NodeStatus::Error | crate::types::NodeStatus::Abandoned) {
                        scan.errored.push(format!("{other} `{}` ({})", step.id, step.status.outcome_word(step.output.as_deref())));
                    }
                }
            }
        }
    }
    scan
}

/// Register `records.gather`: opt-in, like `register_deliver_kind`.
pub fn register_records_gather_kind(registry: &StepKindRegistry) -> Result<()> {
    registry.register(Arc::new(RecordsGatherStepKind)).context("registering records.gather")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::findings::{self, Proposer, Scope};
    use crate::mods::{ForFinding, ModContext, ModRecord};
    use crate::types::{NodeStatus, Phase, PhaseStatus};
    use serde_json::json;

    /// Every fixture writes through `loader::missions_dir()`, so each test holds an `IsolatedState` and stays `#[serial]`.
    type IsolatedState = darkmux_types::test_isolation::IsolatedState;

    const MISSION: &str = "review-2310";
    const PHASE: &str = "review-2310-deliver";

    fn save_phase() {
        crate::lifecycle::save_phase(&Phase {
            id: PHASE.into(),
            mission_id: MISSION.into(),
            description: String::new(),
            display_name: None,
            status: PhaseStatus::Running,
            created_ts: 1,
            started_ts: None,
            completed_ts: None,
            abandoned_ts: None,
            task_ids: vec!["deliver".into()],
        })
        .unwrap();
    }

    fn task() -> Task {
        Task {
            repo_root: None,
            branch: None,
            id: "deliver".into(),
            phase_id: PHASE.into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["records-gather-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
            run_on: crate::types::default_run_on(),
        }
    }

    fn step(config: serde_json::Value) -> Step {
        Step {
            id: "records-gather-step".into(),
            task_id: "deliver".into(),
            kind: RECORDS_GATHER_KIND.into(),
            gate: None,
            status: NodeStatus::Planned,
            config,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    fn a_finding(dispatch: &str, seq: u64, mission: Option<&str>) -> FindingRecord {
        findings::build_record(
            dispatch,
            seq,
            "2026-09-05T00:00:00Z".to_string(),
            "create_finding",
            Proposer { handle: "reviewer".into(), model: "test".into(), machine_id: None },
            Scope { mission_id: mission.map(str::to_string), phase_id: None, step_id: None },
            None,
            json!({ "file": "src/a.ts", "line": 2, "pattern": "p", "evidence": "e", "why": "w" }),
        )
    }

    fn a_mod(key: &str, for_key: &str, mission: Option<&str>) -> ModRecord {
        ModRecord {
            key: key.to_string(),
            ts: "2026-09-05T00:00:01Z".to_string(),
            by: "coder".to_string(),
            r#for: vec![for_key.to_string()],
            kit: Some("kit text".to_string()),
            kit_looks_json: false,
            kit_kind: None,
            attachments: Vec::new(),
            context: ModContext {
                findings: vec![ForFinding {
                    key: for_key.to_string(),
                    mission_id: mission.map(str::to_string),
                    context: None,
                    emitted: None,
                    missing: false,
                }],
            },
            warnings: Vec::new(),
            mission_id: mission.map(str::to_string),
            phase_id: None,
            step_id: None,
            source: None,
            source_root: None,
            gate: None,
            gate_skipped_reason: None,
            change_key: None,
            proposer: None,
            site: None,
            schema_version: crate::mods::MOD_SCHEMA_VERSION.to_string(),
            extras: Default::default(),
        }
    }

    /// A config snapshot naming `rules` (one `plan-<rule>` task each) plus a graph report pruning `pruned`.
    fn save_snapshot_and_prune_report(rules: &[&str], pruned: &[(&str, &str)]) {
        let phases = serde_json::json!([{
            "id": "plan",
            "tasks": rules.iter().map(|r| serde_json::json!({
                "id": format!("plan-{r}"),
                "steps": [{"id": format!("plan-{r}-step"), "kind": "plan.sites", "config": {"rule": r}}],
            })).collect::<Vec<_>>(),
        }]);
        let config: crate::mission_config::MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "review", "name": "Review v2", "phases": phases,
        }))
        .unwrap();
        crate::lifecycle::save_config_snapshot(MISSION, &config).unwrap();

        let report = crate::mission_config::prune::PruneReport {
            pruned: pruned
                .iter()
                .map(|(id, reason)| crate::mission_config::prune::Pruned {
                    id: (*id).to_string(),
                    kind: "task".to_string(),
                    reason: (*reason).to_string(),
                })
                .collect(),
            ..Default::default()
        };
        crate::lifecycle::save_graph_report(MISSION, &report).unwrap();
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn rules_pruned_before_the_mint_are_named_as_not_attempted() {
        let _tmp = IsolatedState::new();
        save_phase();
        save_snapshot_and_prune_report(
            &["intent-vs-diff", "test-gap", "union-vs-enum", "swallowed-error"],
            &[("plan-test-gap", "disabled"), ("plan-union-vs-enum", "not_selected")],
        );

        let outcome = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped =
            crate::step_output::Output::<GatherOutput>::read(&outcome.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        let scope = &wrapped.body.scope;

        assert!(
            scope.not_attempted.contains(&"test-gap".to_string()),
            "a rule disabled in the document was never attempted: {scope:?}"
        );
        assert!(
            scope.not_attempted.contains(&"union-vs-enum".to_string()),
            "a rule deselected for this launch was never attempted either: {scope:?}"
        );
        assert!(
            !scope.not_attempted.contains(&"intent-vs-diff".to_string()),
            "a rule that was NOT pruned must not be named: {scope:?}"
        );
        assert_eq!(
            scope.rules_total, 4,
            "the denominator is what the CONFIG declared, pruned rules included: {scope:?}"
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_pruned_task_that_names_no_rule_contributes_nothing() {
        let _tmp = IsolatedState::new();
        save_phase();
        save_snapshot_and_prune_report(&["intent-vs-diff"], &[("summarize", "disabled")]);

        let outcome = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped =
            crate::step_output::Output::<GatherOutput>::read(&outcome.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert!(
            wrapped.body.scope.not_attempted.is_empty(),
            "a non-rule task's id is not a rule name: {:?}",
            wrapped.body.scope
        );
        assert_eq!(wrapped.body.scope.rules_total, 1);
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn two_tasks_declaring_one_rule_count_as_one_rule() {
        let _tmp = IsolatedState::new();
        save_phase();
        // The real shape: a plan task and a unit template, distinct task
        // ids, the SAME rule.
        let config: crate::mission_config::MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "crawl", "name": "Crawl",
            "phases": [{
                "id": "plan",
                "tasks": [
                    { "id": "plan-intent-vs-diff",
                      "steps": [{"id": "s-plan", "kind": "plan.sites",
                                 "config": {"rule": "intent-vs-diff"}}] },
                    { "id": "unit-intent-vs-diff",
                      "steps": [{"id": "s-unit", "kind": "dispatch.unit",
                                 "config": {"rule": "intent-vs-diff"}}] },
                ],
            }],
        }))
        .unwrap();
        crate::lifecycle::save_config_snapshot(MISSION, &config).unwrap();

        let outcome = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped =
            crate::step_output::Output::<GatherOutput>::read(&outcome.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(
            wrapped.body.scope.rules_total, 1,
            "two tasks naming one rule is ONE rule in the denominator: {:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn gathers_only_this_missions_findings_and_mods() {
        let _tmp = IsolatedState::new();
        save_phase();

        findings::materialize(&findings::findings_dir(), &a_finding("sess-a", 1, Some(MISSION))).unwrap();
        findings::materialize(&findings::findings_dir(), &a_finding("sess-b", 1, Some("other-mission"))).unwrap();
        crate::mods::materialize(&crate::mods::mods_dir(), &a_mod("mod-1", "sess-a/1", Some(MISSION))).unwrap();
        crate::mods::materialize(&crate::mods::mods_dir(), &a_mod("mod-2", "sess-b/1", Some("other-mission")))
            .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(wrapped.body.findings.len(), 1, "{:?}", wrapped.body.findings);
        assert_eq!(wrapped.body.findings[0].key, "sess-a/1");
        assert_eq!(wrapped.body.mods.len(), 1, "{:?}", wrapped.body.mods);
        assert_eq!(wrapped.body.mods[0].record.key, "mod-1");
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn reads_the_diff_file_and_counts_its_hunks_as_hunks_total() {
        let tmp = IsolatedState::new();
        save_phase();
        let diff_path = tmp.path().join("d.diff");
        std::fs::write(
            &diff_path,
            "diff --git a/a.ts b/a.ts\n--- a/a.ts\n+++ b/a.ts\n@@ -1,1 +1,2 @@\n foo\n+bar\n\
             diff --git a/b.ts b/b.ts\n--- a/b.ts\n+++ b/b.ts\n@@ -1,1 +1,2 @@\n baz\n+qux\n",
        )
        .unwrap();

        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(wrapped.body.diff, std::fs::read_to_string(&diff_path).unwrap());
        assert_eq!(wrapped.body.scope.hunks_total, 2, "{:?}", wrapped.body.scope);
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn gate_failed_mods_are_never_counted_as_refused() {
        let _tmp = IsolatedState::new();
        save_phase();

        findings::materialize(&findings::findings_dir(), &a_finding("sess-a", 1, Some(MISSION))).unwrap();
        findings::materialize(&findings::findings_dir(), &a_finding("sess-a", 2, Some(MISSION))).unwrap();
        let root = crate::mods::mods_dir();
        crate::mods::materialize(&root, &a_mod("mod-pass", "sess-a/1", Some(MISSION))).unwrap();
        crate::mods::materialize(&root, &a_mod("mod-fail", "sess-a/2", Some(MISSION))).unwrap();
        crate::mods::record_gate(
            &root,
            "mod-pass",
            Some(crate::mods::GateOutcome { passed: true, command: "true".into(), exit_code: Some(0), applied: Some(true), reason: None }),
            None,
        )
        .unwrap();
        crate::mods::record_gate(
            &root,
            "mod-fail",
            Some(crate::mods::GateOutcome { passed: false, command: "false".into(), exit_code: Some(1), applied: Some(true), reason: None }),
            None,
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        // (#2310) A gate-failed mod is a double-check thread, never a refusal.
        assert_eq!(wrapped.body.scope.refused, 0, "a gate-failed mod is a double-check thread, not a refusal: {:?}", wrapped.body.scope);
        let passed_gate = wrapped.body.mods.iter().find(|m| m.record.key == "mod-pass").unwrap();
        assert_eq!(passed_gate.gate_passed, Some(true));
        let failed_gate = wrapped.body.mods.iter().find(|m| m.record.key == "mod-fail").unwrap();
        assert_eq!(failed_gate.gate_passed, Some(false));
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn refused_sums_findings_rejected_from_this_missions_unit_steps() {
        let _tmp = IsolatedState::new();
        save_phase();
        let unit_output = crate::step_output::Output::wrap(
            "dispatch.unit",
            json!({ "schema_version": "1.1", "unit": "u-1", "result": "stop", "findings": 1, "findings_rejected": 3 }),
            crate::step_output::Producer::of(MISSION, "unit-task", "unit-step-1"),
        )
        .to_output_string()
        .unwrap();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "unit-step-1".into(),
                task_id: "unit-task".into(),
                kind: "dispatch.unit".into(),
                gate: None,
                status: NodeStatus::Complete,
                config: json!({}),
                started_ts: None,
                completed_ts: None,
                output: Some(unit_output),
                stop_reason: None,
            },
        )
        .unwrap();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "unit-step-2".into(),
                task_id: "unit-task-2".into(),
                kind: "dispatch.unit".into(),
                gate: None,
                status: NodeStatus::Error,
                config: json!({}),
                started_ts: None,
                completed_ts: None,
                // flow-action-guard:allow — step output prose, not an action
                output: Some("dispatch error".into()),
                stop_reason: None,
            },
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(wrapped.body.scope.refused, 3, "{:?}", wrapped.body.scope);
        assert!(
            wrapped.body.scope.errored.iter().any(|e| e.contains("unit-step-2")),
            "the errored unit must be named: {:?}",
            wrapped.body.scope
        );
    }

    /// Save one `dispatch.unit` step for `rule`/`unit` at `status`.
    fn save_unit_step(id: &str, rule: &str, unit: &str, status: NodeStatus) {
        save_unit_step_with_result(id, rule, unit, status, "stop");
    }

    /// (#2454) Same, with the outcome's `result` set: a `Complete` step alone no longer proves a unit reviewed anything.
    fn save_unit_step_with_result(id: &str, rule: &str, unit: &str, status: NodeStatus, result: &str) {
        let output = (status == NodeStatus::Complete).then(|| {
            crate::step_output::Output::wrap(
                "dispatch.unit",
                json!({ "schema_version": "1.1", "unit": unit, "result": result, "findings": 1, "findings_rejected": 0 }),
                crate::step_output::Producer::of(MISSION, "unit-task", id),
            )
            .to_output_string()
            .unwrap()
        });
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: id.into(),
                task_id: format!("unit-{rule}"),
                kind: "dispatch.unit".into(),
                gate: None,
                status,
                config: json!({ "rule": rule, "unit": unit }),
                started_ts: None,
                completed_ts: None,
                output,
                stop_reason: None,
            },
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn coverage_counts_only_rules_and_hunks_whose_unit_completed() {
        let tmp = IsolatedState::new();
        save_phase();
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let rules = [
            ("swallowed-error", "src/a.ts"),
            ("unnamed-predicate", "src/b.ts"),
            ("existing-solution", "src/c.ts"),
            ("union-vs-enum", "src/d.ts"),
            ("shared-symbol-callers", "src/e.ts"),
        ];
        for (rule, file) in rules {
            write_plan_sites(&plan_dir, rule, &[(file, 1)]);
        }
        let diff_path = tmp.path().join("pr.diff");
        diff_with_n_hunks(&diff_path, &["src/a.ts", "src/b.ts", "src/c.ts", "src/d.ts", "src/e.ts"]);

        // The live shape: one unit completed, four errored.
        save_unit_step("unit-step-1", "swallowed-error", "u-0001", NodeStatus::Complete);
        for (i, (rule, _)) in rules.iter().enumerate().skip(1) {
            save_unit_step(&format!("unit-step-{}", i + 1), rule, "u-0001", NodeStatus::Error);
        }

        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        let scope = &wrapped.body.scope;
        assert_eq!(scope.hunks_total, 5, "{scope:?}");
        assert_eq!(
            scope.rules_run,
            vec!["swallowed-error".to_string()],
            "only the rule whose unit completed reviewed anything: {scope:?}"
        );
        assert_eq!(scope.hunks_covered, 1, "four errored units covered nothing: {scope:?}");
        assert_eq!(scope.errored.len(), 4, "and the four are still named: {scope:?}");
        // (#2594) In the crawl summary's word for the same row, not `Error`.
        assert!(scope.errored.iter().all(|e| e.ends_with("(error)")), "{scope:?}");
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn completed_units_across_two_rules_still_dedup_the_same_window() {
        let tmp = IsolatedState::new();
        save_phase();
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        write_plan_sites(&plan_dir, "existing-solution", &[("src/a.ts", 1), ("src/b.ts", 1)]);
        write_plan_sites(&plan_dir, "union-vs-enum", &[("src/a.ts", 1)]);
        let diff_path = tmp.path().join("pr.diff");
        diff_with_n_hunks(&diff_path, &["src/a.ts", "src/b.ts"]);
        save_unit_step("unit-step-1", "existing-solution", "u-0001", NodeStatus::Complete);
        save_unit_step("unit-step-2", "existing-solution", "u-0002", NodeStatus::Complete);
        save_unit_step("unit-step-3", "union-vs-enum", "u-0001", NodeStatus::Complete);

        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(wrapped.body.scope.hunks_covered, 2, "{:?}", wrapped.body.scope);
        assert_eq!(wrapped.body.scope.rules_run.len(), 2, "{:?}", wrapped.body.scope);
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_thermally_skipped_unit_does_not_count_as_reviewed_coverage() {
        let tmp = IsolatedState::new();
        save_phase();
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        write_plan_sites(&plan_dir, "swallowed-error", &[("src/a.ts", 1)]);
        write_plan_sites(&plan_dir, "union-vs-enum", &[("src/b.ts", 1)]);
        let diff_path = tmp.path().join("pr.diff");
        diff_with_n_hunks(&diff_path, &["src/a.ts", "src/b.ts"]);

        // One unit genuinely reviewed its window; the breaker tripped, so
        // the next one completed WITHOUT dispatching.
        save_unit_step("unit-step-1", "swallowed-error", "u-0001", NodeStatus::Complete);
        save_unit_step_with_result("unit-step-2", "union-vs-enum", "u-0001", NodeStatus::Complete, "thermal_stop");

        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        let scope = &wrapped.body.scope;
        assert_eq!(scope.hunks_total, 2, "{scope:?}");
        assert_eq!(
            scope.hunks_covered, 1,
            "the thermally-skipped unit dispatched nothing, so its window is NOT covered: {scope:?}"
        );
        assert_eq!(
            scope.rules_run,
            vec!["swallowed-error".to_string()],
            "a rule whose only unit was skipped did not run: {scope:?}"
        );
        assert!(
            scope.errored.is_empty(),
            "and it is not an ERROR either — nothing failed, the machine got hot: {scope:?}"
        );
    }

    /// (#3171) PR #3170's shape: three windows on the one changelog hunk, three code hunks never planned: 1 of 4.
    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn three_windows_on_one_hunk_cover_one_hunk() {
        let tmp = IsolatedState::new();
        save_phase();
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let window = |start: u64, end: u64| json!({"file": "CHANGELOG.md", "start": start, "end": end});
        for (rule, (start, end)) in [("existing-solution", (77, 137)), ("intent-vs-diff", (82, 133)), ("test-gap", (87, 128))] {
            std::fs::write(
                plan_dir.join(format!("{rule}.json")),
                serde_json::to_string(&json!({"kind": "plan.sites", "body": {"units": [
                    {"id": "u-0001", "kind": "site", "sites": [window(start, end)]}
                ]}}))
                .unwrap(),
            )
            .unwrap();
            save_unit_step(&format!("unit-{rule}"), rule, "u-0001", NodeStatus::Complete);
        }
        let diff_path = tmp.path().join("pr.diff");
        std::fs::write(
            &diff_path,
            "diff --git a/CHANGELOG.md b/CHANGELOG.md\n--- a/CHANGELOG.md\n+++ b/CHANGELOG.md\n@@ -102,1 +102,2 @@\n ctx\n+entry\n\
             diff --git a/big.rs b/big.rs\n--- a/big.rs\n+++ b/big.rs\n@@ -10,1 +10,2 @@\n ctx\n+a\n@@ -400,1 +401,2 @@\n ctx\n+b\n\
             diff --git a/big_tests.rs b/big_tests.rs\n--- a/big_tests.rs\n+++ b/big_tests.rs\n@@ -5,1 +5,2 @@\n ctx\n+c\n",
        )
        .unwrap();

        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        let scope = &wrapped.body.scope;
        assert_eq!((scope.hunks_covered, scope.hunks_total), (1, 4), "{scope:?}");
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_file_every_plan_skipped_reaches_the_scope_as_not_reviewed() {
        let tmp = IsolatedState::new();
        save_phase();
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        for rule in ["intent-vs-diff", "test-gap"] {
            std::fs::write(
                plan_dir.join(format!("{rule}.json")),
                serde_json::to_string(&json!({"kind": "plan.sites", "body": {"units": [],
                    "totals": {"skipped": [{"file": "src/big.rs", "reason": "not valid UTF-8", "source": "app"}]}}}))
                .unwrap(),
            )
            .unwrap();
        }
        let diff_path = tmp.path().join("pr.diff");
        diff_with_n_hunks(&diff_path, &["src/big.rs"]);
        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(wrapped.body.scope.not_reviewed, vec!["src/big.rs (not valid UTF-8)".to_string()], "{:?}", wrapped.body.scope);
    }

    fn write_plan_sites(plan_dir: &std::path::Path, rule: &str, sites: &[(&str, u64)]) {
        let units: Vec<serde_json::Value> = sites
            .iter()
            .enumerate()
            .map(|(i, (file, start))| {
                json!({"id": format!("u-{:04}", i + 1), "kind": "site", "sites": [{"file": file, "start": start}]})
            })
            .collect();
        std::fs::write(
            plan_dir.join(format!("{rule}.json")),
            serde_json::to_string(&json!({ "kind": "plan.sites", "body": { "units": units } })).unwrap(),
        )
        .unwrap();
    }

    fn diff_with_n_hunks(path: &std::path::Path, files: &[&str]) {
        let mut text = String::new();
        for f in files {
            text.push_str(&format!(
                "diff --git a/{f} b/{f}\n--- a/{f}\n+++ b/{f}\n@@ -1,1 +1,2 @@\n foo\n+bar\n"
            ));
        }
        std::fs::write(path, text).unwrap();
    }

    /// (#2310, #3171) A sum across rules would read `min(5, 4) = 4`; the distinct-hunk count is `3`.
    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn hunks_covered_counts_distinct_hunks_not_the_sum_across_rules() {
        let tmp = IsolatedState::new();
        save_phase();
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        write_plan_sites(&plan_dir, "existing-solution", &[("src/a.ts", 2), ("src/b.ts", 1), ("src/c.ts", 2)]);
        write_plan_sites(&plan_dir, "union-vs-enum", &[("src/a.ts", 2), ("src/b.ts", 2)]);
        // Every unit completed: this test is about the dedup arithmetic.
        for (rule, units) in [("existing-solution", 3), ("union-vs-enum", 2)] {
            for u in 1..=units {
                save_unit_step(&format!("unit-{rule}-{u}"), rule, &format!("u-{u:04}"), NodeStatus::Complete);
            }
        }
        let diff_path = tmp.path().join("d.diff");
        diff_with_n_hunks(&diff_path, &["src/a.ts", "src/b.ts", "src/c.ts", "src/d.ts"]);

        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(wrapped.body.scope.rules_run, vec!["existing-solution".to_string(), "union-vs-enum".to_string()]);
        assert_eq!(
            wrapped.body.scope.hunks_covered, 3,
            "3 hunks covered across both rules (5 sites summed, 4 hunks total) — a SUM-based \
             count would wrongly read 4: {:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn hunks_covered_never_exceeds_the_diffs_hunks_when_plans_find_more_windows() {
        let tmp = IsolatedState::new();
        save_phase();
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        write_plan_sites(&plan_dir, "existing-solution", &[("src/a.ts", 1), ("src/a.ts", 2), ("src/c.ts", 1)]);
        // All three units completed: the cap is what this test measures.
        for u in 1..=3 {
            save_unit_step(&format!("unit-es-{u}"), "existing-solution", &format!("u-{u:04}"), NodeStatus::Complete);
        }
        let diff_path = tmp.path().join("d.diff");
        diff_with_n_hunks(&diff_path, &["src/a.ts", "src/b.ts"]);

        let out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(
            wrapped.body.scope.hunks_covered, 1,
            "3 windows, two on src/a.ts's one hunk and one in a file the diff never touched: 1 hunk: {:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_task_naming_an_unrecorded_phase_is_refused_by_name() {
        let _tmp = IsolatedState::new();
        // No `save_phase()` call — the phase record does not exist.
        let err = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains(PHASE), "{err}");
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn deliver_github_review_reads_a_records_gather_step_as_its_own_task_predecessor() {
        // (#2310) Gather and deliver as two steps of one task, wired by the same-task-predecessor `input`, with no literal config.
        let _tmp = IsolatedState::new();
        save_phase();
        findings::materialize(&findings::findings_dir(), &a_finding("sess-a", 1, Some(MISSION))).unwrap();

        let gather_out =
            RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let mut input = BTreeMap::new();
        input.insert("records-gather-step".to_string(), gather_out.output);

        let deliver_step = Step {
            id: "deliver-step".into(),
            task_id: "deliver".into(),
            kind: super::super::deliver_github_review::DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: NodeStatus::Planned,
            config: json!({ "emit": "-" }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let outcome =
            super::super::deliver_github_review::DeliverGithubReviewStepKind.run(&deliver_step, &task(), &input, &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        // (#2310) The deliver step's output is a `{mode, summary, emit}` object; the destination is `emit`.
        let step_output: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(step_output["emit"], json!("-"));
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn the_absence_backstop_flows_from_records_gather_through_to_the_posted_comment() {
        let tmp = IsolatedState::new();
        save_phase();

        // The checked-out tree `plan.sites` would have written: the whole file the hunk never shows.
        let tree = tmp.path().join("checkout").join("app");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("a.ts"), "export function foo() { return 1; }\n").unwrap();

        // The plan `records.gather`'s own `plan_totals` already reads —
        // this packet reads it again for `sources[].tree`.
        let plan_dir = crate::loader::missions_dir().join(MISSION).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(
            plan_dir.join("existing-solution.json"),
            serde_json::to_string(&json!({
                "kind": "plan.sites",
                "schema_version": "1",
                "body": {
                    "schema_version": "1.1",
                    "workspace": "ws",
                    "planned_at": "2026-09-10T00:00:00Z",
                    "sources": [{"id": "app", "sha": "abc123", "ref": "main", "tree": tree.to_string_lossy(), "files_walked": 1}],
                    "units": [],
                    "totals": {"units": 0, "est_tokens": 0, "by_rule": {}, "skipped": [], "edges": []},
                    "rules": ["existing-solution"],
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // A finding claiming `foo()` does not exist (false, per the file above), anchored to a hunk on `a.ts` line 1.
        let finding = findings::build_record(
            "sess-a",
            1,
            "2026-09-10T00:00:00Z".to_string(),
            "create_finding",
            Proposer { handle: "reviewer".into(), model: "test".into(), machine_id: None },
            Scope { mission_id: Some(MISSION.to_string()), phase_id: None, step_id: None },
            Some(crate::ctx(json!({"rule": "existing-solution", "source": "app"}))),
            json!({
                "file": "a.ts", "line": 1, "pattern": "existing-solution", "evidence": "ev",
                "why": "This module does not call `foo()` anywhere in this file."
            }),
        );
        findings::materialize(&findings::findings_dir(), &finding).unwrap();

        let diff_path = tmp.path().join("d.diff");
        std::fs::write(&diff_path, "diff --git a/a.ts b/a.ts\n--- a/a.ts\n+++ a.ts\n@@ -1,1 +1,1 @@\n-old\n+export function foo() { return 1; }\n").unwrap();

        let gather_out = RecordsGatherStepKind
            .run(&step(json!({ "diff_file": diff_path.to_string_lossy() })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        // The backstop's finding-level output before `deliver.github_review`: proves the wiring, not the pure check.
        let wrapped =
            crate::step_output::Output::<GatherOutput>::read(&gather_out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(wrapped.body.absence_backstop.len(), 1, "{:?}", wrapped.body.absence_backstop);
        let note = wrapped.body.absence_backstop.get("sess-a/1").expect("the finding key is flagged");
        assert_eq!(note.token, "foo()");

        let mut input = BTreeMap::new();
        input.insert("records-gather-step".to_string(), gather_out.output);
        let emit_path = tmp.path().join("review.json");
        let deliver_step = Step {
            id: "deliver-step".into(),
            task_id: "deliver".into(),
            kind: super::super::deliver_github_review::DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: NodeStatus::Planned,
            config: json!({ "emit": emit_path.to_string_lossy() }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        super::super::deliver_github_review::DeliverGithubReviewStepKind.run(&deliver_step, &task(), &input, &crate::step_kinds::StepRunCtx::for_test()).unwrap();

        let posted: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&emit_path).unwrap()).unwrap();
        let body = posted["review"]["comments"][0]["body"].as_str().expect("one posted comment");
        // (#1748) The file the caveat names goes through `code_span` too: both are model-authored.
        assert!(
            body.contains("A mechanical check found `foo()` elsewhere in this file, at `a.ts`:1"),
            "the caveat reached the posted comment: {body}"
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn an_unrecognized_kind_that_errored_is_named_not_swallowed() {
        let _tmp = IsolatedState::new();
        save_phase();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "weird-step-1".into(),
                task_id: "weird-task".into(),
                kind: "dispatch.summary".into(),
                gate: None,
                status: NodeStatus::Error,
                config: json!({}),
                started_ts: None,
                completed_ts: None,
                // flow-action-guard:allow — step output prose, not an action
                output: Some("dispatch error".into()),
                stop_reason: None,
            },
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert!(
            wrapped.body.scope.errored.iter().any(|e| e.contains("dispatch.summary") && e.contains("weird-step-1")),
            "an unrecognized kind that errored must still be named: {:?}",
            wrapped.body.scope
        );
        assert!(
            wrapped.body.scope.not_attempted.is_empty(),
            "a generic errored step names no rule — it cannot know one: {:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn an_unrecognized_kind_that_completed_is_not_named_as_errored() {
        let _tmp = IsolatedState::new();
        save_phase();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "weird-step-2".into(),
                task_id: "weird-task-2".into(),
                kind: "dispatch.summary".into(),
                gate: None,
                status: NodeStatus::Complete,
                config: json!({}),
                started_ts: None,
                completed_ts: None,
                output: Some("ok".into()),
                stop_reason: None,
            },
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert!(
            wrapped.body.scope.errored.is_empty(),
            "a completed step of an unrecognized kind is not a failure: {:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn the_gathers_own_in_flight_task_siblings_are_never_named_as_errored() {
        let _tmp = IsolatedState::new();
        save_phase();
        // The gather step ITSELF, persisted `Running` — it hasn't
        // returned at scan time, same task id `task()` names.
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "records-gather-step".into(),
                task_id: "deliver".into(),
                kind: RECORDS_GATHER_KIND.into(),
                gate: None,
                status: NodeStatus::Running,
                config: json!({}),
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            },
        )
        .unwrap();
        // Its sibling deliver step, still `Planned` — scheduled to run
        // right after this gather step, same task.
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "deliver-step".into(),
                task_id: "deliver".into(),
                kind: super::super::deliver_github_review::DELIVER_GITHUB_REVIEW_KIND.into(),
                gate: None,
                status: NodeStatus::Planned,
                config: json!({ "emit": "-" }),
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            },
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert!(
            wrapped.body.scope.errored.is_empty(),
            "the gather step's own in-flight task siblings must never read as failures: {:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_stale_errored_record_for_the_gathers_own_task_is_still_skipped() {
        let _tmp = IsolatedState::new();
        save_phase();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "records-gather-step".into(),
                task_id: "deliver".into(),
                kind: RECORDS_GATHER_KIND.into(),
                gate: None,
                status: NodeStatus::Error,
                config: json!({}),
                started_ts: None,
                completed_ts: None,
                // flow-action-guard:allow — step output prose, not an action
                output: Some("dispatch error".into()),
                stop_reason: None,
            },
        )
        .unwrap();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "deliver-step".into(),
                task_id: "deliver".into(),
                kind: super::super::deliver_github_review::DELIVER_GITHUB_REVIEW_KIND.into(),
                gate: None,
                status: NodeStatus::Abandoned,
                config: json!({ "emit": "-" }),
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            },
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert!(
            wrapped.body.scope.errored.is_empty(),
            "a stale Error/Abandoned record for the gather's OWN task must still be skipped, \
             not named as review/crawl work: {:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_crawl_plan_step_that_errored_names_its_rule_as_not_attempted() {
        let _tmp = IsolatedState::new();
        save_phase();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "plan-step-1".into(),
                task_id: "plan-task".into(),
                kind: SCANNED_CRAWL_PLAN_KIND.into(),
                gate: None,
                status: NodeStatus::Error,
                config: json!({ "rule": "existing-solution" }),
                started_ts: None,
                completed_ts: None,
                // flow-action-guard:allow — step output prose, not an action
                output: Some("dispatch error".into()),
                stop_reason: None,
            },
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert!(
            wrapped.body.scope.not_attempted.contains(&"existing-solution".to_string()),
            "an errored `crawl.plan` step must name its rule as not attempted: {:?}",
            wrapped.body.scope
        );
        assert!(
            wrapped.body.scope.errored.iter().any(|e| e.contains("plan-step-1")),
            "{:?}",
            wrapped.body.scope
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_units_unparseable_output_is_named_unreadable_not_counted_as_clean() {
        let _tmp = IsolatedState::new();
        save_phase();
        crate::lifecycle::save_step(
            MISSION,
            PHASE,
            &Step {
                id: "unit-step-bad".into(),
                task_id: "unit-task-bad".into(),
                kind: "dispatch.unit".into(),
                gate: None,
                status: NodeStatus::Complete,
                config: json!({}),
                started_ts: None,
                completed_ts: None,
                // Not valid `Output::read`-able JSON — the runtime wrote a
                // malformed/truncated envelope.
                output: Some("{ this is not json".into()),
                stop_reason: None,
            },
        )
        .unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert_eq!(
            wrapped.body.scope.refused, 0,
            "an unreadable output contributes no count either way: {:?}",
            wrapped.body.scope
        );
        assert!(
            wrapped.body.unreadable.iter().any(|u| u.contains("unit-step-bad")),
            "the unparseable unit output must be named as unreadable, not treated as clean: {:?}",
            wrapped.body.unreadable
        );
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn an_unreadable_phase_step_directory_is_named_unreadable() {
        let _tmp = IsolatedState::new();
        save_phase();
        let steps_dir = crate::lifecycle::steps_dir(MISSION, PHASE);
        std::fs::create_dir_all(&steps_dir).unwrap();
        std::fs::write(steps_dir.join("corrupt.json"), "{ not valid json at all").unwrap();

        let out = RecordsGatherStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let wrapped = crate::step_output::Output::<GatherOutput>::read(&out.output, RECORDS_GATHER_OUTPUT_KIND).unwrap();
        assert!(
            wrapped.body.unreadable.iter().any(|u| u.contains(PHASE)),
            "an unreadable phase step directory must be named, not silently treated as \
             'nothing to report': {:?}",
            wrapped.body.unreadable
        );
    }
}
