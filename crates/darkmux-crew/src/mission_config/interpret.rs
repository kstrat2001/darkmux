//! (#1284) Config to executable graph. [`interpret`] owns phase-id substitution and `depends_on`/`reads` edges,
//! never `StepKind` construction (#1352); it assumes a valid config, `validate` is separate (contract 7).

use super::{MissionConfig, StepConfig};
use crate::types::{NodeStatus, Step, Task};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Keyed by the [`TaskConfig`]'s own document `id`, which is stable across launches, unlike the composed real id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskOverride {
    pub role_id: Option<String>,
    pub profile_name: Option<String>,
    pub workdir: Option<PathBuf>,
    pub image: Option<String>,
    /// (#3457) The branch the task's worktree is created on, persisted on
    /// `Task::branch` so teardown deletes a name darkmux recorded.
    pub branch: Option<String>,
    /// (#3457) The main repository the task's worktree is created from,
    /// persisted on `Task::repo_root` so teardown never resolves it from the cwd.
    pub repo_root: Option<PathBuf>,
    pub description: Option<String>,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LaunchParams {
    /// A phase absent from this map keeps its document id verbatim.
    pub phase_ids: BTreeMap<String, String>,
    pub task_overrides: BTreeMap<String, TaskOverride>,
    /// Replaces, never merges, the document's own `config`.
    pub step_config_overrides: BTreeMap<String, serde_json::Value>,
    /// (#2310) Applied after `step_config_overrides`, so an explicit override wins, and to every grown copy.
    pub input_values: BTreeMap<String, serde_json::Value>,
}

/// Warnings are always empty since #1550 retired `expand`; the `Vec` stays for a future non-fatal finding.
pub type InterpretedGraph = (Vec<Task>, BTreeMap<String, Step>, Vec<String>);

pub fn interpret(config: &MissionConfig, params: &LaunchParams) -> Result<InterpretedGraph> {
    check_params_reference_the_document(config, params)?;
    let declared: BTreeSet<String> = config.inputs.iter().map(|i| i.name.clone()).collect();

    let mut tasks: Vec<Task> = Vec::new();
    let mut steps: BTreeMap<String, Step> = BTreeMap::new();
    let warnings: Vec<String> = Vec::new();
    // One real id per entry since #1550; a `Vec` so the `depends_on`/`reads` pass can `.extend()` from it.
    let mut expansion_of: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for phase in &config.phases {
        let real_phase_id = substitute_phase_id(&phase.id, params);
        for task_cfg in &phase.tasks {
            // (#2300) A `grow` task is a template minted at the phase boundary, so it maps to zero real ids here and
            // `validate` refuses an edge to it.
            if task_cfg.grow.is_some() {
                expansion_of.insert(task_cfg.id.clone(), Vec::new());
                continue;
            }
            let override_ = params.task_overrides.get(&task_cfg.id);
            let real_task_id = substitute_id(&task_cfg.id, &phase.id, &real_phase_id);
            let mut step_ids = Vec::with_capacity(task_cfg.steps.len());
            for step_cfg in &task_cfg.steps {
                let real_step_id = substitute_id(&step_cfg.id, &phase.id, &real_phase_id);
                step_ids.push(real_step_id.clone());
                let config = step_config_for(step_cfg, params, &declared)?;
                push_step(
                    &mut steps,
                    &real_step_id,
                    &real_task_id,
                    &step_cfg.kind,
                    config,
                    step_cfg.gate.clone(),
                )?;
            }
            let description = task_cfg.description.clone().unwrap_or_default();
            push_task(
                &mut tasks,
                &real_task_id,
                &real_phase_id,
                description,
                task_cfg.display_name.clone(),
                step_ids,
                override_,
                task_cfg.role_id.as_deref(),
                task_cfg.run_on.as_deref(),
            )?;
            expansion_of.insert(task_cfg.id.clone(), vec![real_task_id]);
        }
    }

    // Resolved once `expansion_of` covers the whole document; `reads` resolves like `depends_on` (#1619).
    let real_index: BTreeMap<String, usize> =
        tasks.iter().enumerate().map(|(i, t)| (t.id.clone(), i)).collect();
    for phase in &config.phases {
        for task_cfg in &phase.tasks {
            let resolve = |relation: &str, entries: &[String]| -> anyhow::Result<Vec<String>> {
                let mut resolved: Vec<String> = Vec::new();
                for dep in entries {
                    match expansion_of.get(dep) {
                        Some(real_ids) => resolved.extend(real_ids.iter().cloned()),
                        None => bail!(
                            "task `{}` {relation} unknown task id `{dep}` — the config must \
                             validate cleanly (MissionConfig::validate) before interpretation",
                            task_cfg.id
                        ),
                    }
                }
                Ok(resolved)
            };
            let resolved_depends = resolve("depends_on", &task_cfg.depends_on)?;
            let resolved_reads = resolve("reads", &task_cfg.reads)?;
            if resolved_depends.is_empty() && resolved_reads.is_empty() {
                continue;
            }
            if let Some(real_ids) = expansion_of.get(&task_cfg.id) {
                for real_id in real_ids {
                    if let Some(&idx) = real_index.get(real_id.as_str()) {
                        if !resolved_depends.is_empty() {
                            tasks[idx].depends_on = resolved_depends.clone();
                        }
                        if !resolved_reads.is_empty() {
                            tasks[idx].reads = resolved_reads.clone();
                        }
                    }
                }
            }
        }
    }

    // (#2341) A step id equal to a task id would collide in a later step's `input` map and the predecessor
    // would silently win.
    for step_id in steps.keys() {
        if tasks.iter().any(|t| &t.id == step_id) {
            bail!(
                "interpreted graph: step id `{step_id}` equals a task id; a later step's inputs key reads by task id \
                 and the predecessor by step id, so the two would collide (#2341) - rename one of them"
            );
        }
    }
    Ok((tasks, steps, warnings))
}

/// (#2300) A `grow` template maps to an empty vec here, as inside [`interpret`].
pub fn real_task_ids(
    config: &MissionConfig,
    params: &LaunchParams,
) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for phase in &config.phases {
        let real_phase_id = substitute_phase_id(&phase.id, params);
        for task_cfg in &phase.tasks {
            let real = if task_cfg.grow.is_some() {
                Vec::new()
            } else {
                vec![substitute_id(&task_cfg.id, &phase.id, &real_phase_id)]
            };
            out.insert(task_cfg.id.clone(), real);
        }
    }
    out
}

/// (#2300) The phase-boundary counterpart to [`interpret`] for already-grown copies. `declared`/`collected`
/// resolve the declared-input placeholders a grow template's static keys still carry (#2310).
pub fn interpret_grown(
    grown: &[super::TaskConfig],
    doc_phase_id: &str,
    real_phase_id: &str,
    real_ids: &BTreeMap<String, Vec<String>>,
    declared: &BTreeSet<String>,
    collected: &BTreeMap<String, serde_json::Value>,
) -> Result<(Vec<Task>, BTreeMap<String, Step>)> {
    let mut tasks: Vec<Task> = Vec::new();
    let mut steps: BTreeMap<String, Step> = BTreeMap::new();
    for task_cfg in grown {
        let real_task_id = substitute_id(&task_cfg.id, doc_phase_id, real_phase_id);
        let mut step_ids = Vec::with_capacity(task_cfg.steps.len());
        for step_cfg in &task_cfg.steps {
            let real_step_id = substitute_id(&step_cfg.id, doc_phase_id, real_phase_id);
            step_ids.push(real_step_id.clone());
            let config = super::substitute_step_config(
                &step_cfg.config,
                declared,
                collected,
                &format!("step `{real_step_id}`"),
            )?;
            push_step(
                &mut steps,
                &real_step_id,
                &real_task_id,
                &step_cfg.kind,
                config,
                step_cfg.gate.clone(),
            )?;
        }
        push_task(
            &mut tasks,
            &real_task_id,
            real_phase_id,
            task_cfg.description.clone().unwrap_or_default(),
            task_cfg.display_name.clone(),
            step_ids,
            None,
            task_cfg.role_id.as_deref(),
            task_cfg.run_on.as_deref(),
        )?;
        let resolve = |relation: &str, entries: &[String]| -> Result<Vec<String>> {
            let mut resolved: Vec<String> = Vec::new();
            for dep in entries {
                match real_ids.get(dep) {
                    Some(ids) => resolved.extend(ids.iter().cloned()),
                    None => bail!(
                        "grown task `{}` {relation} unknown task id `{dep}` — the config must \
                         validate cleanly (MissionConfig::validate) before interpretation",
                        task_cfg.id
                    ),
                }
            }
            Ok(resolved)
        };
        let last = tasks.last_mut().expect("just pushed");
        last.depends_on = resolve("depends_on", &task_cfg.depends_on)?;
        last.reads = resolve("reads", &task_cfg.reads)?;
    }
    Ok((tasks, steps))
}

/// (#1284) A launcher key that matches nothing would silently revert the operator's resolved value to the
/// document's static one, so it fails the launch.
fn check_params_reference_the_document(config: &MissionConfig, params: &LaunchParams) -> Result<()> {
    let phase_ids: std::collections::BTreeSet<&str> =
        config.phases.iter().map(|p| p.id.as_str()).collect();
    let mut task_ids = std::collections::BTreeSet::new();
    let mut step_ids = std::collections::BTreeSet::new();
    for phase in &config.phases {
        for task_cfg in &phase.tasks {
            task_ids.insert(task_cfg.id.as_str());
            for step_cfg in &task_cfg.steps {
                step_ids.insert(step_cfg.id.as_str());
            }
        }
    }

    for key in params.phase_ids.keys() {
        if !phase_ids.contains(key.as_str()) {
            bail!(
                "LaunchParams.phase_ids names phase id `{key}`, which does not exist in \
                 mission config `{}` — a dangling key would silently leave the document's \
                 placeholder ids in persisted artifacts",
                config.id
            );
        }
    }
    for key in params.task_overrides.keys() {
        if !task_ids.contains(key.as_str()) {
            bail!(
                "LaunchParams.task_overrides names task id `{key}`, which does not exist in \
                 mission config `{}` — a dangling key would silently discard the launcher's \
                 override",
                config.id
            );
        }
    }
    for key in params.step_config_overrides.keys() {
        if !step_ids.contains(key.as_str()) {
            bail!(
                "LaunchParams.step_config_overrides names step id `{key}`, which does not \
                 exist in mission config `{}` — a dangling key would silently discard the \
                 launcher's override and run with the document's static step config",
                config.id
            );
        }
    }
    Ok(())
}

fn substitute_phase_id(doc_phase_id: &str, params: &LaunchParams) -> String {
    params
        .phase_ids
        .get(doc_phase_id)
        .cloned()
        .unwrap_or_else(|| doc_phase_id.to_string())
}

/// Requires the literal `-` separator, so a phase id `build` never matches `buildup-task`.
fn substitute_id(id: &str, doc_phase_id: &str, real_phase_id: &str) -> String {
    if real_phase_id == doc_phase_id {
        return id.to_string();
    }
    let prefix = format!("{doc_phase_id}-");
    match id.strip_prefix(prefix.as_str()) {
        Some(rest) => format!("{real_phase_id}-{rest}"),
        None => id.to_string(),
    }
}

/// (#2310) An explicit override is already resolved and is never re-substituted.
fn step_config_for(
    step_cfg: &StepConfig,
    params: &LaunchParams,
    declared: &BTreeSet<String>,
) -> Result<serde_json::Value> {
    if let Some(overridden) = params.step_config_overrides.get(&step_cfg.id) {
        return Ok(overridden.clone());
    }
    super::substitute_step_config(&step_cfg.config, declared, &params.input_values, &format!("step `{}`", step_cfg.id))
}

#[allow(clippy::too_many_arguments)]
fn push_task(
    tasks: &mut Vec<Task>,
    real_task_id: &str,
    real_phase_id: &str,
    description: String,
    display_name: Option<String>,
    step_ids: Vec<String>,
    override_: Option<&TaskOverride>,
    doc_role_id: Option<&str>,
    doc_run_on: Option<&[String]>,
) -> Result<()> {
    // (#1284) Final ids must be unique: a phase-id substitution collision would produce same-id pairs.
    if tasks.iter().any(|t| t.id == real_task_id) {
        bail!("interpreted graph produced duplicate task id `{real_task_id}`");
    }
    let role_id = override_
        .and_then(|o| o.role_id.clone())
        .or_else(|| doc_role_id.map(String::from));
    let description = override_.and_then(|o| o.description.clone()).unwrap_or(description);
    let display_name = override_.and_then(|o| o.display_name.clone()).or(display_name);
    let profile_name = override_.and_then(|o| o.profile_name.clone());
    let workdir = override_.and_then(|o| o.workdir.clone());
    let image = override_.and_then(|o| o.image.clone());
    let branch = override_.and_then(|o| o.branch.clone());
    let repo_root = override_.and_then(|o| o.repo_root.clone());
    tasks.push(Task {
        id: real_task_id.to_string(),
        phase_id: real_phase_id.to_string(),
        description,
        display_name,
        step_ids,
        depends_on: Vec::new(),
        reads: Vec::new(),
        role_id,
        profile_name,
        workdir,
        image,
        branch,
        repo_root,
        run_on: doc_run_on.map(|v| v.to_vec()).unwrap_or_else(crate::types::default_run_on),
    });
    Ok(())
}

fn push_step(
    steps: &mut BTreeMap<String, Step>,
    real_step_id: &str,
    real_task_id: &str,
    kind: &str,
    config: serde_json::Value,
    gate: Option<String>,
) -> Result<()> {
    let step = Step {
        id: real_step_id.to_string(),
        task_id: real_task_id.to_string(),
        kind: kind.to_string(),
        gate,
        status: NodeStatus::Planned,
        config,
        started_ts: None,
        completed_ts: None,
        output: None,
        stop_reason: None,
    };
    // (#1284) The steps map would silently keep one of two same-id steps.
    if steps.insert(real_step_id.to_string(), step).is_some() {
        bail!("interpreted graph produced duplicate step id `{real_step_id}`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission_config::{PhaseConfig, TaskConfig};
    use std::collections::BTreeMap as Map;

    fn step(id: &str, kind: &str, config: serde_json::Value) -> StepConfig {
        StepConfig { id: id.to_string(), kind: kind.to_string(), config, gate: None, enabled: None, extras: Map::new() }
    }

    fn gated_step(id: &str, kind: &str, config: serde_json::Value, gate: &str) -> StepConfig {
        StepConfig { gate: Some(gate.to_string()), ..step(id, kind, config) }
    }

    fn task(id: &str, depends_on: &[&str], role_id: Option<&str>, steps: Vec<StepConfig>) -> TaskConfig {
        TaskConfig {
            excludes: Vec::new(),
            enabled: None,
            id: id.to_string(),
            description: Some(format!("do {id}")),
            display_name: None,
            depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
            reads: Vec::new(),
            role_id: role_id.map(String::from),
            run_on: None,
            steps,
            grow: None,
            extras: Map::new(),
        }
    }

    fn phase(id: &str, tasks: Vec<TaskConfig>) -> PhaseConfig {
        PhaseConfig { id: id.to_string(), description: None, display_name: None, tasks, enabled: None, extras: Map::new() }
    }

    fn doc(phases: Vec<PhaseConfig>) -> MissionConfig {
        MissionConfig {
            id: "m".to_string(),
            name: "M".to_string(),
            description: None,
            schema_version: None,
            inputs: Vec::new(),
            phases,
            cmd: None,
            outcome_from: None,
            source_input: None,
            ticket: None,
            extras: Map::new(),
        }
    }

    #[test]
    fn fixed_ids_pass_throucmdatim_when_phase_id_differs() {
        let cfg = doc(vec![phase(
            "investigate",
            vec![task("review-bundle-task", &[], None, vec![step("review-bundle-step", "example.bundle", serde_json::Value::Null)])],
        )]);
        let mut phase_ids = Map::new();
        phase_ids.insert("investigate".to_string(), "pr-review-123-investigate".to_string());
        let params = LaunchParams { phase_ids, ..Default::default() };

        let (tasks, steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "review-bundle-task", "fixed ids stay verbatim");
        assert_eq!(tasks[0].phase_id, "pr-review-123-investigate", "Task.phase_id is still the REAL phase id");
        assert_eq!(steps["review-bundle-step"].kind, "example.bundle");
    }

    #[test]
    fn placeholder_prefix_ids_substitute_the_real_phase_id() {
        let cfg = doc(vec![phase(
            "build",
            vec![task("build-coder", &[], Some("coder"), vec![step("build-coder-step", "mission.coder", serde_json::Value::Null)])],
        )]);
        let mut phase_ids = Map::new();
        phase_ids.insert("build".to_string(), "s1".to_string());
        let params = LaunchParams { phase_ids, ..Default::default() };

        let (tasks, steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(tasks[0].id, "s1-coder");
        assert_eq!(tasks[0].phase_id, "s1");
        assert!(steps.contains_key("s1-coder-step"));
    }

    #[test]
    fn task_overrides_apply_role_workdir_image_and_description() {
        let cfg = doc(vec![phase(
            "build",
            vec![task("build-coder", &[], Some("coder"), vec![step("build-coder-step", "mission.coder", serde_json::Value::Null)])],
        )]);
        let mut phase_ids = Map::new();
        phase_ids.insert("build".to_string(), "s1".to_string());
        let mut task_overrides = Map::new();
        task_overrides.insert(
            "build-coder".to_string(),
            TaskOverride {
                role_id: Some("reviewer-bot".to_string()),
                workdir: Some(PathBuf::from("/tmp/wt")),
                image: Some("rust:slim".to_string()),
                branch: Some("darkmux/s1".to_string()),
                repo_root: Some(PathBuf::from("/repo")),
                description: Some("dispatch `reviewer-bot` into the worktree".to_string()),
                ..Default::default()
            },
        );
        let params = LaunchParams { phase_ids, task_overrides, ..Default::default() };

        let (tasks, _steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(tasks[0].role_id.as_deref(), Some("reviewer-bot"));
        assert_eq!(tasks[0].workdir, Some(PathBuf::from("/tmp/wt")));
        assert_eq!(tasks[0].image.as_deref(), Some("rust:slim"));
        assert_eq!(tasks[0].branch.as_deref(), Some("darkmux/s1"), "(#3457) persisted for finalize/abort");
        assert_eq!(tasks[0].repo_root, Some(PathBuf::from("/repo")), "(#3457) persisted for finalize/abort");
        assert_eq!(tasks[0].description, "dispatch `reviewer-bot` into the worktree");
    }

    #[test]
    fn doc_role_id_survives_when_no_override_is_supplied() {
        let cfg = doc(vec![phase(
            "build",
            vec![task("build-verify", &["build-coder"], Some("code-reviewer"), vec![step("build-verify-step", "mission.verify", serde_json::Value::Null)]),
                 task("build-coder", &[], Some("coder"), vec![step("build-coder-step", "mission.coder", serde_json::Value::Null)])],
        )]);
        let mut phase_ids = Map::new();
        phase_ids.insert("build".to_string(), "s1".to_string());
        let params = LaunchParams { phase_ids, ..Default::default() };

        let (tasks, _steps, _warnings) = interpret(&cfg, &params).unwrap();
        let verify = tasks.iter().find(|t| t.id == "s1-verify").unwrap();
        assert_eq!(verify.role_id.as_deref(), Some("code-reviewer"));
    }


    #[test]
    fn task_display_name_survives_from_the_document_when_no_override_is_supplied() {
        let mut t = task("build-coder", &[], Some("coder"), vec![step("build-coder-step", "mission.coder", serde_json::Value::Null)]);
        t.display_name = Some("Build".to_string());
        let cfg = doc(vec![phase("build", vec![t])]);
        let mut phase_ids = Map::new();
        phase_ids.insert("build".to_string(), "s1".to_string());
        let params = LaunchParams { phase_ids, ..Default::default() };

        let (tasks, _steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(tasks[0].display_name.as_deref(), Some("Build"));
    }

    #[test]
    fn task_display_name_is_none_when_the_document_does_not_set_one() {
        let cfg = doc(vec![phase(
            "build",
            vec![task("build-coder", &[], Some("coder"), vec![step("build-coder-step", "mission.coder", serde_json::Value::Null)])],
        )]);
        let mut phase_ids = Map::new();
        phase_ids.insert("build".to_string(), "s1".to_string());
        let params = LaunchParams { phase_ids, ..Default::default() };

        let (tasks, _steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(tasks[0].display_name, None, "no display_name in the doc -> None, renderers fall back to id");
    }

    #[test]
    fn task_override_display_name_wins_over_the_document_default() {
        let mut t = task("build-coder", &[], Some("coder"), vec![step("build-coder-step", "mission.coder", serde_json::Value::Null)]);
        t.display_name = Some("Build".to_string());
        let cfg = doc(vec![phase("build", vec![t])]);
        let mut phase_ids = Map::new();
        phase_ids.insert("build".to_string(), "s1".to_string());
        let mut task_overrides = Map::new();
        task_overrides.insert(
            "build-coder".to_string(),
            TaskOverride { display_name: Some("Ship it".to_string()), ..Default::default() },
        );
        let params = LaunchParams { phase_ids, task_overrides, ..Default::default() };

        let (tasks, _steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(tasks[0].display_name.as_deref(), Some("Ship it"));
    }

    #[test]
    fn step_config_override_replaces_the_document_default() {
        let cfg = doc(vec![phase(
            "adjudicate",
            vec![task(
                "judge-task",
                &[],
                None,
                vec![step("judge-step", "dispatch.map", serde_json::json!({"concurrency": 1}))],
            )],
        )]);
        let mut step_config_overrides = Map::new();
        step_config_overrides.insert("judge-step".to_string(), serde_json::json!({"concurrency": 5}));
        let params = LaunchParams { step_config_overrides, ..Default::default() };

        let (_tasks, steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(steps["judge-step"].config, serde_json::json!({"concurrency": 5}));
    }

    #[test]
    fn step_config_falls_back_to_document_default_when_not_overridden() {
        let cfg = doc(vec![phase(
            "adjudicate",
            vec![task(
                "judge-task",
                &[],
                None,
                vec![step("judge-step", "dispatch.map", serde_json::json!({"concurrency": 1}))],
            )],
        )]);
        let params = LaunchParams::default();

        let (_tasks, steps, _warnings) = interpret(&cfg, &params).unwrap();
        assert_eq!(steps["judge-step"].config, serde_json::json!({"concurrency": 1}));
    }


    #[test]
    fn cross_phase_depends_on_resolves_across_phases() {
        let cfg = doc(vec![
            phase(
                "investigate",
                vec![task("review-dedup-task", &[], None, vec![step("review-dedup-step", "example.dedup", serde_json::Value::Null)])],
            ),
            phase(
                "report",
                vec![
                    task("review-verify-task", &["review-dedup-task"], None, vec![step("review-verify-step", "example.verify", serde_json::Value::Null)]),
                    task(
                        "review-synthesis-task",
                        &["review-dedup-task", "review-verify-task"],
                        None,
                        vec![step("review-synthesis-step", "example.synthesis", serde_json::Value::Null)],
                    ),
                ],
            ),
        ]);
        let (tasks, _steps, _warnings) = interpret(&cfg, &LaunchParams::default()).unwrap();
        let by_id: BTreeMap<&str, &Task> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
        assert_eq!(
            by_id["review-synthesis-task"].depends_on,
            vec!["review-dedup-task".to_string(), "review-verify-task".to_string()]
        );
    }

    #[test]
    fn dangling_depends_on_errors_rather_than_panicking() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &["ghost"], None, vec![step("s1", "dispatch.internal", serde_json::Value::Null)])],
        )]);
        let err = interpret(&cfg, &LaunchParams::default()).unwrap_err();
        assert!(err.to_string().contains("ghost"));
    }

    #[test]
    fn every_produced_step_has_planned_status_and_no_timestamps() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &[], None, vec![step("s1", "dispatch.internal", serde_json::Value::Null)])],
        )]);
        let (_tasks, steps, _warnings) = interpret(&cfg, &LaunchParams::default()).unwrap();
        let s = &steps["s1"];
        assert_eq!(s.status, NodeStatus::Planned);
        assert!(s.started_ts.is_none());
        assert!(s.completed_ts.is_none());
        assert!(s.output.is_none());
    }


    #[test]
    fn interpret_threads_the_gate_field_onto_the_executable_step_verbatim() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task(
                "t1",
                &[],
                None,
                vec![gated_step("s1", "procedural.noop", serde_json::Value::Null, "operator")],
            )],
        )]);
        let (_tasks, steps, _warnings) = interpret(&cfg, &LaunchParams::default()).unwrap();
        assert_eq!(steps["s1"].gate.as_deref(), Some("operator"));
    }

    #[test]
    fn interpret_leaves_gate_none_for_an_ungated_step() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &[], None, vec![step("s1", "procedural.noop", serde_json::Value::Null)])],
        )]);
        let (_tasks, steps, _warnings) = interpret(&cfg, &LaunchParams::default()).unwrap();
        assert_eq!(steps["s1"].gate, None);
    }


    fn simple_doc() -> MissionConfig {
        doc(vec![phase(
            "p1",
            vec![task("t1", &[], None, vec![step("s1", "dispatch.internal", serde_json::Value::Null)])],
        )])
    }

    #[test]
    fn dangling_task_override_key_bails_naming_the_key() {
        let mut task_overrides = Map::new();
        task_overrides.insert("t1-typo".to_string(), TaskOverride::default());
        let params = LaunchParams { task_overrides, ..Default::default() };
        let err = interpret(&simple_doc(), &params).unwrap_err();
        assert!(err.to_string().contains("t1-typo"), "{err:#}");
    }

    #[test]
    fn dangling_step_config_override_key_bails_naming_the_key() {
        let mut step_config_overrides = Map::new();
        step_config_overrides.insert("review-judge-step-typo".to_string(), serde_json::json!({"concurrency": 4}));
        let params = LaunchParams { step_config_overrides, ..Default::default() };
        let err = interpret(&simple_doc(), &params).unwrap_err();
        assert!(err.to_string().contains("review-judge-step-typo"), "{err:#}");
    }

    #[test]
    fn dangling_phase_id_key_bails_naming_the_key() {
        let mut phase_ids = Map::new();
        phase_ids.insert("p1-typo".to_string(), "real-p1".to_string());
        let params = LaunchParams { phase_ids, ..Default::default() };
        let err = interpret(&simple_doc(), &params).unwrap_err();
        assert!(err.to_string().contains("p1-typo"), "{err:#}");
    }

    // (#1550) The duplicate-id guard (`push_task`/`push_step`) has no isolated test: no known path reaches it.

    #[test]
    fn a_step_id_equal_to_a_task_id_is_refused() {
        let cfg = doc(vec![phase(
            "p",
            vec![
                task("a", &[], None, vec![step("a-step", "procedural.noop", serde_json::json!({}))]),
                task("multi", &["a"], None, vec![
                    step("a", "procedural.noop", serde_json::json!({})),
                    step("multi-2", "procedural.noop", serde_json::json!({})),
                ]),
            ],
        )]);
        let err = interpret(&cfg, &LaunchParams::default()).expect_err("a step id equal to a task id must be refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("step id `a`") && msg.contains("task id"), "{msg}");
    }

}
