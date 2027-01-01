//! The coder-phase path stops at its sign-off gate with the phase Running and never finalizes. Why: #1284.
//! A graph naming a step kind no registry constructs is minted but not dispatched (exit 4). Why: #2310.

use crate::crew;
use crate::fleet;
use crate::flow;
use crate::coder_phase;
use anyhow::{anyhow, bail, Context, Result};
use crew::mission_config::{self, FindingSeverity, LaunchParams, MissionConfig, TaskOverride};
use crew::types::{Mission, MissionSpec, MissionStatus, NodeStatus, Phase, PhaseStatus, Step};
use darkmux_flow::payload::{GrowReason, MissionGrowPayload, ReviewVerdict, RunPayload, StepResultPayload};
use darkmux_types::session_id::{RunId, SessionId};
use darkmux_types::style;
use std::any::Any;
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Structural routing only: validation and execution resolve through `all_step_kinds`. Why: #1530.
const CODER_PHASE_TIER3_KINDS: &[&str] = &["mission.worktree", "mission.coder", "mission.verify"];

/// Inputs this launcher reads in Rust rather than through `{{name}}` substitution. Each entry must be a real read here,
/// or the unreferenced-input check misses an inert knob. Why: #2384.
const LAUNCHER_CONSUMED_INPUTS: &[&str] = &[
    "args",
    "base",
    "branch",
    "dry_run",
    "image",
    "mission_id",
    "mod_seat_profile",
    "profiles",
    "role",
    "rules",
    "workdir",
];

/// Read only by the coder brief: in a config with no coder step, `task` means what its author says. Why: #4007.
const CODER_TASK_INPUT: &str = "task";

pub(crate) fn reads_coder_task(config: &MissionConfig) -> bool {
    task_id_declaring_step_kind(config, "mission.coder").is_some()
}

fn launcher_inputs(always: &[&'static str], config: &MissionConfig) -> Vec<&'static str> {
    let mut names = always.to_vec();
    if reads_coder_task(config) {
        names.push(CODER_TASK_INPUT);
    }
    names
}

/// The built-in's own phase description says nothing about the work. Why: #4007.
const BUILTIN_CODER_PHASE_DESCRIPTION: &str =
    "prepare the phase worktree, dispatch a specialist role into it, run mechanical verify";

/// Assembled in the binary: only here are the crew, lab and coder-phase kind families all visible. Why: #1530.
/// `mission_config_cli::show` builds the same registry. Why: #1860.
pub(crate) fn all_step_kinds() -> Result<crew::step_kinds::StepKindRegistry> {
    let registry = crew::step_kinds::StepKindRegistry::with_builtins();
    register_coder_phase_step_kinds(&registry).context("registering coder-phase step kinds")?;
    // Why: #2298.
    darkmux_lab::crawl::plan_step::register_crawl_kinds(&registry).context("registering crawl step kinds")?;
    crew::step_kinds::register_records_gather_kind(&registry).context("registering records.gather")?;
    crew::step_kinds::register_deliver_kind(&registry).context("registering deliver.github_review")?;
    crew::step_kinds::register_mods_gate_kind(&registry).context("registering mods.gate")?;
    Ok(registry)
}

/// Every config-validating surface checks against this, never a narrower kind set. Why: #2312.
pub(crate) fn kind_catalog() -> Result<darkmux_crew::mission_config::KindCatalog> {
    Ok(all_step_kinds()?.catalog())
}

/// Only the user tier is operator-owned; an on-disk copy of a shipped config is builtin. Why: #1562.
fn spec_origin_for(source: crew::mission_config::MissionConfigSource) -> crew::types::MissionSpecOrigin {
    match source {
        crew::mission_config::MissionConfigSource::User => crew::types::MissionSpecOrigin::UserConfig,
        _ => crew::types::MissionSpecOrigin::Builtin,
    }
}

/// Both stdin and stdout must be terminals: a redirected stdout would hide the prompt and look like a hang. Why: #1684.
fn cli_gate_handler() -> Box<crew::gate::GateHandler<'static>> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        Box::new(crew::gate::tty_prompt_handler())
    } else {
        Box::new(crew::gate::refusal_handler())
    }
}

/// The same `gh.verb.executed` record `acp_panel::run_ephemeral` emits, so the two entry points never drift. Why: #1685.
fn emit_launch_cmd_audit(
    config: &MissionConfig,
    collected: &BTreeMap<String, serde_json::Value>,
    run: &RunId,
    gate_confirmed: Option<bool>,
    success: bool,
) {
    let Some(verb) = config.cmd.as_deref() else { return };
    let args = collected.get("args").and_then(|v| v.as_str()).unwrap_or("");
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    crate::acp_panel::emit_cmd_audit(verb, args, &cwd, gate_confirmed, success, run);
}

pub(crate) fn run_record(
    level: flow::Level,
    config_id: &str,
    run: &RunId,
    payload: darkmux_flow::Payload,
) -> flow::FlowRecord {
    flow::FlowRecord::for_session_with(
        &SessionId::run(run.clone()),
        level,
        flow::Category::Work,
        flow::Stage::Dispatch,
        payload,
        config_id,
    )
}

/// Every launch gets the pair, whether or not it dispatches a model. Why: #1877.
pub(crate) fn run_bookend_record(
    edge: flow::Edge,
    config_id: &str,
    run: &RunId,
    payload: darkmux_flow::payload::RunPayload,
) -> flow::FlowRecord {
    let level = match edge {
        flow::Edge::Start | flow::Edge::Complete => flow::Level::Info,
        flow::Edge::Error => flow::Level::Error,
    };
    let payload = match edge {
        flow::Edge::Start => darkmux_flow::Payload::RunStart(payload),
        flow::Edge::Complete => darkmux_flow::Payload::RunComplete(payload),
        flow::Edge::Error => darkmux_flow::Payload::RunError(payload),
    };
    run_record(level, config_id, run, payload)
}



/// Promises the run session's beat only once that beat's first write landed. Why: #3125.
fn run_start_payload(mission_presence: Option<&flow::session_presence::SessionEmitter>) -> RunPayload {
    RunPayload { beats: flow::session_presence::beats(mission_presence), ..RunPayload::default() }
}

fn run_close_payload(status: crew::envelope::MissionOutcomeStatus, ok: bool) -> RunPayload {
    RunPayload { status: Some(format!("{status:?}")), ..RunPayload::ended(ok) }
}

fn close_run_with_error<S: flow::BookendSink + ?Sized>(
    bookend: &mut flow::BookendGuard<'_, S>,
    config_id: &str,
    run: &RunId,
    err: &anyhow::Error,
) {
    bookend.close(
        "run",
        run_bookend_record(flow::Edge::Error, config_id, run, RunPayload::failed(format!("{err:#}"))),
    );
}

/// Shared with the surfaces that list launchable configs, so a list never offers what a launch refuses. Why: #3923.
pub(crate) fn preflight_launch() -> Result<()> {
    darkmux_crew::user_files::preflight(darkmux_types::config_enum::Scope::MissionLaunch)?;
    Ok(())
}

/// Each step's own config, then the checks [`preflight_launch`] makes on every registry a step names. Why: #3771.
fn check_resolved_steps(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    mission_config::check_resolved_step_configs(config, collected)?;
    for path in mission_config::named_registries(config, collected) {
        darkmux_crew::user_files::preflight_with(darkmux_types::config_enum::Scope::MissionLaunch, Some(&path))
            .map_err(|refusal| anyhow!("{refusal}\n  read from {path}, which a step names in `config_path`"))?;
    }
    Ok(())
}

/// Bad enum config refuses before the `--dry-run` short-circuit; `--force` does not waive it. Why: #2947.
pub(crate) fn resolve_config(config_id: &str) -> Result<mission_config::LoadedMissionConfig> {
    fleet::validate_identifier("config_id", config_id)?;
    preflight_launch()?;
    mission_config::load(config_id).with_context(|| {
        format!(
            "loading mission config \"{config_id}\": note: a user-tier copy \
             (~/.darkmux/mission-configs/{config_id}.json) or an on-disk template overrides \
             an embedded built-in; the failing file is named above if one was found"
        )
    })
}

/// `operator_supplied` is captured before defaults land, so the inert-input checks can tell the two apart. Why: #2386.
#[derive(Debug)]
pub(crate) struct ResolvedInputs {
    pub collected: BTreeMap<String, serde_json::Value>,
    pub operator_supplied: std::collections::BTreeSet<String>,
}

/// Document defaults land before every consumer. Why: #2310.
pub(crate) fn resolve_inputs(
    config: &MissionConfig,
    input_file: Option<&Path>,
    params: &[String],
) -> Result<ResolvedInputs> {
    let mut collected = collect_inputs(input_file, params)?;
    refuse_undeclared_inputs(config, &collected)?;
    let operator_supplied: std::collections::BTreeSet<String> = collected.keys().cloned().collect();
    for warning in launcher_owned_warnings(config, &operator_supplied) {
        eprintln!("{}", style::warn(&warning));
    }
    collected.retain(|name, _| !launcher_owns(config, name));
    apply_input_defaults(config, &mut collected);
    refuse_bad_inputs(config, &collected)?;
    Ok(ResolvedInputs { collected, operator_supplied })
}

fn launcher_owns(config: &MissionConfig, name: &str) -> bool {
    config.inputs.iter().any(|i| i.is_launcher_supplied() && i.name == name)
}

/// The launcher fills these whatever the operator passes. Why: #3809.
fn launcher_owned_warnings(config: &MissionConfig, supplied: &std::collections::BTreeSet<String>) -> Vec<String> {
    supplied
        .iter()
        .filter(|name| launcher_owns(config, name))
        .map(|name| format!("input `{name}` is ignored: darkmux gives every launch its own id. Drop it from this command."))
        .collect()
}

pub fn launch(
    config_id: &str,
    input_file: Option<&Path>,
    params: &[String],
    timeout_seconds: Option<u32>,
) -> Result<i32> {
    // Before the config load: a hang there must still leave a liveness marker. Why: #1311.
    darkmux_types::dispatch_liveness::liveness("process-start");
    // At launch entry and monotonic, so the duration covers the whole run. Why: #2678.
    let run_started = std::time::Instant::now();
    let loaded = resolve_config(config_id)?;
    let config = &loaded.config;

    // Checked before any other work, as on the panel route. Why: #1685.
    if let Some(reason) = mission_config::check_cmd(config) {
        bail!("mission launch: {reason}");
    }

    // Unknown kinds warn rather than error. Why: #1284, #1530.
    let registry = all_step_kinds()?;
    let known_ids = registry.ids();
    let known_kinds: Vec<&str> = known_ids.iter().map(String::as_str).collect();
    let findings = config.validate_with(&registry.catalog());
    let errors: Vec<_> = findings.iter().filter(|f| f.severity == FindingSeverity::Error).collect();
    if !errors.is_empty() {
        let msg = errors.iter().map(|f| f.to_string()).collect::<Vec<_>>().join("\n");
        bail!("mission launch: config \"{config_id}\" failed validation:\n{msg}");
    }
    for f in findings.iter().filter(|f| f.severity == FindingSeverity::Warning) {
        eprintln!("{}", style::warn(&f.to_string()));
    }

    println!(
        "{}",
        style::header(&format!(
            "▶ mission launch — {} ({} tier)",
            config_id,
            loaded.source
        ))
    );

    let ResolvedInputs { mut collected, operator_supplied } = resolve_inputs(config, input_file, params)?;

    // Before `--dry-run` and before any mint, so a dry run refuses the same. Why: #3656.
    refuse_bad_launch_overrides(config, &collected)?;

    // Injected before mint and interpret, so a direct launch matches the panel route. Why: #1685.
    let mut config_owned = config.clone();
    mission_config::inject_panel_args_task_if_referenced(
        &mut config_owned,
        collected.get("args").and_then(|v| v.as_str()).unwrap_or(""),
    );
    // Disabled items and unselected rules are pruned before anything mints; the snapshot keeps the original. Why: #2299, #2301.
    let config_as_declared: &MissionConfig = &config_owned;
    let (config_pruned, prune_report) = prune_for_launch(config_as_declared, &collected)?;
    let config: &MissionConfig = &config_pruned;

    // Checked before minting, so a bad config leaves no half-launched instance. Why: #1284.
    if config_uses_coder_phase_kinds(config) {
        precheck_coder_phase_inputs(config, &collected)?;
        fix_workdir(&mut collected)?;
    }

    // Structural, any config on any input, never keyed on a config id. Why: #2310.
    for input in &config.inputs {
        if input.ignored == Some(true) && collected.contains_key(&input.name) {
            let reason = input.ignored_reason.as_deref().unwrap_or("it has no effect on this config");
            eprintln!(
                "{}",
                darkmux_types::style::warn(&format!(
                    "input `{}` is ignored by \"{config_id}\" — {reason}",
                    input.name
                ))
            );
        }
    }

    // Redundant with `validate` by design: a call site that does not bail on Error findings must not skip it. Why: #2310.
    mission_config::check_placeholders_declared(config)?;

    // Fresh per launch, never derived from inputs; `spec_fingerprint` groups like runs. Why: #1503.
    // Minted before the placeholder checks, because the launcher supplies `{{mission_id}}`.
    let mission_id = mint_run_id(config_id)?;
    let inputs_fingerprint = spec_fingerprint(&collected)?;
    if config.inputs.iter().any(mission_config::MissionInput::is_launcher_supplied) {
        collected.insert("mission_id".to_string(), serde_json::Value::String(mission_id.clone()));
    }

    // Before `--dry-run` and before any mint. Why: #2310.
    mission_config::check_embedded_inputs_collected(config, &collected)?;

    check_resolved_steps(config, &collected)?;

    // Run against the unpruned document: pruning would flag an input whose only reference was pruned away. Why: #2384.
    // Supplied and inert refuses; declared or defaulted and inert only warns. Why: #2386.
    let consumed_by_launcher = launcher_inputs(LAUNCHER_CONSUMED_INPUTS, config_as_declared);
    for name in mission_config::unreferenced_inputs(config_as_declared, &consumed_by_launcher) {
        if operator_supplied.contains(&name) {
            continue;
        }
        let msg = declared_inert_input_warning(config_id, &name, collected.contains_key(&name));
        eprintln!("{}", darkmux_types::style::warn(&msg));
    }
    mission_config::check_supplied_inert_inputs(
        config_as_declared,
        &consumed_by_launcher,
        &operator_supplied,
    )?;

    // From here a dry run mints nothing, emits nothing and dispatches nothing. Why: #1959.
    if bool_param(&collected, "dry_run") {
        print_dry_run_graph(config, &collected);
        return Ok(0);
    }

    // After the `--dry-run` short-circuit, so a dry run is never refused on thermal grounds. Why: #2112.
    crate::preflight::check_power_posture(params)?;
    let _sleep_assertion = darkmux_crew::sleep_assertion::SleepAssertion::hold(&format!("darkmux mission {config_id}"));

    // Before the first disk write of the launch. Why: #2131.
    crate::launch_guard::arm();

    // Expiry marks the same interrupt a SIGTERM would; `_wall_clock_guard` must live to the end. Why: #2678.
    let wall_clock_bound_seconds = darkmux_types::config_access::mission_wall_clock_timeout_seconds();
    let _wall_clock_guard = crate::launch_guard::spawn_wall_clock_watchdog(run_started, wall_clock_bound_seconds);

    let run = RunId::mission(mission_id.clone())?;
    let spec = MissionSpec {
        config_id: config_id.to_string(),
        inputs_fingerprint,
        origin: Some(spec_origin_for(loaded.source)),
    };

    // How a teardown knows this launch may still be writing in its worktree. Held before the mission can be seen, so an
    // abort always waits for it. Why: #3743, #3763.
    let _launch_lock = crew::lifecycle::hold_launch_lock(&mission_id)
        .unwrap_or_else(|e| {
            eprintln!("{}", style::warn(&format!("mission launch: could not take the launch lock: {e:#}")));
            None
        });

    // A failure here has no `real_phase_ids` to reconcile from, so `reconcile_mint_failure` closes it. Why: #1504.
    let source_input = coder_source_input(config, &collected);
    let real_phase_ids = match ensure_mission_and_phases_with_provenance_and_start_payload(
        &mission_id,
        config,
        None,
        source_input,
        Some(spec),
        Some(serde_json::json!({ "graph": prune_report })),
    ) {
            Ok(v) => v,
            Err(e) => return Err(mint_failed(&mission_id, e)),
        };

    // Dropped before every `reap_and_exit_on_signal`: `process::exit` runs no destructors. Why: #2877.
    let mission_presence = flow::session_presence::spawn_session_emitter(&SessionId::run(run.clone()), None, None);
    // Before the bookend guard, so an early return writes `run.error` first. Why: #3125.

    // Opened right after the mint, so a post-mint error records `run.error`. Why: #3074.
    let mut run_sink = |record: flow::FlowRecord| {
        let _ = flow::record(record);
    };
    let run_for_abort = run.clone();
    let config_id_for_abort = config_id.to_string();
    let mut bookend = flow::BookendGuard::new(&mut run_sink, move |_id, _kind| {
        run_bookend_record(
            flow::Edge::Error,
            &config_id_for_abort,
            &run_for_abort,
            RunPayload::failed("run terminated before completion (early return or panic)"),
        )
    });
    bookend.open("run", "run", run_bookend_record(flow::Edge::Start, config_id, &run, run_start_payload(mission_presence.as_ref())));

    // Each fallible step from here reconciles the minted mission before propagating. Why: #1433.
    if let Err(e) = crew::lifecycle::save_config_snapshot(&mission_id, config_as_declared)
        .context("persisting config-snapshot.json")
        .and_then(|()| {
            crew::lifecycle::save_graph_report(&mission_id, &prune_report)
                .context("persisting graph-report.json")
        })
    {
        let mut no_steps = BTreeMap::new();
        reconcile_and_finalize_on_error(&mission_id, config, &real_phase_ids, &[], &mut no_steps, &e);
        close_run_with_error(&mut bookend, config_id, &run, &e);
        return Err(e);
    }

    if prune_report.pruned_anything() {
        println!("  {}", style::dim(&format!("graph: {}", prune_report.summary_line())));
    }

    let coder_repo = config_uses_coder_phase_kinds(config).then(coder_phase::repo_root).and_then(Result::ok);
    let params = build_launch_params(config, &real_phase_ids, &collected, coder_repo.as_deref());
    let declared_inputs: std::collections::BTreeSet<String> =
        config.inputs.iter().map(|i| i.name.clone()).collect();
    // The statically declared graph; `grow` templates are minted at the phase boundary. Why: #2300.
    let (mut tasks, mut all_steps, interpret_warnings) =
        match mission_config::interpret(config, &params).context("interpreting mission config graph") {
            Ok(v) => v,
            Err(e) => {
                let mut no_steps = BTreeMap::new();
                reconcile_and_finalize_on_error(&mission_id, config, &real_phase_ids, &[], &mut no_steps, &e);
                close_run_with_error(&mut bookend, config_id, &run, &e);
                return Err(e);
            }
        };
    for w in &interpret_warnings {
        eprintln!("{}", style::dim(&format!("mission launch: {w}")));
    }
    // Static `dispatch.unit` steps, stamped before the mint-time persist. Why: #2595.
    stamp_unit_timeout(&mut all_steps, timeout_seconds);

    // Needs the interpreted graph, so it runs post-mint and reconciles on refusal. Why: #2914.
    let (staffing_registry, staffing_warning) = loaded_registry_for_staffing(&collected);
    if let Some(w) = staffing_warning {
        eprintln!("{}", style::warn(&w));
    }
    if let Err(e) = refuse_utility_staffed_tasks(&tasks, &all_steps, &staffing_registry, &|role| {
        darkmux_types::config_access::role_profile(role)
    }) {
        reconcile_and_finalize_on_error(&mission_id, config, &real_phase_ids, &tasks, &mut all_steps, &e);
        close_run_with_error(&mut bookend, config_id, &run, &e);
        return Err(e);
    }

    for task in &tasks {
        if let Err(e) = crew::lifecycle::save_task(&mission_id, task) {
            eprintln!("{}", style::dim(&format!("mission launch: task persist warning: {e:#}")));
        }
    }
    // Persisted at mint, so a phase is always judged from its full step set. Why: #2310.
    for step in all_steps.values() {
        let Some(phase_id) = tasks.iter().find(|t| t.step_ids.contains(&step.id)).map(|t| &t.phase_id)
        else {
            continue;
        };
        if let Err(e) = crew::lifecycle::save_step(&mission_id, phase_id, step) {
            eprintln!("{}", style::dim(&format!("mission launch: step persist warning (mint): {e:#}")));
        }
    }
    for phase in &config.phases {
        let Some(real_phase_id) = real_phase_ids.get(&phase.id) else { continue };
        let ids: Vec<String> = tasks
            .iter()
            .filter(|t| &t.phase_id == real_phase_id)
            .map(|t| t.id.clone())
            .collect();
        edit_phase_task_ids(&mission_id, real_phase_id, |listed| *listed = ids);
    }

    if tasks.is_empty() {
        println!(
            "{}",
            style::success(&format!(
                "✓ mission `{mission_id}` minted from config \"{config_id}\" — {} freeform phase(s)",
                config.phases.len()
            ))
        );
        println!("  {}", style::dim("no automated graph; the phases to work by hand:"));
        for phase in &config.phases {
            println!(
                "    {}   {}",
                style::accent(&real_phase_ids[&phase.id]),
                style::dim(&format!("— {}", phase.description.as_deref().unwrap_or(&phase.id)))
            );
        }
        println!(
            "  {}",
            style::dim(&format!(
                "when done:  darkmux mission finalize {mission_id}   (or abort: \
                 darkmux mission abort {mission_id})"
            ))
        );
        bookend.close(
            "run",
            run_bookend_record(flow::Edge::Complete, config_id, &run, RunPayload::default()),
        );
        return Ok(0);
    }

    let all_known: &[&str] = &known_kinds;
    let mut declared = all_steps;
    let executable = declared.values().all(|s| all_known.contains(&s.kind.as_str()));
    if !executable {
        for task in &tasks {
            for step_id in &task.step_ids {
                if let Some(step) = declared.get(step_id) {
                    let _ = crew::lifecycle::save_step(&mission_id, &task.phase_id, step);
                }
            }
        }
        let unknown: Vec<&str> = declared
            .values()
            .map(|s| s.kind.as_str())
            .filter(|k| !all_known.contains(k))
            .collect();
        println!(
            "{}",
            style::warn(&format!(
                "⚠ mission `{mission_id}` minted from config \"{config_id}\", but its graph \
                 references step kind(s) this launcher can't construct yet: {}. Nothing was \
                 dispatched — Task/Step records show the intended shape for inspection. This \
                 config needs Packet 4b's remaining launcher plumbing before `mission launch` \
                 can run it end to end (exit code 4).",
                unknown.join(", ")
            ))
        );
        bookend.close(
            "run",
            run_bookend_record(
                flow::Edge::Error,
                config_id,
                &run,
                RunPayload::failed(format!("unexecutable step kind(s): {}", unknown.join(", "))),
            ),
        );
        return Ok(4);
    }

    // Armed only here: the freeform and unexecutable returns above leave the mission Active on purpose. Why: #2131.
    // Its abort path reloads tasks and steps from disk, not the construction-time copies. Why: #2678.
    let abort_mission_id = mission_id.clone();
    let abort_config = config_owned.clone();
    let abort_phase_ids = real_phase_ids.clone();
    let abort_config_id = config_id.to_string();
    let mut guard = crate::launch_guard::LaunchFinalizeGuard::new(move || {
        reconcile_and_finalize_on_abort(
            &abort_mission_id,
            &abort_config,
            &abort_phase_ids,
            crew::envelope::MissionOutcomeStatus::Error,
            format!(
                "mission launch {abort_config_id}: mission aborted — the launcher exited before \
                 a terminal outcome was recorded (a signal, a panic, or an early return this \
                 guard did not expect)"
            ),
        );
    });
    // `run_step_graph` blocks this thread with no polling seam, so a watchdog reaps registered children on a signal. Why: #2131.
    let _watchdog_stop_guard = crate::launch_guard::spawn_reap_watchdog();
    let _abort_watcher = crate::launch_guard::spawn_abort_watcher(Some(&mission_id));

    // The coder stamp targets an inert field; `grow_phase` must get the raw `Option`, never this. Why: #2595.
    let resolved_timeout_seconds = timeout_seconds.unwrap_or(600);
    let uses_coder_phase_kinds = declared.values().any(|s| CODER_PHASE_TIER3_KINDS.contains(&s.kind.as_str()));
    let coder_handles = if uses_coder_phase_kinds {
        match register_coder_phase_kinds(
            &registry,
            &mission_id,
            config,
            &real_phase_ids,
            &collected,
            resolved_timeout_seconds,
            &mut declared,
        ) {
            Ok(h) => Some(h),
            Err(e) => {
                // Through `guard.close`, so `Drop` never runs the abort writer a second time over this error. Why: #2131.
                guard.close(|| {
                    reconcile_and_finalize_on_error(&mission_id, config, &real_phase_ids, &tasks, &mut declared, &e)
                });
                return Err(e);
            }
        }
    } else {
        None
    };




    // Cumulative per phase, so `gather_inputs` still sees every earlier phase's outputs. Why: #2300.
    let mut tasks_by_id: BTreeMap<String, crew::types::Task> = BTreeMap::new();
    let mut steps: BTreeMap<String, crew::types::Step> = BTreeMap::new();
    let grow_real_ids = mission_config::interpret::real_task_ids(config, &params);
    let mut grown_events: Vec<crew::mission_config::grow::Grown> = Vec::new();
    let facts = crew::concurrent_dispatch::standing_facts(None);
    let est = crew::step_kinds::FixedEstimator::default();
    let mut started_phases: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Config declaration order, the strictly linear order the close logic needs; map order is not. Why: #1632, #1341.
    let phase_order: Vec<String> = config
        .phases
        .iter()
        .filter_map(|p| real_phase_ids.get(&p.id).cloned())
        .collect();
    let mut closed_phases: std::collections::HashSet<String> = std::collections::HashSet::new();
    // The same slot instances the coder kinds write into and `coder_phase_gate_outcome` reads back. Why: #1530.
    let seed_artifacts: Vec<(&'static str, Arc<dyn Any + Send + Sync>)> = match &coder_handles {
        Some(h) => vec![
            (coder_phase::CODER_RESULT_ARTIFACT, h.coder_slot.clone() as Arc<dyn Any + Send + Sync>),
            (
                coder_phase::CODER_VERIFY_RESULT_ARTIFACT,
                h.verify_slot.clone() as Arc<dyn Any + Send + Sync>,
            ),
            (coder_phase::CODER_CONTEXT_ARTIFACT, h.context.clone() as Arc<dyn Any + Send + Sync>),
        ],
        None => Vec::new(),
    };
    // Stays `None` when no gated step runs, so the audit says no gate rather than inventing a decision. Why: #1685.
    let gate_confirmed: std::rc::Rc<std::cell::Cell<Option<bool>>> =
        std::rc::Rc::new(std::cell::Cell::new(None));
    type BoxedGateHandler<'a> = Box<dyn FnMut(&Step, &BTreeMap<String, String>) -> crew::gate::GateDecision + 'a>;
    let mut instrumented_gate: BoxedGateHandler<'static> = {
        let mut handler = cli_gate_handler();
        let flag = gate_confirmed.clone();
        Box::new(move |step: &Step, facts: &BTreeMap<String, String>| {
            let decision = handler(step, facts);
            flag.set(Some(matches!(decision, crew::gate::GateDecision::Approved)));
            decision
        })
    };
    // One pass per phase: the boundary is the only place a grown task can enter, so phases never overlap. Why: #2300.
    let mut graph_result: Result<crew::scheduler::SchedulerReport> =
        Ok(crew::scheduler::SchedulerReport::default());
    let mut degraded_steps: Vec<crew::scheduler::DegradedStep> = Vec::new();
    let mut growth = crew::envelope::GrowthTally::default();
    for phase in &config.phases {
        let Some(real_phase_id) = real_phase_ids.get(&phase.id).cloned() else {
            continue;
        };

        // A zero-copy grow from an errored producer closes the phase `Abandoned`, not `Complete`. Why: #2310.
        let mut phase_producer_errored = false;
        match grow_phase(
            &run,
            phase,
            &real_phase_id,
            &grow_real_ids,
            &tasks_by_id,
            &steps,
            all_known,
            &declared_inputs,
            &collected,
            timeout_seconds,
        ) {
            Ok(grown) => {
                for (event, grown_tasks, grown_steps, producer_error) in grown {
                    growth.copies_grown += event.minted.len();
                    growth.producers_total += 1;
                    if let Some(pe) = &producer_error {
                        phase_producer_errored = true;
                        growth.producers_errored += usize::from(!pe.aborted);
                        println!(
                            "  {}",
                            style::warn(&format!(
                                "graph: `{}` grew ZERO copies from `{}` — {}",
                                event.task_template,
                                event.from,
                                pe.ended()
                            ))
                        );
                    } else if event.minted.is_empty() {
                        println!(
                            "  {}",
                            style::dim(&format!(
                                "graph: `{}` grew nothing from `{}` (0 items) — phase `{}` has \
                                 no work (grew_nothing)",
                                event.task_template, event.from, real_phase_id
                            ))
                        );
                    } else {
                        println!(
                            "  {}",
                            style::dim(&format!(
                                "graph: grew {} task(s) from `{}` into phase `{}`",
                                event.minted.len(),
                                event.from,
                                real_phase_id
                            ))
                        );
                    }
                    // `reason` is omitted, never null, when growth minted something. Why: #2300.
                    let mut payload = MissionGrowPayload {
                        phase: event.phase.clone(),
                        task_template: event.task_template.clone(),
                        from: event.from.clone(),
                        source: Some(event.source.clone()),
                        items: event.items as u64,
                        minted: event.minted.clone(),
                        reason: None,
                        producer_step: None,
                        producer_status: None,
                    };
                    if let Some(pe) = &producer_error {
                        payload.reason = Some(pe.reason());
                        payload.producer_step = Some(pe.step_id.clone());
                        // The stable mapping, never a `Debug` rendering on the wire. Why: #2310.
                        payload.producer_status = Some(pe.status.as_str().to_string());
                    } else if event.minted.is_empty() {
                        payload.reason = Some(GrowReason::GrewNothing);
                    }
                    bookend.emit_now(run_record(
                        flow::Level::Info,
                        config_id,
                        &run,
                        darkmux_flow::Payload::MissionGrow(payload),
                    ));
                    persist_grown(&mission_id, &real_phase_id, &grown_tasks, &grown_steps);
                    append_phase_task_ids(&mission_id, &real_phase_id, &event.minted);
                    for task in grown_tasks {
                        tasks_by_id.insert(task.id.clone(), task.clone());
                        tasks.push(task);
                    }
                    steps.extend(grown_steps);
                    grown_events.push(event);
                }
            }
            Err(e) => {
                graph_result = Err(e);
                break;
            }
        }

        for task in tasks.iter().filter(|t| t.phase_id == real_phase_id) {
            if tasks_by_id.contains_key(&task.id) {
                continue;
            }
            for step_id in &task.step_ids {
                if let Some(step) = declared.remove(step_id) {
                    steps.insert(step_id.clone(), step);
                }
            }
            tasks_by_id.insert(task.id.clone(), task.clone());
        }

        // Phase entry: the in-pass cascade cannot reach a later phase's dependents, so it is applied here. Why: #2310.
        crew::scheduler::cascade_dead_dependents(&run, &tasks_by_id, &mut steps, &mut |step| {
            persist_step_for_phase(&mission_id, &tasks_by_id, step);
        });

        let phase_has_work = steps.values().any(|s| {
            s.status == crew::types::NodeStatus::Planned
                && tasks_by_id.get(&s.task_id).is_some_and(|t| t.phase_id == real_phase_id)
        });
        if !phase_has_work {
            // A grow phase that grew nothing has no step to open or close it, so it is started and completed here. Why: #2300.
            if phase.tasks.iter().any(|t| t.grow.is_some()) {
                close_grown_nothing_phase(
                    &mission_id,
                    &real_phase_id,
                    &phase_order,
                    &mut started_phases,
                    &mut closed_phases,
                    phase_producer_errored,
                );
            }
            continue;
        }

        graph_result = crew::scheduler::run_step_graph(
        &run,
        &mut steps,
        &tasks_by_id,
        &registry,
        &facts,
        &est,
        &crew::concurrent_dispatch::lms_host_factory,
        &mut |record| {
            let _ = flow::record(record);
        },
        &mut |step| {
            let phase_id = tasks_by_id
                .get(&step.task_id)
                .map(|t| t.phase_id.as_str())
                .unwrap_or_default();
            // Why: #1632.
            if lazy_start_phase_for_step(&mission_id, phase_id, step.status, &mut started_phases) {
                lazy_close_prior_phases(&mission_id, &phase_order, phase_id, &mut closed_phases);
            }
            if let Err(e) = crew::lifecycle::save_step(&mission_id, phase_id, step) {
                eprintln!(
                    "{}",
                    style::dim(&format!("mission launch: step persist warning (transition): {e:#}"))
                );
            }
        },
        Some(instrumented_gate.as_mut()),
        None,
        &seed_artifacts,
        );
        collect_degraded(&graph_result, &mut degraded_steps);
        // An `Ok` pass during a signal is still an interrupted run: it closes through the error path. Why: #3074.
        graph_result = fail_if_interrupted(&mission_id, graph_result);
        if graph_result.is_err() {
            break;
        }
        end_unrun_steps(&mission_id, &[real_phase_id], &tasks_by_id, &mut steps);
    }

    // Loaded, appended to and saved, never rewritten, so a concurrent writer's entries survive. Why: #2300.
    if !grown_events.is_empty() {
        match crew::lifecycle::load_graph_report(&mission_id) {
            Ok(Some(mut report)) => {
                report.grown.extend(grown_events.iter().cloned());
                if let Err(e) = crew::lifecycle::save_graph_report(&mission_id, &report) {
                    eprintln!("{}", style::dim(&format!("mission launch: graph-report warning: {e:#}")));
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("{}", style::dim(&format!("mission launch: graph-report read warning: {e:#}")));
            }
        }
    }

    // A scheduler `Err` reconciles the mission to a terminal Error before propagating. Why: #1406.
    // A signal after the last pass closes through this error path too. Why: #3074.
    wait_for_late_signal_probe();
    graph_result = fail_if_interrupted(&mission_id, graph_result);
    if let Err(e) = graph_result {
        // The steps of the phases it never entered. Why: #3744.
        steps.append(&mut declared);
        // Explicit close with the real error text, which also disarms the finalize guard. Why: #1877, #2131.
        guard.close(|| {
            reconcile_and_finalize_on_error_with_loss(
                &mission_id,
                config,
                &real_phase_ids,
                &tasks,
                &mut steps,
                &e,
                RunLoss { degraded: degraded_steps.len(), growth, stop: None },
            )
        });
        bookend.close(
            "run",
            run_bookend_record(
                flow::Edge::Error,
                config_id,
                &run,
                RunPayload::failed(e.to_string()),
            ),
        );
        // A failed attempt is still audited. Why: #1685.
        emit_launch_cmd_audit(config, &collected, &run, gate_confirmed.get(), false);
        // A no-op unless a signal was observed. Why: #2131.
        drop(mission_presence);
        crate::launch_guard::reap_and_exit_on_signal();
        return Err(e);
    }

    // A step that waited on a later phase outlives its own phase's exit. Why: #4039.
    end_unrun_steps(&mission_id, &phase_order, &tasks_by_id, &mut steps);

    for task in &tasks {
        for step_id in &task.step_ids {
            if let Some(step) = steps.get(step_id) {
                if let Err(e) = crew::lifecycle::save_step(&mission_id, &task.phase_id, step) {
                    eprintln!("{}", style::dim(&format!("mission launch: step persist warning: {e:#}")));
                }
            }
        }
    }

    // Coder-phase gate: the phase stays Running, the mission Active, and nothing finalizes. Why: #1284.
    if let Some(handles) = &coder_handles {
        let stop = aborted_phase(&handles.real_phase_id, &tasks, &steps);
        let outcome = coder_phase_outcome(stop, || coder_phase_gate_outcome(&mission_id, handles, &steps, &registry));
        if gate_outcome_reached_no_gate(&outcome) {
            let e = match &outcome {
                Err(e) => anyhow!("{e:#}"),
                _ => anyhow!("coder dispatch failed before a reviewable gate (exit 1)"),
            };
            guard.close(|| {
                reconcile_and_finalize_on_error_with_loss(
                    &mission_id,
                    config,
                    &real_phase_ids,
                    &tasks,
                    &mut steps,
                    &e,
                    RunLoss { degraded: degraded_steps.len(), growth, stop },
                )
            });
        } else {
            // The gate was reached: the mission stays Active on purpose, so disarm without writing anything. Why: #2131.
            guard.close(|| {});
        }
        // Audited unconditionally: the gate holds whatever graph shape a `cmd` config declares. Why: #1685.
        let success = matches!(&outcome, Ok(code) if *code == 0);
        // `success` gates the audit; the bookend keys on reaching the gate instead. Why: #1877.
        let (_reached_gate, record) = coder_branch_terminal_bookend(&outcome, stop, config_id, &run);
        bookend.close("run", record);
        emit_launch_cmd_audit(config, &collected, &run, gate_confirmed.get(), success);
        // A signal after the gate still exits 130 with the mission Active: the gate outcome stands. Why: #2131.
        drop(mission_presence);
        crate::launch_guard::reap_and_exit_on_signal();
        return outcome;
    }

    let mut envelope = build_envelope(&mission_id, config, &real_phase_ids, &tasks, &steps, &degraded_steps, growth);
    // Stamped here: only this path has a finished run to time. Why: #2678.
    envelope.wall_ms = Some(run_started.elapsed().as_millis() as u64);
    // An unknown `outcome_from` task id is a loud launch failure, not a null close payload. Why: #2310.
    let close_payload = run_summary_payload(config, &real_phase_ids, &tasks, &steps)?;
    let status = guard.close(|| finalize_run(&envelope, close_payload));

    print_run_summary(&mission_id, &steps, status, degraded_steps.len());

    use crew::envelope::MissionOutcomeStatus;
    // From `status` alone: `decide` already folded in delivery failure and the wall-clock bound. Why: #2310.
    let exit_code = match status {
        MissionOutcomeStatus::Clean | MissionOutcomeStatus::Degraded => 0,
        // `Unknown` is unreachable here, but kept exhaustive with a failing code. Why: #1881.
        MissionOutcomeStatus::Degenerate | MissionOutcomeStatus::Error | MissionOutcomeStatus::Unknown => 1,
    };
    emit_launch_cmd_audit(config, &collected, &run, gate_confirmed.get(), exit_code == 0);
    bookend.close(
        "run",
        run_bookend_record(
            if exit_code == 0 { flow::Edge::Complete } else { flow::Edge::Error },
            config_id,
            &run,
            run_close_payload(status, exit_code == 0),
        ),
    );
    drop(mission_presence);
    crate::launch_guard::reap_and_exit_on_signal();
    Ok(exit_code)
}

/// An abort that lands during the mint refuses the rest of it, and the launch exits as stopped. Why: #3763.
fn mint_failed(mission_id: &str, e: anyhow::Error) -> anyhow::Error {
    crew::lifecycle::reconcile_mint_failure(mission_id, &format!("mission launch errored during mint: {e:#}"));
    crate::launch_guard::note_mission_abort(Some(mission_id));
    crate::launch_guard::report_reap_and_exit_on_signal(&e);
    e
}

/// As saved: an abort that landed after the last step decides the status and the exit code. Why: #3158.
fn finalize_run(
    envelope: &crew::envelope::MissionEnvelope,
    payload: Option<serde_json::Value>,
) -> crew::envelope::MissionOutcomeStatus {
    let status = crew::envelope::finalize_mission_with_payload(envelope, payload).status;
    crate::launch_guard::note_mission_abort(Some(&envelope.mission_id));
    status
}

fn persist_grown(
    mission_id: &str,
    phase_id: &str,
    tasks: &[crew::types::Task],
    steps: &BTreeMap<String, crew::types::Step>,
) {
    for task in tasks {
        if let Err(e) = crew::lifecycle::save_task(mission_id, task) {
            eprintln!("{}", style::dim(&format!("mission launch: grown task persist warning: {e:#}")));
        }
    }
    for step in steps.values() {
        if let Err(e) = crew::lifecycle::save_step(mission_id, phase_id, step) {
            eprintln!("{}", style::dim(&format!("mission launch: grown step persist warning: {e:#}")));
        }
    }
}

/// A step still `Planned` at the exit of `phases` can never run, so it is abandoned in memory and on disk, by the
/// operator's abort of its phase when there was one. Why: #2310, #3158.
fn end_unrun_steps(
    mission_id: &str,
    phases: &[String],
    tasks: &BTreeMap<String, crew::types::Task>,
    steps: &mut BTreeMap<String, crew::types::Step>,
) {
    let tasks_of = |ids: &[String]| -> Vec<String> {
        tasks.values().filter(|t| ids.contains(&t.phase_id)).map(|t| t.id.clone()).collect()
    };
    let persist = &mut |step: &crew::types::Step| persist_step_for_phase(mission_id, tasks, step);
    let aborted = |phase: &&String| crew::step_stop::aborted(Some(mission_id), Some(phase.as_str())).is_some();
    let aborted: Vec<String> = phases.iter().filter(aborted).cloned().collect();
    crew::scheduler::abandon_aborted_phase_steps(&tasks_of(&aborted), tasks, steps, persist);
    crew::scheduler::abandon_stranded_steps(tasks_of(phases), tasks, steps, persist);
}

fn fail_if_interrupted(
    mission_id: &str,
    result: Result<crew::scheduler::SchedulerReport>,
) -> Result<crew::scheduler::SchedulerReport> {
    crate::launch_guard::note_mission_abort(Some(mission_id));
    let report = result?;
    crate::launch_guard::bail_if_operator_signal("mission launch stopped before finalizing")?;
    Ok(report)
}

/// Test seam, compiled out of release builds: an env var must not hold a shipped launch. Why: #3074.
#[cfg(debug_assertions)]
fn wait_for_late_signal_probe() {
    let Ok(path) = std::env::var("DARKMUX_TEST_SIGNAL_AFTER_STEPS") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let _ = std::fs::write(&path, b"ready");
    let started = std::time::Instant::now();
    while !darkmux_types::interrupt::is_set() && started.elapsed() < std::time::Duration::from_secs(30) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(not(debug_assertions))]
fn wait_for_late_signal_probe() {}

/// A grow producer that ended `Error`/`Abandoned`, distinct from one that found zero items. Why: #2310.
struct ProducerError {
    step_id: String,
    status: crew::types::NodeStatus,
    /// The operator aborted its phase: its work is not used, and it did not fail. Why: #4039.
    aborted: bool,
}

impl ProducerError {
    fn of(producer: &crew::types::Step, read_as: NodeStatus) -> Self {
        let aborted = producer.stopped_by_operator() || (producer.status == NodeStatus::Complete && read_as != NodeStatus::Complete);
        Self { step_id: producer.id.clone(), status: producer.status, aborted }
    }

    fn reason(&self) -> GrowReason {
        if self.aborted { GrowReason::ProducerAborted } else { GrowReason::ProducerErrored }
    }

    fn ended(&self) -> String {
        if self.aborted {
            format!("the operator aborted the phase of step `{}` (producer_aborted)", self.step_id)
        } else {
            format!("producer step `{}` ended {:?}, not Complete (producer_errored)", self.step_id, self.status)
        }
    }
}

type GrowthBatch = (
    crew::mission_config::grow::Grown,
    Vec<crew::types::Task>,
    BTreeMap<String, crew::types::Step>,
    Option<ProducerError>,
);

/// The raw `--timeout`: `None` stamps nothing, `Some(n)` overwrites unconditionally. Why: #2595.
fn stamp_unit_timeout(steps: &mut BTreeMap<String, crew::types::Step>, timeout_seconds: Option<u32>) {
    let Some(timeout_seconds) = timeout_seconds else {
        return;
    };
    for step in steps.values_mut() {
        if step.kind != darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND {
            continue;
        }
        let is_null = step.config.is_null();
        match step.config.as_object_mut() {
            Some(obj) => {
                obj.insert("timeout_seconds".to_string(), serde_json::json!(timeout_seconds));
            }
            None if is_null => {
                step.config = serde_json::json!({ "timeout_seconds": timeout_seconds });
            }
            // Untyped config: a non-object is left alone so its own parse fails loudly. Why: #2595.
            None => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn grow_phase(
    run: &RunId,
    phase: &mission_config::PhaseConfig,
    real_phase_id: &str,
    real_task_ids: &BTreeMap<String, Vec<String>>,
    tasks_by_id: &BTreeMap<String, crew::types::Task>,
    steps: &BTreeMap<String, crew::types::Step>,
    all_known: &[&str],
    declared_inputs: &std::collections::BTreeSet<String>,
    collected: &BTreeMap<String, serde_json::Value>,
    timeout_seconds: Option<u32>,
) -> Result<Vec<GrowthBatch>> {
    let grow = PhaseGrowth {
        run,
        phase,
        real_phase_id,
        real_task_ids,
        tasks_by_id,
        steps,
        all_known,
        declared_inputs,
        collected,
        timeout_seconds,
    };
    let mut out: Vec<GrowthBatch> = Vec::new();
    for task_cfg in &phase.tasks {
        let Some(spec) = &task_cfg.grow else { continue };
        let (last_step_id, last_step, status) = grow.producing_step(task_cfg, spec)?;
        if status != crew::types::NodeStatus::Complete {
            out.push(grow.zero_copies(task_cfg, spec, ProducerError::of(last_step, status)));
            continue;
        }
        out.push(grow.copies(task_cfg, spec, last_step_id, last_step)?);
    }
    Ok(out)
}

/// [`grow_phase`]'s inputs, shared by every template in the phase.
struct PhaseGrowth<'a> {
    run: &'a RunId,
    phase: &'a mission_config::PhaseConfig,
    real_phase_id: &'a str,
    real_task_ids: &'a BTreeMap<String, Vec<String>>,
    tasks_by_id: &'a BTreeMap<String, crew::types::Task>,
    steps: &'a BTreeMap<String, crew::types::Step>,
    all_known: &'a [&'a str],
    declared_inputs: &'a std::collections::BTreeSet<String>,
    collected: &'a BTreeMap<String, serde_json::Value>,
    timeout_seconds: Option<u32>,
}

impl<'a> PhaseGrowth<'a> {
    fn producing_step(
        &self,
        task_cfg: &mission_config::TaskConfig,
        spec: &mission_config::GrowSpec,
    ) -> Result<(&'a String, &'a crew::types::Step, crew::types::NodeStatus)> {
        let real_from = self
            .real_task_ids
            .get(&spec.from)
            .and_then(|ids| ids.first())
            .ok_or_else(|| {
                anyhow!(
 "mission launch: task `{}` grows from `{}`, which minted no task in this run (pruned by `enabled: \
  false`, or itself a `grow` template)",
                    task_cfg.id,
                    spec.from
                )
            })?;
        let producer = self.tasks_by_id.get(real_from).ok_or_else(|| {
            anyhow!(
 "mission launch: task `{}` grows from `{}` (real id `{real_from}`), which has not run — a `grow.from` \
  must name a task in an EARLIER phase",
                task_cfg.id,
                spec.from
            )
        })?;
        let last_step_id = producer.step_ids.last().ok_or_else(|| {
            anyhow!(
 "mission launch: task `{}` grows from `{}`, which has no steps and so produces no output",
                task_cfg.id,
                spec.from
            )
        })?;
        let last_step = self.steps.get(last_step_id).ok_or_else(|| {
            anyhow!(
 "mission launch: task `{}` grows from `{}`, whose last step `{last_step_id}` is not in this run's \
  graph",
                task_cfg.id,
                spec.from
            )
        })?;
        Ok((last_step_id, last_step, crew::scheduler::read_from_a_later_phase(self.run, producer, last_step.status)))
    }

    /// An errored producer grows zero copies and the launch continues, so later phases still run. Why: #2310.
    fn zero_copies(
        &self,
        task_cfg: &mission_config::TaskConfig,
        spec: &mission_config::GrowSpec,
        producer: ProducerError,
    ) -> GrowthBatch {
        let (task, from, ended) = (&task_cfg.id, &spec.from, producer.ended());
        eprintln!("{}", style::warn(&format!("mission launch: task `{task}` grows zero copies from `{from}`: {ended}")));
        (
            crew::mission_config::grow::Grown {
                phase: self.real_phase_id.to_string(),
                task_template: task_cfg.id.clone(),
                from: spec.from.clone(),
                // Always the producing step's id. Why: #2310.
                source: producer.step_id.clone(),
                items: 0,
                minted: Vec::new(),
            },
            Vec::new(),
            BTreeMap::new(),
            Some(producer),
        )
    }

    fn copies(
        &self,
        task_cfg: &mission_config::TaskConfig,
        spec: &mission_config::GrowSpec,
        last_step_id: &str,
        last_step: &crew::types::Step,
    ) -> Result<GrowthBatch> {
        let from_output = last_step
            .output
            .as_deref()
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .ok_or_else(|| {
                anyhow!(
 "mission launch: task `{}` grows from `{}`, whose last step `{last_step_id}` completed with no output — a producing step's output must be the PATH to the \
                     JSON artifact to grow from",
                    task_cfg.id,
                    spec.from
                )
            })?
            .to_string();

        let (doc, whence) = crew::step_output::resolve_output_doc(&from_output).with_context(|| {
            format!(
 "mission launch: task `{}` grows from `{}`, whose output names `{from_output}`",
                task_cfg.id, spec.from
            )
        })?;
        let items = crew::mission_config::items_from_artifact(&doc, &spec.items, &whence)
            .with_context(|| format!("mission launch: growing task `{}`", task_cfg.id))?;

        let growth = crew::mission_config::grow_task(task_cfg, spec, items, &from_output)
            .with_context(|| format!("mission launch: growing task `{}`", task_cfg.id))?;
        let (grown_tasks, mut grown_steps) = mission_config::interpret::interpret_grown(
            &growth.tasks,
            &self.phase.id,
            self.real_phase_id,
            self.real_task_ids,
            self.declared_inputs,
            self.collected,
        )
        .with_context(|| format!("mission launch: interpreting grown copies of `{}`", task_cfg.id))?;

        stamp_unit_timeout(&mut grown_steps, self.timeout_seconds);

        crew::step_config::gate::check_resolved(grown_steps.values().map(|s| (s.id.as_str(), s.kind.as_str(), &s.config)))
            .with_context(|| format!("mission launch: growing task `{}`", task_cfg.id))?;

        if let Some(bad) = grown_steps.values().find(|s| !self.all_known.contains(&s.kind.as_str())) {
            bail!(
 "mission launch: task `{}` grew step `{}` of kind `{}`, which this launcher cannot construct",
                task_cfg.id,
                bad.id,
                bad.kind
            );
        }
        Ok((
            crew::mission_config::grow::Grown {
                phase: self.real_phase_id.to_string(),
                task_template: task_cfg.id.clone(),
                from: spec.from.clone(),
                // Never a host path: this stream crosses machines (contract 3). Why: #2310.
                source: last_step_id.to_string(),
                items: items.len(),
                minted: grown_tasks.iter().map(|t| t.id.clone()).collect(),
            },
            grown_tasks,
            grown_steps,
            None,
        ))
    }
}

/// Warn-and-continue: `task_ids` is a rendering convenience; each Task carries its own `phase_id`. Why: #2300.
fn edit_phase_task_ids(mission_id: &str, phase_id: &str, edit: impl FnOnce(&mut Vec<String>)) {
    if let Err(e) = crew::lifecycle::edit_phase_task_ids(mission_id, phase_id, edit) {
        eprintln!(
            "{}",
            style::dim(&format!("mission launch: phase `{phase_id}` task_ids warning: {e:#}"))
        );
    }
}

/// Dedups so a re-entered phase never double-lists a task. Why: #2300.
fn append_phase_task_ids(mission_id: &str, phase_id: &str, ids: &[String]) {
    if !ids.is_empty() {
        edit_phase_task_ids(mission_id, phase_id, |listed| list_each_once(listed, ids));
    }
}

fn list_each_once(listed: &mut Vec<String>, ids: &[String]) {
    for id in ids {
        if !listed.contains(id) {
            listed.push(id.clone());
        }
    }
}

/// A grow phase with no steps is invisible to the lazy start and close, so it is opened and closed here:
/// `Complete` when nothing failed, `Abandoned` when a producer errored. Why: #2300, #2310.
fn close_grown_nothing_phase(
    mission_id: &str,
    real_phase_id: &str,
    phase_order: &[String],
    started: &mut std::collections::HashSet<String>,
    closed: &mut std::collections::HashSet<String>,
    producer_errored: bool,
) {
    let aborted = crew::step_stop::aborted(Some(mission_id), Some(real_phase_id)).is_some();
    if aborted || !started.insert(real_phase_id.to_string()) {
        return;
    }
    lazy_close_prior_phases(mission_id, phase_order, real_phase_id, closed);
    // The reconcile start, not `phase_start`: it must succeed after the mission went terminal mid-flight. Why: #1507.
    let result = crew::lifecycle::phase_start_for_reconcile(real_phase_id).and_then(|_| {
        if producer_errored {
            crew::lifecycle::phase_abandon(real_phase_id)
        } else {
            crew::lifecycle::phase_complete(real_phase_id)
        }
    });
    match result {
        Ok(_) => {
            closed.insert(real_phase_id.to_string());
        }
        Err(e) => {
            let verb = if producer_errored { "abandoning" } else { "completing" };
            eprintln!(
                "{}",
                style::dim(&format!(
                    "mission launch: {verb} empty phase `{real_phase_id}` failed: {e:#} — \
                     continuing; the whole-mission terminal reconciles phase state."
                ))
            );
        }
    }
}

fn bool_param(collected: &BTreeMap<String, serde_json::Value>, key: &str) -> bool {
    match collected.get(key) {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
        }
        _ => false,
    }
}

fn print_dry_run_graph(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) {
    let report = dry_run_report(config, collected);
    print!("{report}");
    #[cfg(test)]
    LAST_DRY_RUN_REPORT.with(|r| *r.borrow_mut() = Some(report));
}

#[cfg(test)]
thread_local! {
    /// Per thread, so an in-process test reads the plan it printed. Why: #2513.
    static LAST_DRY_RUN_REPORT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn take_last_dry_run_report() -> Option<String> {
    LAST_DRY_RUN_REPORT.with(|r| r.borrow_mut().take())
}

fn dry_run_report(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> String {
    format!(
        "darkmux mission launch {} --dry-run — nothing minted\n{}{}{}",
        config.id,
        dry_run_inputs_section(config, collected),
        dry_run_coder_task_section(config, collected),
        dry_run_graph_section(config, &dry_run_role_overrides(config, collected))
    )
}

/// The same `build_launch_params` a real launch applies, so the dry run shows the real `role=`. Why: #3634.
fn dry_run_role_overrides(
    config: &MissionConfig,
    collected: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, String> {
    build_launch_params(config, &BTreeMap::new(), collected, None)
        .task_overrides
        .into_iter()
        .filter_map(|(task, o)| o.role_id.map(|role| (task, role)))
        .collect()
}

fn dry_run_inputs_section(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> String {
    let mut out = String::from("resolved inputs:\n");
    if collected.is_empty() {
        out.push_str("  (none)\n");
    }
    for (k, v) in collected {
        let rendered = match v {
            serde_json::Value::String(s) => darkmux_types::user_files::escape_text(s),
            other => other.to_string(),
        };
        let note = if launcher_owns(config, k) { " (example id: a real launch mints a fresh one)" } else { "" };
        out.push_str(&format!("  {k} = {rendered}{note}\n"));
    }
    out
}

/// Shows a config's `source_input` and the `task` together, as the coder gets them. Why: #4007.
fn dry_run_coder_task_section(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> String {
    let Some(text) = coder_source_input(config, collected) else { return String::new() };
    let shown = darkmux_types::user_files::escape_text_keeping_lines(&text);
    let lines: String = shown.lines().map(|line| format!("  {line}\n")).collect();
    format!("coder's task:\n{lines}")
}

fn dry_run_graph_section(config: &MissionConfig, roles: &BTreeMap<String, String>) -> String {
    let mut out = String::from("graph:\n");
    if config.phases.is_empty() {
        out.push_str("  (no phases)\n");
    }
    for phase in &config.phases {
        let label = phase.display_name.as_deref().unwrap_or(&phase.id);
        out.push_str(&format!("  phase {label} ({} task(s))\n", phase.tasks.len()));
        for task in &phase.tasks {
            out.push_str(&dry_run_task_lines(task, roles.get(&task.id).map(String::as_str)));
        }
    }
    out
}

fn dry_run_task_lines(task: &mission_config::TaskConfig, role: Option<&str>) -> String {
    let task_label = task.display_name.as_deref().unwrap_or(&task.id);
    let deps = if task.depends_on.is_empty() { String::new() } else { format!(" depends_on={:?}", task.depends_on) };
    let reads = if task.reads.is_empty() { String::new() } else { format!(" reads={:?}", task.reads) };
    let role = role.or(task.role_id.as_deref()).map(|r| format!(" role={r}")).unwrap_or_default();
    let mut out = format!("    task {task_label}{role}{deps}{reads}\n");
    for step in &task.steps {
        out.push_str(&format!("      step {} [{}]\n", step.id, step.kind));
    }
    out
}

pub(crate) fn collect_inputs(
    input_file: Option<&Path>,
    params: &[String],
) -> Result<BTreeMap<String, serde_json::Value>> {
    let mut collected: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    if let Some(path) = input_file {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading --input file {}", path.display()))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("parsing --input file {} as JSON", path.display()))?;
        let obj = value.as_object().ok_or_else(|| {
            anyhow!(
                "--input file {} must contain a JSON object mapping input name -> value",
                path.display()
            )
        })?;
        for (k, v) in obj {
            collected.insert(k.clone(), v.clone());
        }
    }
    for raw in params {
        let (k, v) = raw
            .split_once('=')
            .ok_or_else(|| anyhow!("--param `{raw}` must be in `key=value` form"))?;
        collected.insert(k.to_string(), serde_json::Value::String(v.to_string()));
    }
    Ok(collected)
}

fn refuse_bad_inputs(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    let missing = missing_required_inputs(config, collected);
    if !missing.is_empty() {
        bail!("{}", missing_inputs_message(config, &missing));
    }
    refuse_non_string_inputs(config, collected)?;
    refuse_non_whole_numbers(config, collected)?;
    refuse_bad_workspace_specs(config, collected)
}

/// Refused at launch, a dry run included. Why: #3074.
fn refuse_non_whole_numbers(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    for input in config.inputs.iter().filter(|i| i.whole_number == Some(true)) {
        let Some(value) = collected.get(&input.name) else { continue };
        let text = match value {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            bail!("input `{}` must be a whole number (digits only), got {text:?}", input.name);
        }
    }
    Ok(())
}

fn workspace_spec_inputs(config: &MissionConfig) -> std::collections::BTreeSet<String> {
    let steps = config.phases.iter().flat_map(|p| &p.tasks).flat_map(|t| &t.steps);
    steps
        .filter_map(|s| crew::step_config::workspace_of(&s.kind, &s.config))
        .filter_map(|v| v.strip_prefix("{{")?.strip_suffix("}}").map(|n| n.trim().to_string()))
        .collect()
}

fn workspace_spec_input_problem(name: &str, path: &std::path::Path) -> Option<String> {
    if path.as_os_str().to_string_lossy().trim().is_empty() || path.is_file() {
        return None;
    }
    let found = if path.is_dir() { "a directory" } else { "not an existing file" };
    Some(format!(
        "input `{name}` is {found} ({}), but it takes a workspace SPEC file (a JSON document naming \
         the sources to review), not a checkout or a missing path",
        path.display()
    ))
}

/// Refused before the mint: a plan step reads the spec only after it. An unset input is left to the plan step. Why: #3038.
fn refuse_bad_workspace_specs(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    use darkmux_types::user_files::{check_path, no_retired, UserFileKind};
    let mut refusal =
        darkmux_types::config_enum::PreflightRefusal::none(darkmux_types::config_enum::Scope::MissionLaunch);
    for name in workspace_spec_inputs(config) {
        let Some(path) = collected.get(&name).and_then(serde_json::Value::as_str).map(std::path::PathBuf::from) else {
            continue;
        };
        if let Some(problem) = workspace_spec_input_problem(&name, &path) {
            bail!("mission config \"{}\": {problem}", config.id);
        }
        if path.is_file() {
            refusal.files.extend(check_path::<darkmux_crew::workspace_spec::WorkspaceSpec>(
                UserFileKind::WorkspaceSpec,
                &path,
                &no_retired,
            ));
        }
    }
    Ok(refusal.into_result()?)
}

/// Supplied always wins, even an empty string; an `ignored` input is never defaulted. Why: #2310.
pub(crate) fn apply_input_defaults(
    config: &MissionConfig,
    collected: &mut BTreeMap<String, serde_json::Value>,
) {
    for input in &config.inputs {
        if input.ignored == Some(true) {
            continue;
        }
        let Some(default) = input.default.as_ref() else {
            continue;
        };
        collected.entry(input.name.clone()).or_insert_with(|| default.clone());
    }
}

fn missing_required_inputs<'a>(
    config: &'a MissionConfig,
    collected: &BTreeMap<String, serde_json::Value>,
) -> Vec<&'a mission_config::MissionInput> {
    config
        .inputs
        .iter()
        .filter(|i| i.is_required_of_operator())
        .filter(|i| !collected.contains_key(&i.name))
        .collect()
}

fn missing_inputs_message(config: &MissionConfig, missing: &[&mission_config::MissionInput]) -> String {
    let mut msg = format!("mission launch: config \"{}\" is missing required input(s):\n", config.id);
    for i in missing {
        msg.push_str(&format!("  - {}", i.name));
        if let Some(d) = &i.description {
            msg.push_str(&format!(": {d}"));
        }
        msg.push('\n');
    }
    msg.push_str("\nExample --input file:\n");
    let mut obj = serde_json::Map::new();
    for i in &config.inputs {
        if i.is_launcher_supplied() {
            continue; // launcher-supplied — never asked of the operator
        }
        obj.insert(i.name.clone(), serde_json::Value::String(format!("<{}>", i.name)));
    }
    msg.push_str(&serde_json::to_string_pretty(&serde_json::Value::Object(obj)).unwrap_or_default());
    msg.push_str("\n\nOr pass each as --param:\n  ");
    msg.push_str(
        &config
            .inputs
            .iter()
            .filter(|i| !i.is_launcher_supplied())
            .map(|i| format!("--param {}=<{}>", i.name, i.name))
            .collect::<Vec<_>>()
            .join(" "),
    );
    msg
}

fn declared_inert_input_warning(config_id: &str, name: &str, has_default: bool) -> String {
    if has_default {
        format!(
            "input `{name}` is declared with a default but referenced by no step; the default \
             changes nothing about this run — mark it `\"ignored\": true` with an \
             `ignored_reason`, reference it as `{{{{{name}}}}}` in a step's config, or delete it"
        )
    } else {
        format!(
            "input `{name}` is declared by \"{config_id}\" but referenced by no step and read by \
             no launcher — supplying it would do nothing; mark it `\"ignored\": true` with an \
             `ignored_reason`, reference it as `{{{{{name}}}}}` in a step's config, or delete it"
        )
    }
}

pub(crate) const LAUNCHER_FLAGS: &[&str] = &["dry_run", "force"];

fn is_consumable_input(config: &MissionConfig, key: &str) -> bool {
    config.inputs.iter().any(|i| i.name == key)
        || LAUNCHER_FLAGS.contains(&key)
        || (key == "args" && (mission_config::takes_panel_args(config) || config.cmd.is_some()))
}

/// Refused, never carried along with a warning (contract 9). Why: #3656.
fn refuse_undeclared_inputs(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    let refused: Vec<String> = collected
        .keys()
        .filter(|k| !is_consumable_input(config, k))
        .map(|k| undeclared_input_line(config, k))
        .collect();
    if refused.is_empty() {
        return Ok(());
    }
    bail!(
        "mission launch: {}\n{}\nNothing was minted: fix the name, or declare the input in the config's `inputs`.",
        refused.join("\n"),
        declared_inputs_line(config)
    )
}

fn undeclared_input_line(config: &MissionConfig, key: &str) -> String {
    let hint = darkmux_types::user_files::closest(key, config.inputs.iter().map(|i| i.name.as_str()))
        .map(|near| format!("; the closest is `{near}`"))
        .unwrap_or_default();
    format!("input `{key}` is not declared by config \"{}\"{hint}", config.id)
}

fn declared_inputs_line(config: &MissionConfig) -> String {
    if config.inputs.is_empty() {
        return format!("Config \"{}\" declares no inputs.", config.id);
    }
    let names: Vec<String> = config.inputs.iter().map(|i| format!("`{}`", i.name)).collect();
    format!("Declared inputs: {}.", names.join(", "))
}

const LAUNCHER_STRING_INPUTS: &[&str] =
    &["args", "base", "branch", "image", "mod_seat_profile", "profiles", "role", "rules", "workdir"];

/// `as_str()` reads a non-string as `None`, so it is refused, naming the type but never the value. Why: #3635.
fn refuse_non_string_inputs(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    for name in launcher_inputs(LAUNCHER_STRING_INPUTS, config) {
        let Some(value) = collected.get(name).filter(|v| !v.is_string()) else { continue };
        bail!(
            "mission launch: config \"{}\": input `{name}` takes {}, got {}. Nothing was minted.",
            config.id,
            string_input_shape(name),
            json_type_phrase(value)
        );
    }
    Ok(())
}

fn string_input_shape(name: &str) -> &'static str {
    match name {
        "rules" => "a string: a comma-separated list of rule ids (for example `\"test-gap,swallowed-error\"`)",
        _ => "a string",
    }
}

fn json_type_phrase(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "JSON null",
        serde_json::Value::Bool(_) => "a JSON boolean",
        serde_json::Value::Number(_) => "a JSON number",
        serde_json::Value::String(_) => "a JSON string",
        serde_json::Value::Array(_) => "a JSON array",
        serde_json::Value::Object(_) => "a JSON object",
    }
}

fn refuse_bad_launch_overrides(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    refuse_unknown_mod_seat_profile(collected)?;
    if collected.contains_key("role") && config_uses_coder_phase_kinds(config) {
        let known: Vec<String> = crew::loader::load_roles()
            .context("mission launch: `role` was supplied, but the role library could not be read to verify it")?
            .into_iter()
            .map(|r| r.id)
            .collect();
        refuse_unknown_role_override(config, collected, &known)?;
    }
    Ok(())
}

/// Why: #3634.
fn refuse_unknown_role_override(
    config: &MissionConfig,
    collected: &BTreeMap<String, serde_json::Value>,
    known: &[String],
) -> Result<()> {
    if !config_uses_coder_phase_kinds(config) {
        return Ok(());
    }
    let Some(role) = collected.get("role").and_then(|v| v.as_str()) else { return Ok(()) };
    if known.iter().any(|k| k == role) {
        return Ok(());
    }
    let hint = darkmux_types::user_files::closest(role, known.iter().map(String::as_str))
        .map(|c| format!("; the closest is `{c}`"))
        .unwrap_or_default();
    bail!(
        "mission launch: `role={role}` names no role{hint}. `darkmux role list` shows the roles. \
         Refused before anything was minted: the coder task would dispatch a role that does not exist."
    )
}

/// An unknown profile would silently fall back to `default_profile`, a different tier. Why: #2310, #44.
fn refuse_unknown_mod_seat_profile(collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    let Some(seat) = collected.get("mod_seat_profile").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty())
    else {
        return Ok(());
    };
    let loaded = darkmux_profiles::profiles::load_registry(collected.get("profiles").and_then(|v| v.as_str()))
        .context(
            "mission launch: `mod_seat_profile` was supplied, but the profile registry could not be read, so the \
             name cannot be verified",
        )?;
    if loaded.registry.profiles.contains_key(seat) {
        return Ok(());
    }
    let mut defined: Vec<&str> = loaded.registry.profiles.keys().map(String::as_str).collect();
    defined.sort_unstable();
    let hint = darkmux_types::user_files::closest(seat, defined.iter().copied())
        .map(|c| format!("; the closest is `{c}`"))
        .unwrap_or_default();
    let listed = if defined.is_empty() {
        "  (the registry defines no profiles)".to_string()
    } else {
        defined.iter().map(|d| format!("  {d}")).collect::<Vec<_>>().join("\n")
    };
    bail!(
        "mission launch: `mod_seat_profile={seat}` names no profile in the registry{hint}.\n\
         Defined profiles:\n{listed}\n\
         Run `darkmux profile list` to see them. This is refused rather than resolved \
         to the default profile: the endpoint create-mod seat exists to put this task \
         on a DIFFERENT tier, and quietly running it on the default would look \
         identical in the graph and in every flow record."
    )
}

/// Unique per call, never derived from inputs. Why: #1503.
pub(crate) fn mint_run_id(config_id: &str) -> Result<String> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let token_src = format!("{nanos}-{pid}-{n}");
    let digest = blake3::hash(token_src.as_bytes());
    let hex = digest.to_hex();
    let secs = nanos / 1_000_000_000;
    let id = format!("{config_id}-{secs}-{}", &hex.as_str()[..6]);
    fleet::validate_identifier("mission_id", &id)?;
    Ok(id)
}

/// A grouping key over operator-supplied inputs only, never `mission_id`. Why: #1503.
pub(crate) fn spec_fingerprint(collected: &BTreeMap<String, serde_json::Value>) -> Result<String> {
    let canon =
        serde_json::to_string(collected).context("serializing collected inputs for the spec fingerprint")?;
    let digest = blake3::hash(canon.as_bytes());
    Ok(digest.to_hex().as_str()[..10].to_string())
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn new_planned_phase(
    mission_id: &str,
    real_id: &str,
    description: Option<&str>,
    display_name: Option<&str>,
    now: u64,
) -> Phase {
    Phase {
        id: real_id.to_string(),
        mission_id: mission_id.to_string(),
        description: description.unwrap_or_default().to_string(),
        display_name: display_name.map(String::from),
        status: PhaseStatus::Planned,
        created_ts: now,
        started_ts: None,
        completed_ts: None,
        abandoned_ts: None,
        task_ids: Vec::new(),
    }
}

/// Pure, so a caller gets the same map the mint derives, before minting. Why: #1417.
pub(crate) fn derive_phase_ids(mission_id: &str, config: &MissionConfig) -> BTreeMap<String, String> {
    config.phases.iter().map(|p| (p.id.clone(), format!("{mission_id}-{}", p.id))).collect()
}

pub(crate) fn ensure_mission_and_phases_with_provenance_and_start_payload(
    mission_id: &str,
    config: &MissionConfig,
    description: Option<&str>,
    source_input: Option<String>,
    spec: Option<MissionSpec>,
    start_payload: Option<serde_json::Value>,
) -> Result<BTreeMap<String, String>> {
    let real_phase_ids: BTreeMap<String, String> = derive_phase_ids(mission_id, config);

    let mission_path = crew::lifecycle::mission_path(mission_id);
    if let Some(parent) = mission_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // `create_new` claims the id atomically, so two racing launches cannot both pass. Why: #3074.
    #[cfg(unix)]
    let claim_res = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&mission_path)
    };
    #[cfg(not(unix))]
    let claim_res = std::fs::OpenOptions::new().write(true).create_new(true).open(&mission_path);

    match claim_res {
        Ok(file) => drop(file),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!(
                "mission launch: run id `{mission_id}` already exists on disk — this should be \
                 impossible (run ids are minted uniquely per launch, never derived from inputs, \
                 see `mint_run_id`); if you're hitting this, it's either a genuine id collision or \
                 a re-run against a copied/restored `.darkmux` directory. Rename or remove the \
                 existing record and relaunch — implicit reuse/reopen was removed in #1503."
            );
        }
        Err(err) => {
            return Err(err).with_context(|| format!("claiming {}", mission_path.display()));
        }
    }

    let now = now_unix();
    let mission = Mission {
        id: mission_id.to_string(),
        description: description
            .map(String::from)
            .or_else(|| config.description.clone())
            .unwrap_or_else(|| config.name.clone()),
        status: MissionStatus::Active,
        phase_ids: config.phases.iter().map(|p| real_phase_ids[&p.id].clone()).collect(),
        created_ts: now,
        started_ts: None,
        finalized_ts: None,
        source_input: source_input.or_else(|| config.source_input.clone()),
        ticket: config.ticket.clone(),
        spec,
        // Stamped at mint so `/runs` has a machine after the flow join window. Why: #1810.
        machine: crate::flow::resolve_machine_id(),
    };
    save_claimed_mission(&mission_path, || crew::lifecycle::save_mission(&mission))?;

    for phase in &config.phases {
        let real_id = &real_phase_ids[&phase.id];
        let p = new_planned_phase(
            mission_id,
            real_id,
            phase.description.as_deref(),
            phase.display_name.as_deref(),
            now,
        );
        crew::lifecycle::save_phase(&p).with_context(|| format!("persisting phase {real_id}"))?;
    }

    crew::lifecycle::mission_start_with_reasoning_and_payload(
        mission_id,
        Some(&format!("launched from config `{}`", config.id)),
        start_payload,
    )
    .context("starting the newly-minted mission")?;

    Ok(real_phase_ids)
}

/// On a failed save the claim is removed: an empty `mission.json` reads as a minted mission. Why: #3087.
fn save_claimed_mission(mission_path: &Path, save: impl FnOnce() -> Result<()>) -> Result<()> {
    save().context("persisting mission.json").inspect_err(|_| {
        let _ = std::fs::remove_file(mission_path);
    })
}

/// `outcome_from` overrides the positional last-task default; an unknown or disabled target is a loud `Err`. Why: #2310, #2345.
fn run_summary_payload(
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &BTreeMap<String, Step>,
) -> Result<Option<serde_json::Value>> {
    let task = outcome_task(config, real_phase_ids, tasks)?;
    let Some(task) = task else { return Ok(None) };
    let Some(last_step_id) = task.step_ids.last() else { return Ok(None) };
    let Some(step) = steps.get(last_step_id) else { return Ok(None) };
    if step.status != crew::types::NodeStatus::Complete {
        return Ok(None);
    }
    let Some(output) = step.output.as_deref() else { return Ok(None) };
    Ok(match serde_json::from_str::<serde_json::Value>(output.trim()) {
        Ok(v) => promoted_step_body(v),
        Err(_) => None,
    })
}

/// One resolution for the close payload and the exit-code status. Why: #2310.
fn outcome_task<'a>(
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &'a [crew::types::Task],
) -> Result<Option<&'a crew::types::Task>> {
    let task: Option<&crew::types::Task> = match &config.outcome_from {
        Some(doc_task_id) => {
            let params = LaunchParams {
                phase_ids: real_phase_ids.clone(),
                task_overrides: BTreeMap::new(),
                step_config_overrides: BTreeMap::new(),
                input_values: BTreeMap::new(),
            };
            let real_ids = mission_config::interpret::real_task_ids(config, &params);
            let real_id = match real_ids.get(doc_task_id) {
                None => bail!(
                    "mission config \"{}\" declares outcome_from \"{doc_task_id}\", but no task \
                     with that id exists in its phases — name a real task id, or remove \
                     outcome_from to fall back to the positional \"last phase's last task\" rule \
                     (#2310 P3)",
                    config.id
                ),
                Some(ids) if ids.is_empty() => bail!(
                    "mission config \"{}\" declares outcome_from \"{doc_task_id}\", but that task \
                     declares a `grow` template and is never itself minted — name a real, \
                     non-template task id (#2310 P3)",
                    config.id
                ),
                Some(ids) => &ids[0],
            };
            let found = tasks.iter().find(|t| &t.id == real_id);
            if found.is_none() {
                // Backstop for a pruned target that got past `validate`. Why: #2345.
                bail!(
                    "mission config \"{}\" declares outcome_from \"{doc_task_id}\", but no minted \
                     task carries that id — it is declared in `phases` but was never minted this \
                     run (most likely `enabled: false` on the task or its owning phase). Enable \
                     the task, or name a different one (#2345 CONSIDER-2)",
                    config.id
                );
            }
            found
        }
        None => {
            let real_phase_id = config.phases.last().and_then(|p| real_phase_ids.get(&p.id));
            real_phase_id.and_then(|real_phase_id| tasks.iter().rfind(|t| &t.phase_id == real_phase_id))
        }
    };
    Ok(task)
}

/// Only an explicit `outcome_from` opts in: the positional guess would flip a Degraded run's exit 0. Why: #2310, #1893.
fn delivery_failed(
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &BTreeMap<String, Step>,
) -> bool {
    if config.outcome_from.is_none() {
        return false;
    }
    let Ok(Some(task)) = outcome_task(config, real_phase_ids, tasks) else { return false };
    let statuses: Vec<NodeStatus> =
        task.step_ids.iter().filter_map(|id| steps.get(id)).map(|s| s.status).collect();
    // Why: #3742.
    statuses.iter().any(|s| *s != NodeStatus::Complete)
}

pub(crate) fn promoted_step_body(value: serde_json::Value) -> Option<serde_json::Value> {
    match value {
        serde_json::Value::Object(mut o) => match (o.contains_key("kind"), o.remove("body")) {
            (true, Some(body @ serde_json::Value::Object(_))) => Some(body),
            (true, _) => None,
            (false, _) => Some(serde_json::Value::Object(o)),
        },
        _ => None,
    }
}

fn task_declares_rule(task: &mission_config::TaskConfig) -> Option<String> {
    task.steps.iter().find_map(|s| crew::step_config::crawl_identity(&s.kind, &s.config).rule)
}

/// An explicitly empty value selects nothing, never all. Why: #2301.
fn rule_selection(
    collected: &BTreeMap<String, serde_json::Value>,
) -> Option<std::collections::BTreeSet<String>> {
    let csv = collected.get("rules").and_then(|v| v.as_str())?;
    Some(csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
}

fn prune_for_launch(
    config: &MissionConfig,
    collected: &BTreeMap<String, serde_json::Value>,
) -> Result<(MissionConfig, mission_config::prune::PruneReport)> {
    let Some(wanted) = rule_selection(collected) else {
        return Ok(mission_config::prune::prune_disabled(config));
    };
    check_rules_declared(config, &wanted)?;
    Ok(mission_config::prune::prune_with_selection(config, &|task| {
        task_declares_rule(task).is_none_or(|rule| wanted.contains(&rule))
    }))
}

/// Why: #3631.
fn check_rules_declared(config: &MissionConfig, wanted: &std::collections::BTreeSet<String>) -> Result<()> {
    let declared: std::collections::BTreeSet<String> =
        config.phases.iter().flat_map(|p| &p.tasks).filter_map(task_declares_rule).collect();
    let unknown: Vec<String> =
        wanted.iter().filter(|w| !declared.contains(*w)).map(|w| unknown_rule_line(w, &declared)).collect();
    if unknown.is_empty() {
        return Ok(());
    }
    bail!(
        "mission launch: input `rules` names a rule config \"{}\" does not declare:\n{}\n\
         Declared rules: {}. Refused rather than pruned: an unknown name selects no task, so the \
         launch would plan none of the rules you meant.",
        config.id,
        unknown.join("\n"),
        declared_rules_list(&declared),
    )
}

fn unknown_rule_line(name: &str, declared: &std::collections::BTreeSet<String>) -> String {
    let hint = darkmux_types::user_files::closest(name, declared.iter().map(String::as_str))
        .map(|c| format!("; the closest is `{c}`"))
        .unwrap_or_default();
    format!("  `{name}` is not declared{hint}")
}

fn declared_rules_list(declared: &std::collections::BTreeSet<String>) -> String {
    if declared.is_empty() {
        return "(none)".to_string();
    }
    declared.iter().map(|d| format!("`{d}`")).collect::<Vec<_>>().join(", ")
}


fn build_launch_params(
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    collected: &BTreeMap<String, serde_json::Value>,
    repo_root: Option<&std::path::Path>,
) -> LaunchParams {
    let mut task_overrides = BTreeMap::new();
    if config_uses_coder_phase_kinds(config) {
        let role = collected.get("role").and_then(|v| v.as_str());
        let image = collected.get("image").and_then(|v| v.as_str());
        let workdir = collected.get("workdir").and_then(|v| v.as_str()).map(std::path::PathBuf::from);
        // Identified by step kind, so a renamed task in a copied config still gets its overrides. Why: #1549.
        let coder_task = task_id_declaring_step_kind(config, "mission.coder");
        let verify_task = task_id_declaring_step_kind(config, "mission.verify");
        // Recorded so finalize and abort never read the branch back from a HEAD the run could repoint. Why: #3457.
        let worktree_task = task_id_declaring_step_kind(config, "mission.worktree");
        let branch = collected.get("branch").and_then(|v| v.as_str()).map(String::from);
        if let Some(task) = worktree_task.filter(|_| branch.is_some() || repo_root.is_some()) {
            task_overrides.insert(
                task,
                TaskOverride { branch, repo_root: repo_root.map(std::path::Path::to_path_buf), ..Default::default() },
            );
        }
        if let Some(coder_task) = coder_task {
            if let Some(role) = role {
                task_overrides.insert(
                    coder_task,
                    TaskOverride {
                        role_id: Some(role.to_string()),
                        workdir: workdir.clone(),
                        image: image.map(String::from),
                        description: Some(format!("dispatch `{role}` into the worktree")),
                        ..Default::default()
                    },
                );
            } else if workdir.is_some() || image.is_some() {
                task_overrides.insert(
                    coder_task,
                    TaskOverride { workdir: workdir.clone(), image: image.map(String::from), ..Default::default() },
                );
            }
        }
        if let (Some(workdir), Some(verify_task)) = (workdir, verify_task) {
            task_overrides.insert(verify_task, TaskOverride { workdir: Some(workdir), ..Default::default() });
        }
    }

    LaunchParams {
        phase_ids: real_phase_ids.clone(),
        task_overrides,
        step_config_overrides: BTreeMap::new(),
        input_values: collected.clone(),
    }
}

fn task_id_declaring_step_kind(config: &MissionConfig, kind: &str) -> Option<String> {
    config
        .phases
        .iter()
        .flat_map(|p| p.tasks.iter())
        .find(|t| t.steps.iter().any(|s| s.kind == kind))
        .map(|t| t.id.clone())
}

fn config_uses_coder_phase_kinds(config: &MissionConfig) -> bool {
    config.phases.iter().any(|p| {
        p.tasks
            .iter()
            .any(|t| t.steps.iter().any(|s| CODER_PHASE_TIER3_KINDS.contains(&s.kind.as_str())))
    })
}

fn non_blank(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|t| !t.is_empty())
}

/// The config's own `source_input` stands for every launch, so the task is added to it, never in its place. Why: #4007.
fn coder_source_input(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Option<String> {
    if !reads_coder_task(config) {
        return None;
    }
    let standing = non_blank(config.source_input.as_deref());
    let task = non_blank(collected.get(CODER_TASK_INPUT).and_then(|v| v.as_str()));
    match (standing, task) {
        (Some(standing), Some(task)) => Some(format!("{standing}\n\nTask:\n{task}")),
        (one, other) => one.or(other).map(String::from),
    }
}

/// Compared word by word, so re-wrapping the built-in's text does not turn it into a task. Why: #4007.
fn describes_its_own_work(phase: &mission_config::PhaseConfig) -> bool {
    let words = || phase.description.as_deref().unwrap_or_default().split_whitespace();
    words().next().is_some() && !words().eq(BUILTIN_CODER_PHASE_DESCRIPTION.split_whitespace())
}

/// Refuses a launch whose coder would get only the built-in's generic description. Why: #4007.
fn refuse_coder_with_no_task(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    let coder_phase =
        config.phases.iter().find(|p| p.tasks.iter().flat_map(|t| &t.steps).any(|s| s.kind == "mission.coder"));
    let Some(phase) = coder_phase else { return Ok(()) };
    if describes_its_own_work(phase) || coder_source_input(config, collected).is_some() {
        return Ok(());
    }
    bail!(
        "mission launch: config \"{}\" gives the coder no task, so nothing was minted. {}",
        config.id,
        no_coder_task_remedy(config)
    )
}

/// A copy saved before `task` existed refuses `--param task=`, so it is not offered there. Why: #4007.
fn no_coder_task_remedy(config: &MissionConfig) -> &'static str {
    if config.inputs.iter().any(|i| i.name == CODER_TASK_INPUT) {
        "Pass `--param task=\"<what the coder should do>\"`, or set `source_input` in the config."
    } else {
        "Set `source_input` in the config to what the coder should do. Add an input named `task` to its `inputs` to \
         give the task at launch instead."
    }
}

fn precheck_coder_phase_inputs(
    config: &MissionConfig,
    collected: &BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    let missing: Vec<&str> = ["workdir", "branch", "base"]
        .into_iter()
        .filter(|name| collected.get(*name).and_then(|v| v.as_str()).is_none())
        .collect();
    if !missing.is_empty() {
        bail!(
            "mission launch: config \"{}\" uses the coder-phase step kinds \
             (mission.worktree/mission.coder/mission.verify) but these input(s) were not \
             supplied: {}. Nothing was minted — pass each as --param <name>=<value> (or in \
             --input's JSON file), and declare them in the config's `inputs` so this is \
             caught by the standard required-inputs gate.",
            config.id,
            missing.join(", ")
        );
    }
    refuse_coder_with_no_task(config, collected)
}

/// Every later reader, and the records a teardown goes by, get the one path the operator meant. Why: #3743.
fn fix_workdir(collected: &mut BTreeMap<String, serde_json::Value>) -> Result<()> {
    let Some(typed) = collected.get("workdir").and_then(|v| v.as_str()) else { return Ok(()) };
    let workdir = darkmux_types::workdir::new_workdir(std::path::Path::new(typed))?;
    collected.insert("workdir".to_string(), serde_json::json!(workdir.to_string_lossy()));
    Ok(())
}

/// The same `Arc`s `launch` seeds onto the run's `ArtifactBus`, kept to read the gate outcome after the run. Why: #1530.
pub(crate) struct CoderPhaseHandles {
    coder_slot: Arc<Mutex<Option<coder_phase::CoderStepResult>>>,
    verify_slot: Arc<Mutex<Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>>>,
    context: Arc<coder_phase::CoderPhaseContext>,
    workdir: std::path::PathBuf,
    branch: String,
    real_phase_id: String,
    session: SessionId,
}

/// Registered once by `all_step_kinds`: the kinds are stateless unit structs. Why: #1530.
fn register_coder_phase_step_kinds(registry: &crew::step_kinds::StepKindRegistry) -> Result<()> {
    registry
        .register(Arc::new(coder_phase::MissionWorktreeStepKind))
        .map_err(|e| anyhow!("registering mission.worktree: {e}"))?;
    registry
        .register(Arc::new(coder_phase::MissionCoderStepKind))
        .map_err(|e| anyhow!("registering mission.coder: {e}"))?;
    registry
        .register(Arc::new(coder_phase::MissionVerifyStepKind))
        .map_err(|e| anyhow!("registering mission.verify: {e}"))?;
    Ok(())
}

/// `registry` must already hold the three coder-phase kinds; registering them again hits the duplicate-id guard. Why: #1530.
fn register_coder_phase_kinds(
    registry: &crew::step_kinds::StepKindRegistry,
    mission_id: &str,
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    collected: &BTreeMap<String, serde_json::Value>,
    timeout_seconds: u32,
    steps: &mut BTreeMap<String, crew::types::Step>,
) -> Result<CoderPhaseHandles> {
    for kind in CODER_PHASE_TIER3_KINDS {
        registry.get(kind).with_context(|| {
            format!(
                "internal error: register_coder_phase_kinds called against a registry missing \
                 `{kind}` — the caller must build it via `all_step_kinds` (or otherwise call \
                 `register_coder_phase_step_kinds` first)"
            )
        })?;
    }

    let require = |name: &str| -> Result<String> {
        collected
            .get(name)
            .and_then(|v| v.as_str())
            .map(String::from)
            .ok_or_else(|| {
                anyhow!(
                    "mission launch: config `{}` uses the coder-phase step kinds but no \
                     `{name}` input was supplied",
                    config.id
                )
            })
    };
    let workdir = std::path::PathBuf::from(require("workdir")?);
    let branch = require("branch")?;
    let base = require("base")?;
    let role = collected
        .get("role")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| "coder".to_string());
    let image = collected.get("image").and_then(|v| v.as_str()).map(String::from);

    let phase_doc_id = config
        .phases
        .iter()
        .find(|p| p.tasks.iter().any(|t| t.steps.iter().any(|s| CODER_PHASE_TIER3_KINDS.contains(&s.kind.as_str()))))
        .map(|p| p.id.clone())
        .ok_or_else(|| anyhow!("mission launch: internal error — no phase in `{}` declares a coder-phase step", config.id))?;
    let real_phase_id = real_phase_ids[&phase_doc_id].clone();
    let session = SessionId::phase(RunId::mission(mission_id)?, &real_phase_id);

    let coder_slot: Arc<Mutex<Option<coder_phase::CoderStepResult>>> = Arc::new(Mutex::new(None));
    let verify_slot: Arc<
        Mutex<Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>>,
    > = Arc::new(Mutex::new(None));

    let repo_root = coder_phase::launch_repo_root(&workdir)?;

    // The budget is knowable before the graph runs; the brief itself is composed once, when the coder step runs. Why: #1546.
    let injected_budget_chars = coder_phase::injected_budget_chars(
        // Sized from the role's mapped profile, the model that reads the brief, never `default_profile`. Why: #2905.
        crew::dispatch_internal::resolve_context_window_internal(Some(&role), None, None)?,
    );
    let coder_step_id = format!("{real_phase_id}-coder-step");
    let coder_step = steps.get_mut(&coder_step_id).ok_or_else(|| {
        anyhow!(
            "mission launch: internal error — no `{coder_step_id}` step in the interpreted \
             `{}` graph",
            config.id
        )
    })?;
    coder_step.config = serde_json::json!({
        "timeout_seconds": timeout_seconds,
        "image": image,
        "injected_budget_chars": injected_budget_chars,
    });

    let context = Arc::new(coder_phase::CoderPhaseContext {
        repo_root,
        wt_path: workdir.clone(),
        branch: branch.clone(),
        base,
        mission_id: mission_id.to_string(),
        phase_id: real_phase_id.clone(),
        role,
    });

    Ok(CoderPhaseHandles {
        coder_slot,
        verify_slot,
        context,
        workdir,
        branch,
        real_phase_id,
        session,
    })
}

/// Only a worktree bail or a coder dispatch error finalizes; the gate exits hold the phase Running for sign-off. Why: #1433.
fn gate_outcome_reached_no_gate(outcome: &Result<i32>) -> bool {
    matches!(outcome, Err(_) | Ok(1))
}

/// `phase_id`, and every phase whose work it waits for, directly or through another.
fn phase_and_those_it_needs<'a>(phase_id: &'a str, tasks: &'a [crew::types::Task]) -> Vec<&'a str> {
    let mut phases = vec![phase_id];
    let mut next = 0;
    while let Some(phase) = phases.get(next).copied() {
        let needed = tasks.iter().filter(|t| t.phase_id == phase).flat_map(|t| t.depends_on.iter().chain(&t.reads));
        for dep in needed.filter_map(|id| tasks.iter().find(|t| &t.id == id)) {
            if !phases.contains(&dep.phase_id.as_str()) {
                phases.push(&dep.phase_id);
            }
        }
        next += 1;
    }
    phases
}

/// The abort that cut `phase_id` off: its own, or one of a phase it needs. Any other says nothing about it. Why: #3763.
fn aborted_phase(phase_id: &str, tasks: &[crew::types::Task], steps: &BTreeMap<String, crew::types::Step>) -> Option<&'static str> {
    let stop = crew::step_stop::PHASE_ABORT;
    let has = |phase: &str, is: &dyn Fn(&crew::types::Step) -> bool| {
        tasks.iter().filter(|t| t.phase_id == phase).flat_map(|t| &t.step_ids).filter_map(|id| steps.get(id)).any(is)
    };
    let cut_off = has(phase_id, &|s| s.status == NodeStatus::Abandoned);
    let aborted = |phase: &&str| has(phase, &|s| s.stop_reason.as_deref() == Some(stop));
    (cut_off && phase_and_those_it_needs(phase_id, tasks).iter().any(aborted)).then_some(stop)
}

/// A phase aborted before its gate has no gate to report: its steps were cut off, not reviewed. Why: #3743.
fn coder_phase_outcome(stop: Option<&'static str>, at_gate: impl FnOnce() -> Result<i32>) -> Result<i32> {
    match stop {
        Some(stop) => bail!("the operator aborted the phase (`{stop}`)"),
        None => at_gate(),
    }
}

/// Complete vs error keys on reaching the gate, not `Ok(0)`: QA findings (2, 3) are finished work. Why: #1877.
fn coder_branch_terminal_bookend(
    outcome: &Result<i32>,
    stop: Option<&'static str>,
    config_id: &str,
    run: &RunId,
) -> (bool, flow::FlowRecord) {
    let reached_gate = !gate_outcome_reached_no_gate(outcome);
    let record = run_bookend_record(
        if reached_gate { flow::Edge::Complete } else { flow::Edge::Error },
        config_id,
        run,
        RunPayload {
            gate: Some("coder-phase".to_string()),
            stop_reason: stop.map(str::to_string),
            ..RunPayload::ended(reached_gate)
        },
    );
    (reached_gate, record)
}

/// Found by `StepKind::is_gate`, not a step-id convention; falls back to `default_id`, failing open. Why: #1530.
fn resolve_gate_step_id(
    registry: &crew::step_kinds::StepKindRegistry,
    steps: &BTreeMap<String, crew::types::Step>,
    default_id: String,
) -> String {
    steps
        .values()
        .find(|s| registry.get(&s.kind).map(|k| k.is_gate()).unwrap_or(false))
        .map(|s| s.id.clone())
        .unwrap_or(default_id)
}

/// Never names an input `review` does not declare, which a launch refuses. Why: #3656.
fn review_rerun_command(workdir: &Path) -> String {
    format!(
        "darkmux mission launch review --param diff_file=<diff> --param workspace=<spec> \
         (<diff>: the worktree's change as a unified diff; <spec>: a workspace spec whose one source is \
         the path {})",
        workdir.display()
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReviewHold {
    Unreadable,
    /// Why: #3740.
    NotMeasured { lines: Vec<String>, tool_ignore_lines: Vec<String> },
}

fn review_hold(review: &crate::phase_review::PhaseReviewOutput) -> Option<ReviewHold> {
    if review.diff_files_changed.is_none() {
        return Some(ReviewHold::NotMeasured {
            lines: review.not_measured.clone(),
            tool_ignore_lines: review.tool_ignore_lines.clone(),
        });
    }
    (review.verdict == ReviewVerdict::Indeterminate).then_some(ReviewHold::Unreadable)
}

fn print_review_hold(hold: &ReviewHold, workdir: &Path, mission_id: &str) {
    match hold {
        ReviewHold::Unreadable => {
            println!(
                "\n{}",
                style::warn(
                    "⚠ QA response was unreadable — no severity markers and no clean marker. \
                     The review may not have engaged with the format (empty/truncated reply, \
                     or an unrecognized marker style). This is NOT a pass."
                )
            );
            println!("  {}", style::dim("inspect the review output above, then either:"));
            println!("  {} {}", style::dim("→ re-run QA: "), review_rerun_command(workdir));
            println!("  {} darkmux mission finalize {mission_id}", style::dim("→ or adjudicate manually and finalize: "));
        }
        ReviewHold::NotMeasured { lines, tool_ignore_lines } => print_not_measured(lines, tool_ignore_lines, workdir, mission_id),
    }
}

/// Re-running QA on the same worktree sees the same thing, so it is not offered. Why: #3740.
fn print_not_measured(lines: &[String], tool_ignore_lines: &[String], workdir: &Path, mission_id: &str) {
    println!(
        "\n{}",
        style::warn("⚠ QA could not see the whole change, so its verdict is NOT a pass. It could not see:")
    );
    let escape = darkmux_types::user_files::escape_text;
    for line in lines {
        println!("  {} {}", style::dim("·"), escape(line));
    }
    if lines.is_empty() {
        println!("  {} the files changed could not be counted", style::dim("·"));
    }
    for line in not_measured_remedy(tool_ignore_lines, &workdir.display().to_string(), mission_id) {
        println!("  {}", style::dim(&escape(&line)));
    }
}

/// A directory a new `.gitignore` hides is never trusted; the base branch must ignore it. Why: #3740.
fn not_measured_remedy(tool_ignore_lines: &[String], workdir: &str, mission_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !tool_ignore_lines.is_empty() {
        out.push("→ these look like Python tool directories. Add these lines to the base branch's .gitignore:".to_string());
        out.extend(tool_ignore_lines.iter().map(|l| format!("    {l}")));
        out.push("  once the base branch ignores them, later reviews of such runs stay measured.".to_string());
    }
    out.push(format!("→ or review those paths in the worktree yourself: {workdir}"));
    out.push(format!("  then sign off by hand: darkmux mission finalize {mission_id}"));
    out
}

/// Why `what` was cut off before it started, in a run no operator stopped. Why: #3744.
fn never_reached(what: &str) -> String {
    if !crate::launch_guard::wall_clock_exceeded() {
        return format!("{what} did not run");
    }
    let bound = darkmux_types::config_access::mission_wall_clock_timeout_seconds();
    format!("the run reached its wall-clock bound of {bound}s before {what} ran")
}

fn why_no_review(verify: &crew::types::Step, result: Option<Result<crate::phase_review::PhaseReviewOutput, String>>) -> String {
    match result {
        Some(Err(msg)) => msg,
        _ if verify.status == NodeStatus::Error => "QA dispatch failed".to_string(),
        _ => never_reached("the review"),
    }
}

/// The coder finished and no review did: the gate holds for a person to review by hand.
fn hold_without_a_review(
    mission_id: &str,
    handles: &CoderPhaseHandles,
    verify: &crew::types::Step,
    tokens_total: u64,
    failed_verifiers: &[darkmux_trajectory::FailedExec],
) {
    let result = handles.verify_slot.lock().expect("mission.verify result mutex poisoned").take();
    let why = why_no_review(verify, result);
    println!("\n{}", style::header("▶ gate — QA unavailable, manual review required"));
    println!("  {} {}", style::dim("why:     "), darkmux_types::user_files::escape_text(&why));
    coder_phase::emit_step_result(
        flow::Level::Warn,
        &handles.session,
        &handles.real_phase_id,
        StepResultPayload {
            error: Some(why),
            total_tokens: Some(tokens_total),
            ..StepResultPayload::new(&verify.id, "mission.verify")
        },
    );
    coder_phase::print_unverified_banner(failed_verifiers);
    println!("  {} {}", style::dim("worktree:"), handles.workdir.display());
    println!("  {} {}", style::dim("branch:  "), style::accent(&handles.branch));
    println!(
        "\n{}",
        style::warn(&format!(
            "review the diff manually, ship the git work by hand (commit/push/PR), then \
             finalize:  darkmux mission finalize {mission_id}   (or tear it down: \
             darkmux mission abort {mission_id})"
        ))
    );
}

fn coder_phase_gate_outcome(
    mission_id: &str,
    handles: &CoderPhaseHandles,
    steps: &BTreeMap<String, crew::types::Step>,
    registry: &crew::step_kinds::StepKindRegistry,
) -> Result<i32> {
    let worktree_step_id = format!("{}-worktree-step", handles.real_phase_id);
    let coder_step_id = format!("{}-coder-step", handles.real_phase_id);
    let verify_step_id =
        resolve_gate_step_id(registry, steps, format!("{}-verify-step", handles.real_phase_id));

    // A naming contract: a missing id must name the step and the fix, never a bare map panic. Why: #1530.
    for (label, id) in [
        ("worktree", &worktree_step_id),
        ("coder", &coder_step_id),
        ("verify (the sign-off gate)", &verify_step_id),
    ] {
        if !steps.contains_key(id) {
            let declared: Vec<&str> = steps.keys().map(String::as_str).collect();
            bail!(
                "mission launch (`{mission_id}`): this coder-phase graph is missing its {label} \
                 step — the launcher reads it at the fixed step id `{id}`, and the interpreted \
                 graph has no such step (declared: {}). A coder-phase graph needs three steps \
                 named `<phase-id>-worktree-step`, `<phase-id>-coder-step` and \
                 `<phase-id>-verify-step`, carrying the kinds `mission.worktree`, `mission.coder` \
                 and `mission.verify`. Copy templates/builtin/mission-configs/coder-phase.json as \
                 a starting point, or rename the step to match.",
                declared.join(", ")
            );
        }
    }

    let phase_id = &handles.real_phase_id;
    let session_id = &handles.session;

    if steps[&worktree_step_id].status == NodeStatus::Error {
        bail!(
            "{}",
            steps[&worktree_step_id]
                .output
                .clone()
                .unwrap_or_else(|| "worktree step failed".to_string())
        );
    }

    if steps[&coder_step_id].status == NodeStatus::Error {
        return Ok(1);
    }
    if steps[&coder_step_id].status != NodeStatus::Complete {
        bail!("{}", never_reached("the coder"));
    }

    let coder_result = handles
        .coder_slot
        .lock()
        .expect("mission.coder result mutex poisoned")
        .take();
    let failed_verifiers = coder_result
        .as_ref()
        .map(|r| r.failed_verifiers.clone())
        .unwrap_or_default();
    let tokens_total = coder_result.map(|r| r.tokens_total).unwrap_or(0);

    if steps[&verify_step_id].status != NodeStatus::Complete {
        hold_without_a_review(mission_id, handles, &steps[&verify_step_id], tokens_total, &failed_verifiers);
        return Ok(3);
    }

    let review = match handles
        .verify_slot
        .lock()
        .expect("mission.verify result mutex poisoned")
        .take()
    {
        Some(Ok(review)) => review,
        _ => bail!("internal error: mission.verify step completed without a review result"),
    };

    // Stop at the gate: never commit, PR or merge here. Why: #1463.
    println!("\n{}", style::header("▶ gate — awaiting frontier/operator sign-off"));
    println!("  {} {}", style::dim("worktree:"), handles.workdir.display());
    println!("  {} {}", style::dim("branch:  "), style::accent(&handles.branch));
    coder_phase::print_unverified_banner(&failed_verifiers);

    if review.by_severity.block > 0 {
        println!(
            "\n{}",
            style::warn(&format!(
                "⚠ QA found {} blocker(s). Resolve them (dispatch a fix into the worktree, or \
                 edit directly) before shipping.",
                review.by_severity.block
            ))
        );
        println!(
            "  {}",
            style::dim(&format!(
                "re-run QA after fixing:  {}",
                review_rerun_command(&handles.workdir)
            ))
        );
        println!(
            "  {}",
            style::dim(&format!("or tear this mission down: darkmux mission abort {mission_id}"))
        );
        coder_phase::emit_step_result(
            flow::Level::Warn,
            session_id,
            phase_id,
            StepResultPayload {
                verdict: Some(review.verdict.to_string()),
                blockers: Some(review.by_severity.block as u64),
                flags: Some(review.by_severity.flag as u64),
                total_tokens: Some(tokens_total),
                ..StepResultPayload::new(&verify_step_id, "mission.verify")
            },
        );
        return Ok(2);
    }

    // An unreadable or unmeasured review is not clean: it holds the gate with exit 3. Why: #1113, #3740.
    if let Some(hold) = review_hold(&review) {
        print_review_hold(&hold, &handles.workdir, mission_id);
        coder_phase::emit_step_result(
            flow::Level::Warn,
            session_id,
            phase_id,
            StepResultPayload {
                verdict: Some(review.verdict.to_string()),
                blockers: Some(0),
                flags: Some(review.by_severity.flag as u64),
                total_tokens: Some(tokens_total),
                ..StepResultPayload::new(&verify_step_id, "mission.verify")
            },
        );
        return Ok(3);
    }

    println!(
        "\n{}",
        style::success(&format!(
            "✓ ready for sign-off. Ship the git work by hand (commit/push/PR), then:  \
             darkmux mission finalize {mission_id}"
        ))
    );
    println!(
        "{}",
        style::dim(
            "  record your adjudication (audit trail):  darkmux flow note \
             --execution <execution-id> \
             --text \"<verdict · what you overrode · why>\" --source adjudication \
             (the id of the role execution you adjudicated: an `execution_id` in \
             `darkmux flow tail --json`)"
        )
    );
    coder_phase::emit_step_result(
        flow::Level::Info,
        session_id,
        phase_id,
        StepResultPayload {
            verdict: Some(review.verdict.to_string()),
            blockers: Some(0),
            flags: Some(review.by_severity.flag as u64),
            nits: Some(review.by_severity.nit as u64),
            total_tokens: Some(tokens_total),
            ..StepResultPayload::new(&verify_step_id, "mission.verify")
        },
    );
    Ok(0)
}

#[cfg(test)]
fn load_mission_for_brief(mission_id: &str) -> Result<Mission> {
    let text = std::fs::read_to_string(crew::lifecycle::mission_path(mission_id))
        .with_context(|| format!("reading mission.json for `{mission_id}`"))?;
    serde_json::from_str(&text).context("parsing mission.json")
}

pub(crate) fn load_phase_for_brief(mission_id: &str, phase_id: &str) -> Result<Phase> {
    let text = std::fs::read_to_string(crew::lifecycle::phase_path(mission_id, phase_id))
        .with_context(|| format!("reading phase JSON for `{phase_id}`"))?;
    serde_json::from_str(&text).context("parsing phase JSON")
}

/// No phase bookkeeping: these callers write only terminal statuses, which must not start a phase. Why: #2310.
fn persist_step_for_phase(
    mission_id: &str,
    tasks_by_id: &BTreeMap<String, crew::types::Task>,
    step: &crew::types::Step,
) {
    let phase_id = tasks_by_id.get(&step.task_id).map(|t| t.phase_id.as_str()).unwrap_or_default();
    if let Err(e) = crew::lifecycle::save_step(mission_id, phase_id, step) {
        eprintln!(
            "{}",
            style::dim(&format!("mission launch: step persist warning (reconcile): {e:#}"))
        );
    }
}

pub(crate) fn lazy_start_phase_for_step(
    mission_id: &str,
    phase_id: &str,
    step_status: crew::types::NodeStatus,
    started: &mut std::collections::HashSet<String>,
) -> bool {
    use crew::types::NodeStatus;
    if step_status != NodeStatus::Running {
        return false;
    }
    if phase_id.is_empty() || !started.insert(phase_id.to_string()) {
        return false;
    }
    let status = load_phase_for_brief(mission_id, phase_id)
        .map(|p| p.status)
        .unwrap_or(PhaseStatus::Planned);
    // Never an `Abandoned` one: only `darkmux mission abort --phase` ends a phase before it starts. Why: #3743.
    if status == PhaseStatus::Planned {
        if let Err(e) = crew::lifecycle::phase_start(phase_id) {
            eprintln!(
                "{}",
                style::dim(&format!(
                    "mission launch: phase_start({phase_id}) failed: {e:#} — continuing; the \
                     whole-mission terminal (`mission finalize` / `mission abort`) reconciles \
                     phase state."
                ))
            );
        }
    }
    true
}

/// Reaching phase N closes the ones before it, judged from their own steps. Why: #1620.
/// A prior phase with a Running or Planned step is left for finalize. Why: #2310.
pub(crate) fn lazy_close_prior_phases(
    mission_id: &str,
    phase_order: &[String],
    newly_started: &str,
    closed: &mut std::collections::HashSet<String>,
) {
    use crew::types::NodeStatus;
    let Some(at) = phase_order.iter().position(|p| p == newly_started) else {
        return;
    };
    for prior in &phase_order[..at] {
        if !closed.insert(prior.clone()) {
            continue;
        }
        let status = load_phase_for_brief(mission_id, prior).map(|p| p.status);
        if !matches!(status, Ok(PhaseStatus::Running)) {
            continue;
        }
        let Ok(steps) = crew::lifecycle::load_steps_for_phase(mission_id, prior) else {
            closed.remove(prior);
            continue;
        };
        // No steps, a Running step or a Planned step gives no verdict: finalize closes the phase later. Why: #1620, #2310.
        if steps.is_empty()
            || steps
                .iter()
                .any(|s| matches!(s.status, NodeStatus::Running | NodeStatus::Planned))
        {
            closed.remove(prior);
            continue;
        }
        let refs: Vec<&crew::types::Step> = steps.iter().collect();
        let (outcome, _reason) = phase_finalization(&refs);
        // Explicit, never a wildcard: `Degraded` drives the same terminal `Complete` does. Why: #2406.
        let result = match outcome {
            crew::envelope::PhaseOutcomeKind::Complete | crew::envelope::PhaseOutcomeKind::Degraded => {
                crew::lifecycle::phase_complete(prior)
            }
            crew::envelope::PhaseOutcomeKind::Abandoned | crew::envelope::PhaseOutcomeKind::Unknown => {
                crew::lifecycle::phase_abandon(prior)
            }
        };
        if let Err(e) = result {
            closed.remove(prior);
            eprintln!(
                "{}",
                style::dim(&format!(
                    "mission launch: closing phase `{prior}` on advance failed: {e:#} — \
                     continuing; the whole-mission terminal reconciles phase state."
                ))
            );
        }
    }
}

/// Per phase, from its own task-collapsed statuses, never one run-level outcome. Why: #1406, #2406.
fn derive_phase_outcomes(
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &BTreeMap<String, crew::types::Step>,
) -> Vec<crew::envelope::PhaseOutcome> {
    use crew::envelope::PhaseOutcome;
    config
        .phases
        .iter()
        .filter_map(|p| {
            let real_id = &real_phase_ids[&p.id];
            let phase_step_ids: Vec<&str> = tasks
                .iter()
                .filter(|t| &t.phase_id == real_id)
                .flat_map(|t| t.step_ids.iter().map(String::as_str))
                .collect();
            if phase_step_ids.is_empty() {
                return p.tasks.iter().any(|t| t.grow.is_some()).then(|| grown_nothing_outcome(real_id));
            }
            let phase_steps: Vec<&crew::types::Step> =
                phase_step_ids.iter().filter_map(|sid| steps.get(*sid)).collect();
            let (outcome, reason) = phase_finalization(&phase_steps);
            Some(PhaseOutcome { phase_id: real_id.clone(), outcome, reason })
        })
        .collect()
}

/// A grow phase with no steps ended as `close_grown_nothing_phase` left it, if the run reached it. Why: #4039.
fn grown_nothing_outcome(phase_id: &str) -> crew::envelope::PhaseOutcome {
    use crew::envelope::PhaseOutcomeKind::{Abandoned, Complete};
    let (outcome, reason) = match crew::lifecycle::load_phase_by_id(phase_id).map(|p| p.status) {
        Ok(PhaseStatus::Complete) => (Complete, None),
        Ok(PhaseStatus::Abandoned) => (Abandoned, Some("no task was grown into it")),
        _ => (Abandoned, Some(NEVER_STARTED)),
    };
    crew::envelope::PhaseOutcome { phase_id: phase_id.to_string(), outcome, reason: reason.map(str::to_string) }
}

const NEVER_STARTED: &str = "phase never started (scheduler did not reach it)";

/// Must match `derive_task_status` on the display side. Why: #2406.
fn task_status_from_steps(step_statuses: &[NodeStatus]) -> NodeStatus {
    if step_statuses.contains(&NodeStatus::Error) {
        return NodeStatus::Error;
    }
    if step_statuses.contains(&NodeStatus::Running) {
        return NodeStatus::Running;
    }
    if !step_statuses.is_empty() && step_statuses.iter().all(|s| *s == NodeStatus::Complete) {
        return NodeStatus::Complete;
    }
    if step_statuses.contains(&NodeStatus::Abandoned) {
        return NodeStatus::Abandoned;
    }
    NodeStatus::Planned
}

/// Task grain, not step grain; `any_started` stays at step grain. Why: #2406.
fn phase_finalization(phase_steps: &[&crew::types::Step]) -> (crew::envelope::PhaseOutcomeKind, Option<String>) {
    use crew::envelope::PhaseOutcomeKind;
    let mut by_task: BTreeMap<&str, Vec<NodeStatus>> = BTreeMap::new();
    for s in phase_steps {
        by_task.entry(s.task_id.as_str()).or_default().push(s.status);
    }
    let task_statuses: Vec<NodeStatus> =
        by_task.values().map(|steps| task_status_from_steps(steps)).collect();
    let total = task_statuses.len();
    let completed = task_statuses.iter().filter(|s| **s == NodeStatus::Complete).count();
    let errored = task_statuses.iter().filter(|s| **s == NodeStatus::Error).count();
    let abandoned = task_statuses.iter().filter(|s| **s == NodeStatus::Abandoned).count();
    let non_terminal = task_statuses
        .iter()
        .filter(|s| matches!(s, NodeStatus::Running | NodeStatus::Planned))
        .count();
    let any_started = phase_steps.iter().any(|s| s.status != NodeStatus::Planned);
    let all_complete = total > 0 && completed == total;
    if all_complete {
        (PhaseOutcomeKind::Complete, None)
    } else if non_terminal == 0 && completed > 0 && (errored > 0 || abandoned > 0) {
        // The `non_terminal == 0` guard is load-bearing: `derive_phase_outcomes` does not check terminality. Why: #2406.
        (
            PhaseOutcomeKind::Degraded,
            Some(format!("{completed} of {total} task(s) completed, {errored} errored, {abandoned} abandoned")),
        )
    } else {
        (PhaseOutcomeKind::Abandoned, Some(abandoned_phase_reason(phase_steps, errored, any_started)))
    }
}

fn abandoned_phase_reason(phase_steps: &[&crew::types::Step], errored: usize, any_started: bool) -> String {
    if let Some(stop) = phase_steps.iter().find(|s| s.stopped_by_operator()).and_then(|s| s.stop_reason.as_deref()) {
        format!("stopped by the operator ({stop})")
    } else if errored > 0 {
        format!("{errored} task(s) errored")
    } else if !any_started {
        NEVER_STARTED.to_string()
    } else {
        "phase did not complete (steps left non-terminal)".to_string()
    }
}

/// One place for completed, errored and never-ran, so the happy and error paths agree. Why: #2310, #2374.
fn partition_step_outcomes(
    steps: &BTreeMap<String, crew::types::Step>,
) -> (Vec<&str>, Vec<&str>, Vec<&str>) {
    let (mut completed, mut errored, mut never_ran) = (Vec::new(), Vec::new(), Vec::new());
    for step in steps.values() {
        match step.status {
            NodeStatus::Complete => completed.push(step.id.as_str()),
            NodeStatus::Error => errored.push(step.id.as_str()),
            // A status this build does not know is not a completion. Why: #3035.
            NodeStatus::Planned | NodeStatus::Running | NodeStatus::Abandoned | NodeStatus::Unknown => {
                never_ran.push(step.id.as_str())
            }
        }
    }
    (completed, errored, never_ran)
}

fn launch_outcome_warning(errored: usize, never_ran: usize, total: usize) -> Option<String> {
    match (errored, never_ran) {
        (0, 0) => None,
        (0, n) => Some(format!("{n} of {total} step(s) never ran (abandoned) during launch execution")),
        (e, 0) => Some(format!("{e} of {total} step(s) errored during launch execution")),
        (e, n) => Some(format!(
            "{e} of {total} step(s) errored and {n} never ran (abandoned) during launch execution"
        )),
    }
}

fn stopped_steps(steps: &BTreeMap<String, crew::types::Step>) -> Vec<&crew::types::Step> {
    steps.values().filter(|s| s.stopped_by_operator()).collect()
}

fn stopped_warning(stopped: &[&crew::types::Step], total: usize) -> Option<String> {
    let reason = stopped.first()?.stop_reason.as_deref().unwrap_or("interrupted");
    Some(format!("{} of {total} step(s) stopped by the operator ({reason})", stopped.len()))
}

fn collect_degraded(
    result: &Result<crew::scheduler::SchedulerReport>,
    into: &mut Vec<crew::scheduler::DegradedStep>,
) {
    if let Ok(report) = result {
        into.extend(report.degraded.iter().cloned());
    }
}

fn build_envelope(
    mission_id: &str,
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &BTreeMap<String, crew::types::Step>,
    degraded: &[crew::scheduler::DegradedStep],
    growth: crew::envelope::GrowthTally,
) -> crew::envelope::MissionEnvelope {
    use crew::envelope::{MissionEnvelope, MissionOutcomeStatus};

    let (completed, errored, never_ran) = partition_step_outcomes(steps);

    let tally = run_tally(config, real_phase_ids, tasks, steps, RunLoss { degraded: degraded.len(), growth, stop: None });
    let status = MissionOutcomeStatus::decide(&tally);

    let reason = if let Some(bound) = wall_clock_bound_reason(status, &tally) {
        Some(bound)
    } else if errored.is_empty() {
        error_without_a_failed_step(status, &tally)
    } else {
        Some(
            errored
                .iter()
                .map(|id| {
                    let out = steps[*id].output.clone().unwrap_or_default();
                    format!("{id}: {out}")
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
    };

    let mut envelope = MissionEnvelope::new(mission_id, status, &[]);
    envelope.phases = derive_phase_outcomes(config, real_phase_ids, tasks, steps);
    envelope.reason = reason;
    let stopped = stopped_steps(steps);
    envelope.warnings.extend(launch_outcome_warning(errored.len(), never_ran.len() - stopped.len(), steps.len()));
    envelope.warnings.extend(stopped_warning(&stopped, steps.len()));
    envelope.warnings.extend(degraded.iter().map(|d| format!("step `{}` completed degraded: {}", d.step_id, d.reason)));
    envelope.payload = serde_json::json!({
        "completed_steps": completed,
        "errored_steps": errored,
        "abandoned_steps": never_ran,
    });
    envelope
}

/// Why: #4039.
fn error_without_a_failed_step(status: crew::envelope::MissionOutcomeStatus, tally: &crew::envelope::RunTally) -> Option<String> {
    let why = if tally.delivery_failed {
        "the task that makes the run's result did not complete"
    } else {
        "nothing was planned: no task that plans the work completed"
    };
    (status == crew::envelope::MissionOutcomeStatus::Error).then(|| why.to_string())
}

#[derive(Clone, Copy, Default)]
struct RunLoss {
    degraded: usize,
    growth: crew::envelope::GrowthTally,
    stop: Option<&'static str>,
}

/// Shared by `build_envelope` and the error-path reconcile, so the two cannot drift. Why: #3039.
fn run_tally(
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &BTreeMap<String, crew::types::Step>,
    loss: RunLoss,
) -> crew::envelope::RunTally {
    let (completed, errored, never_ran) = partition_step_outcomes(steps);
    let wall_clock_bound = crate::launch_guard::wall_clock_exceeded();
    let interrupted = if wall_clock_bound {
        errored
            .iter()
            .filter(|id| {
                steps[**id].output.as_deref().is_some_and(|o| o.contains(darkmux_types::interrupt::STOPPED_AT_THE_BOUND))
            })
            .count()
    } else {
        0
    };
    crew::envelope::RunTally {
        completed: completed.len(),
        errored: errored.len(),
        never_ran: never_ran.len(),
        degraded: loss.degraded,
        growth: loss.growth,
        delivery_failed: delivery_failed(config, real_phase_ids, tasks, steps),
        wall_clock_bound,
        interrupted,
    }
}

/// An input to `decide`, never a post-hoc override; it says only that the bound was reached. Why: #2678.
fn wall_clock_bound_reason(
    status: crew::envelope::MissionOutcomeStatus,
    tally: &crew::envelope::RunTally,
) -> Option<String> {
    if status != crew::envelope::MissionOutcomeStatus::Degraded || !tally.bound_explains_every_error() {
        return None;
    }
    let bound_seconds = darkmux_types::config_access::mission_wall_clock_timeout_seconds();
    Some(format!("mission wall-clock bound of {bound_seconds}s reached before the run finished; steps still in flight were interrupted"))
}

/// A scheduler `Err` mid-run reaches an honest terminal state, each phase judged by its own steps. Why: #1406.
/// The caller hands an explicit `Error`: a mission-level `Err` has no step tally. Why: #1877.
fn reconcile_and_finalize_on_error(
    mission_id: &str,
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &mut BTreeMap<String, crew::types::Step>,
    err: &anyhow::Error,
) {
    reconcile_and_finalize_on_error_with_loss(mission_id, config, real_phase_ids, tasks, steps, err, RunLoss::default());
}

fn reconcile_and_finalize_on_error_with_loss(
    mission_id: &str,
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &mut BTreeMap<String, crew::types::Step>,
    err: &anyhow::Error,
    loss: RunLoss,
) {
    finalize_reconciled_mission(
        mission_id,
        config,
        real_phase_ids,
        tasks,
        steps,
        ReconcileVerdict {
            status: crew::envelope::MissionOutcomeStatus::Error,
            reason: format!("mission launch errored mid-run: {err:#}"),
            loss,
        },
    );
}

/// The abort writer's tasks and steps were captured empty, so this reloads the real state from disk. Why: #2678.
fn reconcile_and_finalize_on_abort(
    mission_id: &str,
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    status: crew::envelope::MissionOutcomeStatus,
    reason: String,
) {
    let mut tasks: Vec<crew::types::Task> = Vec::new();
    let mut steps: BTreeMap<String, crew::types::Step> = BTreeMap::new();
    for real_phase_id in real_phase_ids.values() {
        match crew::lifecycle::load_tasks_for_phase(mission_id, real_phase_id) {
            Ok(loaded) => tasks.extend(loaded),
            Err(e) => {
                eprintln!("{}", style::dim(&format!("mission launch: abort-render task load warning: {e:#}")))
            }
        }
        match crew::lifecycle::load_steps_for_phase(mission_id, real_phase_id) {
            Ok(loaded) => {
                for step in loaded {
                    steps.insert(step.id.clone(), step);
                }
            }
            Err(e) => {
                eprintln!("{}", style::dim(&format!("mission launch: abort-render step load warning: {e:#}")))
            }
        }
    }
    finalize_reconciled_mission(
        mission_id,
        config,
        real_phase_ids,
        &tasks,
        &mut steps,
        ReconcileVerdict { status, reason, loss: RunLoss::default() },
    );
}

fn reconciled_step_output() -> String {
    if crate::launch_guard::wall_clock_exceeded() {
        format!("{} before completion", darkmux_types::interrupt::STOPPED_AT_THE_BOUND)
    } else {
        "interrupted by a mission-level error before completion".to_string()
    }
}

struct ReconcileVerdict {
    status: crew::envelope::MissionOutcomeStatus,
    reason: String,
    loss: RunLoss,
}

fn finalize_reconciled_mission(
    mission_id: &str,
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &[crew::types::Task],
    steps: &mut BTreeMap<String, crew::types::Step>,
    verdict: ReconcileVerdict,
) {
    use crew::envelope::MissionEnvelope;
    let ReconcileVerdict { status, reason, loss } = verdict;

    let phase_of_step: BTreeMap<&str, &str> = tasks
        .iter()
        .flat_map(|t| t.step_ids.iter().map(move |sid| (sid.as_str(), t.phase_id.as_str())))
        .collect();

    let mut reconciled = 0usize;
    for step in steps.values_mut() {
        if step.status == NodeStatus::Running {
            step.end_unfinished();
            if step.output.is_none() {
                step.output = Some(reconciled_step_output());
            }
            reconciled += 1;
            if let Some(phase_id) = phase_of_step.get(step.id.as_str()) {
                if let Err(e) = crew::lifecycle::save_step(mission_id, phase_id, step) {
                    eprintln!(
                        "{}",
                        style::dim(&format!("mission launch: reconcile step persist warning: {e:#}"))
                    );
                }
            }
        }
    }

    // A bound-interrupted run is decided by the same `decide` over the same tally as the happy path. Why: #2678.
    let (completed, errored, never_ran) = partition_step_outcomes(steps);
    let tally = run_tally(config, real_phase_ids, tasks, steps, loss);
    let status =
        if tally.wall_clock_bound { crew::envelope::MissionOutcomeStatus::decide(&tally) } else { status };
    let mut envelope = MissionEnvelope::new(mission_id, status, &[]);
    envelope.phases = derive_phase_outcomes(config, real_phase_ids, tasks, steps);
    envelope.reason = Some(wall_clock_bound_reason(status, &tally).unwrap_or(reason));
    envelope.stop_reason = loss.stop.map(str::to_string);
    if reconciled > 0 {
        let ended = if darkmux_types::interrupt::stop_reason().is_some() { "abandoned (the operator stopped the run)" } else { "error" };
        envelope.warnings = vec![format!("{reconciled} running step(s) reconciled to {ended} on the failure path")];
    }
    // The same buckets and warning as the happy path. Why: #2374, #2379.
    let stopped = stopped_steps(steps);
    envelope.warnings.extend(launch_outcome_warning(errored.len(), never_ran.len() - stopped.len(), steps.len()));
    envelope.warnings.extend(stopped_warning(&stopped, steps.len()));
    envelope.payload = serde_json::json!({
        "completed_steps": completed,
        "errored_steps": errored,
        "abandoned_steps": never_ran,
    });
    crew::envelope::finalize_mission(&envelope);
    // Those the close cannot reach: their phase had already ended when they were saved. Why: #3158.
    crew::lifecycle::reconcile_terminal_steps(mission_id);
}

fn print_run_summary(
    mission_id: &str,
    steps: &BTreeMap<String, crew::types::Step>,
    status: crew::envelope::MissionOutcomeStatus,
    degraded: usize,
) {
    println!("\n{}", style::header(&run_summary_line(mission_id, steps, status, degraded)));
    println!("  {}", style::dim(&format!("darkmux mission status   (or) darkmux mission debrief {mission_id}")));
}

/// Reads the run's one decided status, so zero errors never stands alone over unfinished work. Why: #3039.
fn run_summary_line(
    mission_id: &str,
    steps: &BTreeMap<String, crew::types::Step>,
    status: crew::envelope::MissionOutcomeStatus,
    degraded: usize,
) -> String {
    let (completed, errored, never_ran) = partition_step_outcomes(steps);
    let partial = if degraded > 0 { format!(" ({degraded} degraded)") } else { String::new() };
    format!(
        "▶ mission `{mission_id}` finished {}: {} step(s) complete{partial}, {} errored, {} never ran",
        status.word(),
        completed.len(),
        errored.len(),
        never_ran.len()
    )
}

#[cfg(test)]
/// Every call is a fresh mint; an id already on disk bails rather than reopen a stranger's record. Why: #1503.
pub(crate) fn ensure_mission_and_phases_with_provenance(
    mission_id: &str,
    config: &MissionConfig,
    description: Option<&str>,
    spec: Option<MissionSpec>,
) -> Result<BTreeMap<String, String>> {
    ensure_mission_and_phases_with_provenance_and_start_payload(mission_id, config, description, None, spec, None)
}

/// An unloadable registry is reported as a warning: the gate checked nothing. Why: #2902.
fn loaded_registry_for_staffing(
    collected: &BTreeMap<String, serde_json::Value>,
) -> (darkmux_types::ProfileRegistry, Option<String>) {
    match darkmux_profiles::profiles::load_registry(collected.get("profiles").and_then(|v| v.as_str())) {
        Ok(loaded) => (loaded.registry, None),
        Err(e) => (
            darkmux_types::ProfileRegistry::default(),
            Some(format!(
                "mission launch: the utility-model staffing check did not run: the profile \
                 registry did not load ({e:#}). Each dispatch will stop on the same error."
            )),
        ),
    }
}

/// The same predicate the selection paths use; a binding to a missing profile is the scheduler's to report. Why: #2914.
fn refuse_utility_staffed_tasks(
    tasks: &[crew::types::Task],
    steps: &BTreeMap<String, Step>,
    registry: &darkmux_types::ProfileRegistry,
    mapped: &dyn Fn(&str) -> Option<String>,
) -> Result<()> {
    use darkmux_profiles::profiles::{resolve_role_profile_with, RoleBinding};
    let Some(utility) = registry.utility_model_id() else {
        return Ok(());
    };
    for task in tasks {
        let step_staffing = task.step_ids.iter().filter_map(|id| steps.get(id)).find_map(|step| {
            let (role, profile) = crew::step_config::dispatch_staffing(&step.kind, &step.config);
            role.map(|role| (role, profile))
        });
        let (role, profile_name) = match (task.role_id.as_deref(), step_staffing) {
            (Some(role), _) => (Some(role.to_string()), task.profile_name.clone()),
            (None, Some((role, profile))) => (Some(role), profile),
            (None, None) => (None, None),
        };
        if let Some(role) = role.as_deref() {
            let binding = match (profile_name.as_deref(), mapped(role)) {
                (Some(p), _) => RoleBinding::Overridden(p.to_string()),
                (None, Some(p)) => RoleBinding::Mapped(p),
                (None, None) => RoleBinding::Unmapped,
            };
            if let Ok(resolved) = resolve_role_profile_with(role, &binding, registry) {
                let profile = resolved.profile;
                if !profile.models.is_empty() && crew::select::work_models(profile, Some(utility)).is_empty() {
                    bail!(
                        "mission launch: task `{}` (role `{role}`) is staffed on profile `{}`, and {} \
                         The minted mission is closed as errored.",
                        task.id,
                        resolved.profile_name,
                        crew::select::utility_only_error(utility),
                    );
                }
            }
        }
        for step_id in &task.step_ids {
            let Some(step) = steps.get(step_id) else { continue };
            // A hosted step's `config.model` is a deployment name, never the local utility instance. Why: #2914.
            let Some(call) = crew::step_config::model_call(&step.kind, &step.config) else { continue };
            if !matches!(
                crew::target::step_unmanaged_endpoint(call.endpoint.as_ref(), call.config_path.as_deref()),
                Ok(None)
            ) {
                continue;
            }
            let named = [call.model_key.as_deref(), Some(call.model.as_str())]
                .into_iter()
                .flatten()
                .find(|m| crew::select::names_utility_model(m, utility));
            if let Some(model) = named {
                bail!(
                    "mission launch: step `{}` of task `{}` names `{model}`, the machine's utility \
                     model (`internal.utility`), and a task never runs on the utility model. Name a \
                     work model in the step's config. The minted mission is closed as errored. (#2914)",
                    step.id,
                    task.id,
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #4039.
    #[test]
    fn a_producer_the_operator_stopped_did_not_fail() {
        let read = |status: NodeStatus, by: Option<&str>, read_as: NodeStatus| {
            let step = serde_json::json!({ "id": "p", "task_id": "t", "kind": "procedural.shell", "status": status.as_str(), "stop_reason": by });
            let producer = ProducerError::of(&serde_json::from_value(step).unwrap(), read_as);
            (producer.reason(), producer.status)
        };
        use NodeStatus::{Abandoned, Complete, Error};
        let stop = Some(crew::step_stop::PHASE_ABORT);
        assert_eq!(read(Complete, None, Abandoned), (GrowReason::ProducerAborted, Complete));
        assert_eq!(read(Abandoned, stop, Abandoned), (GrowReason::ProducerAborted, Abandoned));
        assert_eq!(read(Abandoned, None, Abandoned), (GrowReason::ProducerErrored, Abandoned));
        assert_eq!(read(Error, None, Error), (GrowReason::ProducerErrored, Error));
    }
    use std::env;
    use std::io::Write as _;
    use tempfile::{NamedTempFile, TempDir};

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn fail_if_interrupted_turns_an_ok_pass_into_an_error_only_after_a_signal() {
        // Raises the process-wide interrupt flag. Why: #3100.
        darkmux_types::run_in_own_process!();
        let _guard = LaunchTestGuard::new();
        darkmux_types::interrupt::reset_for_test();
        assert!(fail_if_interrupted("m-none", Ok(crew::scheduler::SchedulerReport::default())).is_ok());
        darkmux_types::interrupt::raise_for_test();
        let err = fail_if_interrupted("m-none", Ok(crew::scheduler::SchedulerReport::default())).unwrap_err();
        assert!(err.to_string().contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{err:#}");
        let own = fail_if_interrupted("m-none", Err(anyhow!("its own failure"))).unwrap_err();
        assert_eq!(own.to_string(), "its own failure");
        darkmux_types::interrupt::reset_for_test();
    }


    /// Why: #3158, #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_no_watcher_saw_still_stops_the_pass_and_decides_how_the_run_exits() {
        // Raises the process-wide interrupt flag. Why: #3100.
        darkmux_types::run_in_own_process!();
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "aborted-unseen";
        ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        crew::lifecycle::mission_abort_begin(mission_id).unwrap().finish();
        let stop = || {
            let named = darkmux_types::interrupt::stop_reason();
            darkmux_types::interrupt::reset_for_test();
            named
        };
        darkmux_types::interrupt::reset_for_test();
        let err = fail_if_interrupted(mission_id, Ok(crew::scheduler::SchedulerReport::default())).unwrap_err().to_string();
        assert!(err.contains("`darkmux mission abort`"), "{err}");
        assert_eq!(stop(), Some("darkmux mission abort"));

        let clean = crew::envelope::MissionEnvelope::new(mission_id, crew::envelope::MissionOutcomeStatus::Clean, &[]);
        assert_eq!(finalize_run(&clean, None), crew::envelope::MissionOutcomeStatus::Error);
        assert_eq!(stop(), Some("darkmux mission abort"), "so the launch exits 130");
    }

    #[test]
    fn a_task_is_listed_on_its_phase_once_however_often_it_is_added() {
        let mut listed = vec!["a".to_string()];
        list_each_once(&mut listed, &["b".to_string(), "a".to_string(), "b".to_string()]);
        assert_eq!(listed, ["a", "b"]);
    }

    /// The abort ended the phases before the launch had saved their steps. Why: #3158.
    #[test]
    #[serial_test::serial]
    fn a_launch_that_ends_in_error_leaves_no_step_open_under_a_phase_that_had_already_ended() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "aborted-as-written";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let _ = crew::lifecycle::mission_abort_begin(mission_id).unwrap().finish();
        let task = task_with_step(&real_phase_ids["p1"], "s1");
        let mut steps = BTreeMap::from([("s1".to_string(), scripted_step("s1", NodeStatus::Planned))]);
        crew::lifecycle::save_step(mission_id, &task.phase_id, &steps["s1"]).unwrap();
        reconcile_and_finalize_on_error(mission_id, &config, &real_phase_ids, std::slice::from_ref(&task), &mut steps, &anyhow!("stopped"));
        let ended = crew::lifecycle::load_step(mission_id, &task.phase_id, "s1").unwrap();
        assert_eq!((ended.status, ended.stop_reason.as_deref()), (NodeStatus::Abandoned, Some("darkmux mission abort")));
    }

    fn staffed_task(id: &str, role_id: Option<&str>, profile_name: Option<&str>, step_ids: &[&str]) -> crew::types::Task {
        crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: id.into(),
            phase_id: "m-1-p".into(),
            description: String::new(),
            display_name: None,
            step_ids: step_ids.iter().map(|s| s.to_string()).collect(),
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: role_id.map(str::to_string),
            profile_name: profile_name.map(str::to_string),
            workdir: None,
            image: None,
        }
    }

    fn configured_step(id: &str, task_id: &str, kind: &str, config: serde_json::Value) -> Step {
        Step {
            id: id.into(),
            task_id: task_id.into(),
            kind: kind.into(),
            gate: None,
            status: crew::types::NodeStatus::Planned,
            config,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    fn utility_gate_registry() -> darkmux_types::ProfileRegistry {
        serde_json::from_value(serde_json::json!({
            "default_profile": "work",
            "internal": { "utility": { "id": "util-4b", "n_ctx": 120000 } },
            "profiles": {
                "work": { "models": [{ "id": "worker-35b", "n_ctx": 65536 }] },
                "leftover": { "models": [{ "id": "util-4b", "n_ctx": 16000 }, { "id": "worker-35b", "n_ctx": 65536 }] },
                "radio": { "models": [{ "id": "darkmux:util-4b", "n_ctx": 16000 }] }
            }
        }))
        .unwrap()
    }

    const UTIL_PROBE_CONFIG: &str = r#"{
        "id": "util-probe",
        "name": "Utility Probe",
        "schema_version": "2.3",
        "inputs": [{ "name": "profiles", "required": false }],
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{
                    "id": "s1",
                    "kind": "dispatch.single_shot",
                    "config": { "model": "darkmux:stub-util", "model_key": "stub-util", "system": "s", "user": "u" }
                }]
            }]
        }]
    }"#;

    /// Why: #2914.
    #[test]
    #[serial_test::serial]
    fn launch_refusal_on_the_utility_model_closes_the_minted_mission() {
        let guard = LaunchTestGuard::new();
        guard.write_config("util-probe", UTIL_PROBE_CONFIG);
        let registry_dir = TempDir::new().unwrap();
        let pf = registry_dir.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"work":{"models":[{"id":"stub-worker","n_ctx":8000}]}},"default_profile":"work","internal":{"utility":{"id":"stub-util","n_ctx":8000}}}"#,
        )
        .unwrap();

        let err = launch("util-probe", None, &[format!("profiles={}", pf.display())], None)
            .expect_err("a step naming the utility model must be refused");
        assert!(err.to_string().contains("stub-util"), "{err}");
        assert!(!err.to_string().contains("Nothing was minted"), "the mint already happened; do not claim otherwise: {err}");

        let ids = all_mission_ids();
        assert_eq!(ids.len(), 1, "the mint happened before the gate: {ids:?}");
        assert_eq!(
            mission_status_on_disk(&ids[0]),
            MissionStatus::Finalized,
            "a refused launch closes the minted mission; it must never stay Active with no terminal"
        );
        drop(guard);
    }

    fn run_bookends_written() -> Vec<(String, Option<String>)> {
        read_all_flow_records()
            .iter()
            .filter(|r| is_run_bookend(r))
            .map(|r| {
                let action = r["action"].as_str().unwrap_or_default().to_string();
                let text = r["payload"]["error"].as_str().map(str::to_string);
                (action, text)
            })
            .collect()
    }

    /// Why: #3087.
    #[test]
    #[serial_test::serial]
    fn launch_refusal_on_the_utility_model_closes_the_run_with_the_real_error() {
        let guard = LaunchTestGuard::new();
        guard.write_config("util-probe", UTIL_PROBE_CONFIG);
        let registry_dir = TempDir::new().unwrap();
        let pf = registry_dir.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"work":{"models":[{"id":"stub-worker","n_ctx":8000}]}},"default_profile":"work","internal":{"utility":{"id":"stub-util","n_ctx":8000}}}"#,
        )
        .unwrap();
        let err = launch("util-probe", None, &[format!("profiles={}", pf.display())], None).unwrap_err();

        let written = run_bookends_written();
        let actions: Vec<&str> = written.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(actions, ["run.start", "run.error"], "{written:?}");
        let text = written[1].1.clone().unwrap_or_default();
        assert!(text.contains("stub-util"), "run.error must carry the refusal text, got {text:?}");
        assert!(text.contains(&err.to_string()), "run.error text is the launch's own error: {text:?} vs {err}");
        assert!(!text.contains("terminated before completion"), "not the Drop backstop's text: {text:?}");
        drop(guard);
    }

    /// Why: #3087.
    #[test]
    #[serial_test::serial]
    fn freeform_launch_writes_a_run_pair_and_leaves_the_mission_active() {
        let guard = LaunchTestGuard::new();
        guard.write_config("freeform-test-mission", FREEFORM_CONFIG);
        assert_eq!(launch("freeform-test-mission", None, &[], None).unwrap(), 0);
        let written = run_bookends_written();
        let actions: Vec<&str> = written.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(actions, ["run.start", "run.complete"], "{written:?}");
        assert_eq!(mission_status_on_disk(&single_mission_id()), MissionStatus::Active);
        drop(guard);
    }

    /// Why: #2914.
    #[test]
    fn launch_refuses_a_task_staffed_on_the_utility_model() {
        let registry = utility_gate_registry();
        let no_binding = |_: &str| None;
        let radio_binding = |role: &str| (role == "coder").then(|| "radio".to_string());
        let steps: BTreeMap<String, Step> = BTreeMap::new();

        let ok = [staffed_task("t-ok", Some("coder"), Some("leftover"), &[])];
        refuse_utility_staffed_tasks(&ok, &steps, &registry, &no_binding).expect("a work model is available");

        let own = [staffed_task("t-own", Some("coder"), Some("radio"), &[])];
        let err = refuse_utility_staffed_tasks(&own, &steps, &registry, &no_binding).unwrap_err().to_string();
        assert!(err.contains("t-own") && err.contains("radio") && err.contains("util-4b"), "{err}");
        assert!(err.contains("internal.utility"), "names the fix: {err}");

        let bound = [staffed_task("t-bound", Some("coder"), None, &[])];
        let err = refuse_utility_staffed_tasks(&bound, &steps, &registry, &radio_binding).unwrap_err().to_string();
        assert!(err.contains("t-bound"), "{err}");
        let explicit = [staffed_task("t-explicit", Some("coder"), Some("work"), &[])];
        refuse_utility_staffed_tasks(&explicit, &steps, &registry, &radio_binding).unwrap();

        let named = [staffed_task("t-named", None, None, &["s-named"])];
        let steps: BTreeMap<String, Step> = [(
            "s-named".to_string(),
            configured_step(
                "s-named",
                "t-named",
                "dispatch.single_shot",
                serde_json::json!({ "model": "darkmux:util-4b", "model_key": "util-4b", "system": "s", "user": "u" }),
            ),
        )]
        .into();
        let err = refuse_utility_staffed_tasks(&named, &steps, &registry, &no_binding).unwrap_err().to_string();
        assert!(err.contains("s-named") && err.contains("util-4b"), "{err}");

        let step_staffed = [staffed_task("t-step", None, None, &["s-step"])];
        let steps: BTreeMap<String, Step> = [(
            "s-step".to_string(),
            configured_step("s-step", "t-step", "dispatch.internal", serde_json::json!({ "role_id": "coder", "profile_name": "radio", "message": "hi" })),
        )]
        .into();
        let err = refuse_utility_staffed_tasks(&step_staffed, &steps, &registry, &no_binding).unwrap_err().to_string();
        assert!(err.contains("t-step") && err.contains("radio"), "{err}");

        let hosted = [staffed_task("t-hosted", None, None, &["s-hosted"])];
        let steps: BTreeMap<String, Step> = [(
            "s-hosted".to_string(),
            configured_step(
                "s-hosted",
                "t-hosted",
                "dispatch.single_shot",
                serde_json::json!({ "model": "util-4b", "endpoint": { "url": "https://provider.example/v1" }, "system": "s", "user": "u" }),
            ),
        )]
        .into();
        refuse_utility_staffed_tasks(&hosted, &steps, &registry, &no_binding).expect("a hosted deployment is never the utility instance");

        let mut unbound = utility_gate_registry();
        unbound.internal = None;
        refuse_utility_staffed_tasks(&own, &steps, &unbound, &no_binding).unwrap();
    }

    /// Why: #2902.
    #[test]
    fn an_unloadable_registry_is_reported_by_the_staffing_gate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bad = tmp.path().join("profiles.json");
        std::fs::write(&bad, "{ not json").unwrap();
        let mut collected = BTreeMap::new();
        collected.insert("profiles".to_string(), serde_json::json!(bad.to_str().unwrap()));
        let (registry, warning) = loaded_registry_for_staffing(&collected);
        assert!(registry.profiles.is_empty());
        let warning = warning.expect("an unloadable registry must be reported");
        assert!(warning.contains("did not run") && warning.contains("profiles.json"), "{warning}");
        let good = tmp.path().join("good.json");
        std::fs::write(&good, r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1}]}}}"#).unwrap();
        collected.insert("profiles".to_string(), serde_json::json!(good.to_str().unwrap()));
        assert!(loaded_registry_for_staffing(&collected).1.is_none());
    }

    /// Why: #2302.
    #[test]
    fn a_last_step_whose_output_is_prose_promotes_no_close_payload() {
        let cfg: mission_config::MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "m", "name": "M", "schema_version": "3.2", "inputs": [],
            "phases": [{"id": "p", "tasks": [{"id": "t", "steps": [
                {"id": "s", "kind": "dispatch.internal", "config": {}}
            ]}]}]
        }))
        .unwrap();
        let real_phase_ids: BTreeMap<String, String> = [("p".to_string(), "m-1-p".to_string())].into();
        let task = crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "m-1-t".into(),
            phase_id: "m-1-p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["m-1-s".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let mk = |status: crew::types::NodeStatus, output: &str| {
            let step = Step {
                id: "m-1-s".into(),
                task_id: "m-1-t".into(),
                kind: "dispatch.internal".into(),
                gate: None,
                status,
                config: serde_json::json!({}),
                started_ts: None,
                completed_ts: None,
                output: Some(output.to_string()),
                stop_reason: None,
            };
            let steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into();
            run_summary_payload(&cfg, &real_phase_ids, std::slice::from_ref(&task), &steps)
                .expect("no outcome_from set on this fixture — never errors")
        };

        assert!(
            mk(crew::types::NodeStatus::Complete, "I made the change and recorded it as a mod.").is_none(),
            "a coder's final text is not a JSON object, so nothing is promoted"
        );
        assert!(
            mk(crew::types::NodeStatus::Error, "step `m-1-s`: no finding sess-a/1 in the store").is_none(),
            "and an errored last step promotes nothing either"
        );
        assert_eq!(
            mk(crew::types::NodeStatus::Complete, r#"{"findings":2}"#),
            Some(serde_json::json!({"findings": 2})),
            "a JSON-object output still promotes — the rule is the shape, not the kind"
        );
    }

    /// `outcome_from` names the first task, where the positional rule picks the last. Why: #2310.
    fn two_task_fixture(outcome_from: Option<&str>) -> (mission_config::MissionConfig, BTreeMap<String, String>, Vec<crew::types::Task>, BTreeMap<String, Step>) {
        let mut cfg_json = serde_json::json!({
            "id": "m", "name": "M", "schema_version": "3.3", "inputs": [],
            "phases": [{"id": "p", "tasks": [
                {"id": "first-task", "steps": [{"id": "first-step", "kind": "dispatch.internal", "config": {}}]},
                {"id": "second-task", "steps": [{"id": "second-step", "kind": "dispatch.internal", "config": {}}]}
            ]}]
        });
        if let Some(id) = outcome_from {
            cfg_json["outcome_from"] = serde_json::json!(id);
        }
        let cfg: mission_config::MissionConfig = serde_json::from_value(cfg_json).unwrap();
        let real_phase_ids: BTreeMap<String, String> = [("p".to_string(), "m-1-p".to_string())].into();
        let mk_task = |id: &str, step_id: &str| crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: id.into(),
            phase_id: "m-1-p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec![step_id.into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        // Neither id starts with the `p-` doc phase prefix, so both pass through verbatim.
        let tasks = vec![mk_task("first-task", "first-step"), mk_task("second-task", "second-step")];
        let mk_step = |id: &str, task_id: &str, body: &str| Step {
            id: id.into(),
            task_id: task_id.into(),
            kind: "dispatch.internal".into(),
            gate: None,
            status: crew::types::NodeStatus::Complete,
            config: serde_json::json!({}),
            started_ts: None,
            completed_ts: None,
            output: Some(body.to_string()),
            stop_reason: None,
        };
        let steps: BTreeMap<String, Step> = [
            ("first-step".to_string(), mk_step("first-step", "first-task", r#"{"from":"first"}"#)),
            ("second-step".to_string(), mk_step("second-step", "second-task", r#"{"from":"second"}"#)),
        ]
        .into();
        (cfg, real_phase_ids, tasks, steps)
    }

    #[test]
    fn outcome_from_naming_the_first_task_overrides_the_positional_last_task_rule() {
        let (cfg, real_phase_ids, tasks, steps) = two_task_fixture(Some("first-task"));
        let payload = run_summary_payload(&cfg, &real_phase_ids, &tasks, &steps).unwrap();
        assert_eq!(
            payload,
            Some(serde_json::json!({"from": "first"})),
            "outcome_from names the FIRST task; the positional default would have picked \
             \"second\" (the last task in the phase) — this pins that outcome_from actually wins"
        );
    }

    /// Why: #3742.
    #[test]
    fn only_a_complete_outcome_from_task_is_a_delivery() {
        use crew::envelope::MissionOutcomeStatus;
        for (left, want) in [
            (NodeStatus::Complete, MissionOutcomeStatus::Clean),
            (NodeStatus::Planned, MissionOutcomeStatus::Error),
            (NodeStatus::Running, MissionOutcomeStatus::Error),
            (NodeStatus::Unknown, MissionOutcomeStatus::Error),
            (NodeStatus::Abandoned, MissionOutcomeStatus::Error),
        ] {
            let (config, real, tasks, mut steps) = two_task_fixture(Some("first-task"));
            steps.get_mut("first-step").unwrap().status = left;
            let env = build_envelope("m-1", &config, &real, &tasks, &steps, &[], Default::default());
            assert_eq!(env.status, want, "{left:?}");
        }
        let (config, real, tasks, mut steps) = two_task_fixture(Some("first-task"));
        steps.get_mut("second-step").unwrap().status = NodeStatus::Planned;
        let env = build_envelope("m-1", &config, &real, &tasks, &steps, &[], Default::default());
        assert_eq!(env.status, MissionOutcomeStatus::Degraded, "another task left behind does not fail the delivery");
    }

    #[test]
    fn outcome_from_naming_an_unknown_task_id_is_a_loud_error() {
        let (cfg, real_phase_ids, tasks, steps) = two_task_fixture(Some("no-such-task"));
        let err = run_summary_payload(&cfg, &real_phase_ids, &tasks, &steps)
            .expect_err("an outcome_from naming a task this config never declares must error, not silently promote nothing");
        let msg = format!("{err:#}");
        assert!(msg.contains("no-such-task"), "{msg}");
        assert!(msg.contains("outcome_from"), "{msg}");
    }

    /// Why: #2345.
    #[test]
    fn outcome_from_naming_a_task_absent_from_the_minted_tasks_is_a_loud_error() {
        let cfg_json = serde_json::json!({
            "id": "m", "name": "M", "schema_version": "3.3", "inputs": [],
            "outcome_from": "disabled-task",
            "phases": [{"id": "p", "tasks": [
                {"id": "disabled-task", "enabled": false, "steps": [
                    {"id": "disabled-step", "kind": "dispatch.internal", "config": {}}
                ]},
                {"id": "live-task", "steps": [
                    {"id": "live-step", "kind": "dispatch.internal", "config": {}}
                ]}
            ]}]
        });
        let cfg: mission_config::MissionConfig = serde_json::from_value(cfg_json).unwrap();
        let real_phase_ids: BTreeMap<String, String> = [("p".to_string(), "m-1-p".to_string())].into();
        let tasks = vec![crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "live-task".into(),
            phase_id: "m-1-p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["live-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        }];
        let step = Step {
            id: "live-step".into(),
            task_id: "live-task".into(),
            kind: "dispatch.internal".into(),
            gate: None,
            status: crew::types::NodeStatus::Complete,
            config: serde_json::json!({}),
            started_ts: None,
            completed_ts: None,
            output: Some(r#"{"from":"live"}"#.to_string()),
            stop_reason: None,
        };
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into();

        let err = run_summary_payload(&cfg, &real_phase_ids, &tasks, &steps).expect_err(
            "a disabled outcome_from target reaching this backstop must error loudly, never \
             silently promote None",
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("disabled-task"), "{msg}");
        assert!(msg.contains("outcome_from"), "{msg}");
    }

    #[test]
    fn outcome_from_absent_keeps_the_positional_last_task_rule_unchanged() {
        let (cfg, real_phase_ids, tasks, steps) = two_task_fixture(None);
        let payload = run_summary_payload(&cfg, &real_phase_ids, &tasks, &steps).unwrap();
        assert_eq!(
            payload,
            Some(serde_json::json!({"from": "second"})),
            "absent outcome_from keeps promoting the last phase's last task — the pre-#2310 \
             P3 default every existing config (crawl.json included) still relies on"
        );
    }

    /// Every test using this must be `#[serial_test::serial]`: env-var mutation is global.
    struct LaunchTestGuard {
        _tmp_crew: TempDir,
        _tmp_flows: TempDir,
        prev_crew: Option<String>,
        prev_flows: Option<String>,
    }

    impl LaunchTestGuard {
        fn new() -> Self {
            let tmp_crew = TempDir::new().unwrap();
            let tmp_flows = TempDir::new().unwrap();
            let prev_crew = env::var("DARKMUX_HOME").ok();
            let prev_flows = env::var("DARKMUX_FLOWS_DIR").ok();
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe {
                env::set_var("DARKMUX_HOME", tmp_crew.path());
                env::set_var("DARKMUX_FLOWS_DIR", tmp_flows.path());
            }
            Self { _tmp_crew: tmp_crew, _tmp_flows: tmp_flows, prev_crew, prev_flows }
        }

        fn write_config(&self, id: &str, json: &str) {
            let dir = crew::loader::mission_configs_dir();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{id}.json")), json).unwrap();
        }
    }

    impl Drop for LaunchTestGuard {
        fn drop(&mut self) {
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe {
                match &self.prev_crew {
                    Some(v) => env::set_var("DARKMUX_HOME", v),
                    None => env::remove_var("DARKMUX_HOME"),
                }
                match &self.prev_flows {
                    Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
                    None => env::remove_var("DARKMUX_FLOWS_DIR"),
                }
            }
        }
    }

    const FREEFORM_CONFIG: &str = r#"{
        "id": "freeform-test-mission",
        "name": "Freeform Test Mission",
        "description": "a hand-authored-style freeform test mission",
        "schema_version": "1.1",
        "phases": [
            {"id": "p1", "description": "first phase"},
            {"id": "p2", "description": "second phase"}
        ]
    }"#;


    const CMD_GATE_CONFIG: &str = r#"{
        "id": "cmd-gate-test-mission",
        "name": "GH Verb Test Mission",
        "schema_version": "2.3",
        "cmd": "pr-merge",
        "phases": [
            {"id": "p1", "tasks": [{"id": "t1", "steps": [{"id": "s1", "kind": "procedural.noop"}]}]}
        ]
    }"#;

    #[test]
    #[serial_test::serial]
    fn launch_refuses_a_cmd_config_when_the_allowlist_gate_is_off() {
        let guard = LaunchTestGuard::new();
        guard.write_config("cmd-gate-test-mission", CMD_GATE_CONFIG);
        let prev_enabled = env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_allowed = env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            env::remove_var("DARKMUX_CMD_ENABLED");
            env::remove_var("DARKMUX_CMD_ALLOWED");
        }

        let err = launch("cmd-gate-test-mission", None, &[], None)
            .expect_err("a cmd config must be refused with the allowlist gate off");
        assert!(err.to_string().contains("pr-merge"), "{err}");
        assert!(all_mission_ids().is_empty(), "a refused cmd-gate config must mint NOTHING, not a half-launched instance");

        unsafe {
            match prev_enabled {
                Some(v) => env::set_var("DARKMUX_CMD_ENABLED", v),
                None => env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_allowed {
                Some(v) => env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
        drop(guard);
    }

    const PANEL_ARGS_CONFIG: &str = r#"{
        "id": "panel-args-test-mission",
        "name": "Panel Args Test Mission",
        "schema_version": "2.3",
        "inputs": [{"name": "args", "required": false}],
        "phases": [
            {"id": "p1", "tasks": [{
                "id": "echo-args",
                "reads": ["__panel_args__"],
                "steps": [{
                    "id": "echo-args-step",
                    "kind": "procedural.shell",
                    "config": {"command": "echo got: $DARKMUX_STEP_INPUT___PANEL_ARGS__"}
                }]
            }]}
        ]
    }"#;

    /// Why: #1685.
    #[test]
    #[serial_test::serial]
    fn launch_delivers_param_args_into_a_task_reading_the_reserved_panel_args_id() {
        let guard = LaunchTestGuard::new();
        guard.write_config("panel-args-test-mission", PANEL_ARGS_CONFIG);

        let exit = launch("panel-args-test-mission", None, &["args=hello-world".to_string()], None)
            .expect("a config reading __panel_args__ must launch and run cleanly from the CLI too");
        assert_eq!(exit, 0);

        let mission_id = single_mission_id();
        let steps_dir = crew::loader::missions_dir().join(&mission_id).join("steps");
        let step_path = walk_for_file(&steps_dir, "echo-args-step.json").expect("step json must exist");
        let step: crew::types::Step =
            serde_json::from_str(&std::fs::read_to_string(&step_path).unwrap()).unwrap();
        assert_eq!(step.output.as_deref().map(str::trim), Some("got: hello-world"));
    }

    #[test]
    #[serial_test::serial]
    fn launch_with_no_args_param_still_resolves_a_task_reading_the_reserved_id() {
        let guard = LaunchTestGuard::new();
        guard.write_config("panel-args-test-mission", PANEL_ARGS_CONFIG);

        let exit = launch("panel-args-test-mission", None, &[], None)
            .expect("no --param args= at all must still resolve to an empty string, not fail");
        assert_eq!(exit, 0);
        drop(guard);
    }

    fn walk_for_file(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = walk_for_file(&path, name) {
                    return Some(found);
                }
            } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
                return Some(path);
            }
        }
        None
    }

    #[test]
    #[serial_test::serial]
    fn launch_runs_a_cmd_config_once_allowlisted() {
        let guard = LaunchTestGuard::new();
        guard.write_config("cmd-gate-test-mission", CMD_GATE_CONFIG);
        let prev_enabled = env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_allowed = env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            env::set_var("DARKMUX_CMD_ENABLED", "true");
            env::set_var("DARKMUX_CMD_ALLOWED", "pr-merge");
        }

        let exit = launch("cmd-gate-test-mission", None, &[], None)
            .expect("an allowlisted cmd config must launch normally");
        assert_eq!(exit, 0);
        assert_eq!(all_mission_ids().len(), 1, "the allowlisted config must actually mint + run");

        unsafe {
            match prev_enabled {
                Some(v) => env::set_var("DARKMUX_CMD_ENABLED", v),
                None => env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_allowed {
                Some(v) => env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
        drop(guard);
    }

    const GH_VERB_GATED_CONFIG: &str = r#"{
        "id": "cmd-gate-gated-test-mission",
        "name": "GH Verb Gated Test Mission",
        "schema_version": "2.3",
        "cmd": "pr-merge",
        "inputs": [{"name": "args", "required": false}],
        "phases": [
            {"id": "p1", "tasks": [{"id": "t1", "steps": [{
                "id": "s1", "kind": "procedural.noop", "gate": "operator",
                "config": {"output": "merged"}
            }]}]}
        ]
    }"#;

    /// The gated step is declined: test stdio is never a terminal, so the refusal handler runs. Why: #1685.
    #[test]
    #[serial_test::serial]
    fn launch_emits_one_audit_flow_record_for_an_executed_cmd_command() {
        let guard = LaunchTestGuard::new();
        guard.write_config("cmd-gate-gated-test-mission", GH_VERB_GATED_CONFIG);
        let prev_enabled = env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_allowed = env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            env::set_var("DARKMUX_CMD_ENABLED", "true");
            env::set_var("DARKMUX_CMD_ALLOWED", "pr-merge");
        }

        let exit = launch("cmd-gate-gated-test-mission", None, &["args=123".to_string()], None)
            .expect("an allowlisted cmd config must launch — a declined gate fails the STEP, not the scheduler");
        assert_eq!(exit, 1, "the only step declined (non-interactive refusal_handler) so the mission ends Error");

        let records = read_all_flow_records();
        let audit = records
            .iter()
            .find(|r| r["action"] == "gh.verb.executed")
            .expect("exactly one gh.verb.executed audit record must be emitted on the launch() path too");
        assert_eq!(audit["category"], "audit");
        let payload = &audit["payload"];
        assert_eq!(payload["verb"], "pr-merge");
        assert_eq!(payload["pr"], "123", "best-effort PR extraction from --param args");
        assert_eq!(
            payload["worktree"],
            std::env::current_dir().unwrap().to_string_lossy().to_string(),
            "a direct CLI launch audits the process's own cwd — it has no separate session cwd"
        );
        assert_eq!(payload["confirmed"], false, "non-interactive refusal_handler declines every gated step");
        assert_eq!(payload["success"], false);

        unsafe {
            match prev_enabled {
                Some(v) => env::set_var("DARKMUX_CMD_ENABLED", v),
                None => env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_allowed {
                Some(v) => env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
        drop(guard);
    }

    #[test]
    #[serial_test::serial]
    fn launch_emits_no_audit_record_for_a_non_cmd_config() {
        let guard = LaunchTestGuard::new();
        guard.write_config("panel-args-test-mission", PANEL_ARGS_CONFIG);

        let exit = launch("panel-args-test-mission", None, &[], None).expect("an ordinary launch must succeed");
        assert_eq!(exit, 0);

        assert!(
            read_all_flow_records().iter().all(|r| r["action"] != "gh.verb.executed"),
            "no cmd declared -> no audit record, ever, on the launch() path either"
        );
        drop(guard);
    }

    const MIXED_OUTCOME_CONFIG: &str = r#"{
        "id": "mixed-outcome-test-mission",
        "name": "Mixed Outcome Test Mission",
        "schema_version": "2.3",
        "phases": [{
            "id": "p1",
            "tasks": [
                {"id": "t-ok", "steps": [{"id": "ok-step", "kind": "procedural.shell", "config": {"command": "true"}}]},
                {"id": "t-fail", "steps": [{"id": "fail-step", "kind": "procedural.shell", "config": {"command": "exit 1"}}]}
            ]
        }]
    }"#;

    /// The bound fires once the step is seen running, so no load on the host can make it fire first. Why: #3744.
    #[test]
    #[serial_test::serial]
    fn a_shell_step_the_wall_clock_bound_cut_ends_the_run_degraded_naming_the_bound() {
        darkmux_types::run_in_own_process!();
        let guard = LaunchTestGuard::new();
        let started = guard._tmp_crew.path().join("started");
        let command = format!(": > '{}'; sleep 60", started.display());
        let config = serde_json::json!({
            "id": "bound-cut", "name": "Bound cut", "schema_version": "2.3",
            "phases": [{ "id": "p1", "tasks": [{ "id": "a", "steps": [{ "id": "a-step", "kind": "procedural.shell", "config": { "command": command } }] }] }],
        });
        guard.write_config("bound-cut", &config.to_string());
        std::thread::spawn(move || {
            while !started.exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            darkmux_types::interrupt::mark_bound_exceeded();
        });
        assert_eq!(launch("bound-cut", None, &[], None).unwrap(), 0);
        let mission = single_mission_id();
        let envelope = crew::lifecycle::load_envelope(&mission).unwrap().unwrap();
        assert_eq!(envelope.status, crew::envelope::MissionOutcomeStatus::Degraded, "{envelope:?}");
        assert!(envelope.reason.as_deref().unwrap().contains("mission wall-clock bound of"), "{envelope:?}");
        assert_eq!(envelope.payload["errored_steps"], serde_json::json!(["a-step"]));
        let steps = crew::lifecycle::load_steps_for_phase(&mission, &envelope.phases[0].phase_id).unwrap();
        let said = steps[0].output.clone().unwrap();
        assert!(said.contains("stopped at the run's wall-clock bound") && !said.contains("operator"), "{said}");
    }

    /// This process's stdin and stdout on a terminal of its own until `restore`.
    struct OwnTerminal {
        operator: std::fs::File,
        stdout: libc::c_int,
    }

    impl OwnTerminal {
        fn take() -> Self {
            let (mut operator, mut terminal) = (0, 0);
            // SAFETY: each call writes only descriptors this process owns.
            let made = unsafe {
                libc::openpty(&mut operator, &mut terminal, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
            };
            // SAFETY: as above.
            let (stdout, stdin) = unsafe { (libc::dup(1), libc::dup2(terminal, 0)) };
            // SAFETY: as above.
            assert_eq!((made, stdin, unsafe { libc::dup2(terminal, 1) }), (0, 0, 1));
            // SAFETY: `openpty` made it, and nothing else owns it.
            Self { operator: unsafe { std::os::fd::FromRawFd::from_raw_fd(operator) }, stdout }
        }

        /// Reads on after `text`, so the process never blocks on a full terminal.
        fn on_seeing(&self, text: &'static str, then: impl Fn() + Send + 'static) {
            let mut screen = self.operator.try_clone().unwrap();
            std::thread::spawn(move || {
                let (mut shown, mut buf) = (String::new(), [0u8; 4096]);
                while let Ok(n @ 1..) = std::io::Read::read(&mut screen, &mut buf) {
                    let seen = shown.contains(text);
                    shown.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if !seen && shown.contains(text) {
                        then();
                    }
                }
            });
        }

        fn restore(self) {
            std::io::Write::flush(&mut std::io::stdout()).unwrap();
            // SAFETY: both are open descriptors of this process.
            assert_eq!(unsafe { libc::dup2(self.stdout, 1) }, 1);
        }
    }

    /// The bound fires once the prompt is on the terminal, so no load on the host can make it fire first. Why: #3744.
    #[test]
    #[serial_test::serial]
    fn the_runs_time_limit_ends_the_wait_at_the_sign_off_prompt() {
        darkmux_types::run_in_own_process!();
        let guard = LaunchTestGuard::new();
        let ran = guard._tmp_crew.path().join("ran");
        let shell = |id: &str| serde_json::json!({ "id": id, "kind": "procedural.shell", "config": { "command": format!(": > '{}'", ran.display()) } });
        let mut gated = shell("a-step");
        gated["gate"] = "operator".into();
        let config = serde_json::json!({
            "id": "bound-gate", "name": "Bound gate", "schema_version": "2.3",
            "phases": [{ "id": "p1", "tasks": [{ "id": "a", "steps": [gated] }] }, { "id": "p2", "tasks": [{ "id": "c", "steps": [shell("c-step")] }] }],
        });
        guard.write_config("bound-gate", &config.to_string());
        let terminal = OwnTerminal::take();
        terminal.on_seeing("Approve? [y/N]", darkmux_types::interrupt::mark_bound_exceeded);
        let exit = launch("bound-gate", None, &[], None);
        terminal.restore();
        assert_eq!(exit.unwrap(), 0, "a time limit is no signal");
        assert!(!ran.exists(), "nothing was approved");

        let mission = single_mission_id();
        let status = crew::loader::load_missions().unwrap()[0].status;
        assert_eq!(status, crew::types::MissionStatus::Finalized);
        let envelope = crew::lifecycle::load_envelope(&mission).unwrap().unwrap();
        assert_eq!((envelope.status, &envelope.stop_reason), (crew::envelope::MissionOutcomeStatus::Degraded, &None), "{envelope:?}");
        assert!(envelope.reason.as_deref().unwrap().contains("mission wall-clock bound of"), "{envelope:?}");
        let phases: Vec<_> = crew::loader::load_phases().unwrap().iter().map(|p| p.status).collect();
        assert_eq!(phases, [PhaseStatus::Abandoned, PhaseStatus::Abandoned]);
        let steps = crew::lifecycle::load_steps_for_phase(&mission, &envelope.phases[0].phase_id).unwrap();
        assert_eq!((steps[0].status, &steps[0].stop_reason), (NodeStatus::Error, &None));
    }

    /// Why: #1893.
    #[test]
    #[serial_test::serial]
    fn launch_a_mixed_complete_and_errored_generic_run_exits_zero_for_degraded() {
        let guard = LaunchTestGuard::new();
        guard.write_config("mixed-outcome-test-mission", MIXED_OUTCOME_CONFIG);

        let exit = launch("mixed-outcome-test-mission", None, &[], None)
            .expect("a mixed complete/errored generic run must still return an exit code, not an Err");
        assert_eq!(
            exit, 0,
            "MissionOutcomeStatus::Degraded (some steps completed, some errored) must exit 0 — \
             a partially-constrained run is not a failed one"
        );

        let mission_id = single_mission_id();
        let envelope = crew::lifecycle::load_envelope(&mission_id)
            .expect("envelope must be readable")
            .expect("a finalized generic mission must have written an envelope");
        assert_eq!(
            envelope.status,
            crew::envelope::MissionOutcomeStatus::Degraded,
            "sanity: this config's shape (one completed step + one errored step) must actually \
             produce Degraded, or this test isn't exercising the arm it claims to"
        );
        drop(guard);
    }


    fn all_mission_ids() -> Vec<String> {
        let dir = crew::loader::missions_dir();
        let mut ids: Vec<String> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids
    }

    fn single_mission_id() -> String {
        let ids = all_mission_ids();
        assert_eq!(ids.len(), 1, "expected exactly one minted mission, found {ids:?}");
        ids.into_iter().next().unwrap()
    }

    fn is_run_bookend(r: &serde_json::Value) -> bool {
        darkmux_flow::reader::action_of(r).and_then(|a| a.bookend()).is_some_and(|b| b.grain == darkmux_flow::Grain::Run)
    }

    fn read_all_flow_records() -> Vec<serde_json::Value> {
        let dir = std::env::var("DARKMUX_FLOWS_DIR")
            .expect("DARKMUX_FLOWS_DIR must be set by an active LaunchTestGuard");
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => return out,
        };
        for entry in rd.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let contents = std::fs::read_to_string(&path).unwrap_or_default();
            for line in contents.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    out.push(v);
                }
            }
        }
        out
    }

    #[test]
    #[serial_test::serial]
    fn freeform_launch_mints_instance_and_leaves_phases_manual() {
        let guard = LaunchTestGuard::new();
        guard.write_config("freeform-test-mission", FREEFORM_CONFIG);

        let exit = launch("freeform-test-mission", None, &[], None).expect("launch should succeed");
        assert_eq!(exit, 0);

        let mission_id = single_mission_id();
        assert!(
            mission_id.starts_with("freeform-test-mission-"),
            "a minted run id is still config-id-prefixed, got {mission_id}"
        );

        let mission_path = crew::lifecycle::mission_path(&mission_id);
        assert!(mission_path.is_file(), "mission.json must exist at {}", mission_path.display());
        let mission: Mission = serde_json::from_str(&std::fs::read_to_string(&mission_path).unwrap()).unwrap();
        assert_eq!(mission.status, MissionStatus::Active);
        assert!(mission.started_ts.is_some(), "launch drives mission_start_with_reasoning, not a bare Active write");
        assert_eq!(mission.phase_ids.len(), 2);
        assert_eq!(mission.phase_ids[0], format!("{mission_id}-p1"));
        assert_eq!(mission.phase_ids[1], format!("{mission_id}-p2"));

        let expected_fingerprint = spec_fingerprint(&BTreeMap::new()).unwrap();
        assert_eq!(
            mission.spec,
            Some(MissionSpec {
                config_id: "freeform-test-mission".to_string(),
                inputs_fingerprint: expected_fingerprint.clone(),
                origin: Some(darkmux_crew::types::MissionSpecOrigin::UserConfig),
            }),
            "spec must record the config id + inputs fingerprint + origin as grouping metadata"
        );

        for real_phase_id in &mission.phase_ids {
            let phase_path = crew::lifecycle::phase_path(&mission_id, real_phase_id);
            assert!(phase_path.is_file(), "phase JSON must exist at {}", phase_path.display());
            let phase: Phase = serde_json::from_str(&std::fs::read_to_string(&phase_path).unwrap()).unwrap();
            assert_eq!(phase.status, PhaseStatus::Planned, "freeform phases are never auto-started");
            assert!(phase.started_ts.is_none());
        }

        let snapshot_path = crew::lifecycle::config_snapshot_path(&mission_id);
        assert!(snapshot_path.is_file(), "config-snapshot.json must exist at {}", snapshot_path.display());
        let snapshot = crew::lifecycle::load_config_snapshot(&mission_id).unwrap().unwrap();
        assert_eq!(snapshot.id, "freeform-test-mission");
        assert_eq!(snapshot.phases.len(), 2);

        assert!(crew::lifecycle::load_envelope(&mission_id).unwrap().is_none());

        let exit2 = launch("freeform-test-mission", None, &[], None).expect("relaunch should succeed");
        assert_eq!(exit2, 0);
        let ids = all_mission_ids();
        assert_eq!(ids.len(), 2, "two launches must mint TWO missions, never collapse onto one id");
        let mission_id2 = ids.into_iter().find(|id| id != &mission_id).unwrap();
        assert_ne!(mission_id, mission_id2, "identical inputs must still mint a DIFFERENT run id per launch");

        let mission2: Mission =
            serde_json::from_str(&std::fs::read_to_string(crew::lifecycle::mission_path(&mission_id2)).unwrap())
                .unwrap();
        assert_eq!(
            mission2.spec, mission.spec,
            "same config + same inputs must fingerprint identically — the two runs group"
        );
    }

    /// Why: #1918.
    #[test]
    #[serial_test::serial]
    fn two_launches_of_the_same_config_produce_distinct_step_lifecycle_session_ids() {
        const STEPPED_CONFIG: &str = r#"{
            "id": "twin-mission-test",
            "name": "Twin Mission Test",
            "schema_version": "1.1",
            "phases": [
                {
                    "id": "p1",
                    "description": "one real, hermetic step — no model, no dispatch",
                    "tasks": [
                        { "id": "t1", "steps": [{ "id": "s1", "kind": "procedural.noop" }] }
                    ]
                }
            ]
        }"#;
        let guard = LaunchTestGuard::new();
        guard.write_config("twin-mission-test", STEPPED_CONFIG);

        let exit1 = launch("twin-mission-test", None, &[], None).expect("first launch should succeed");
        assert_eq!(exit1, 0);
        let first_id = single_mission_id();

        let exit2 = launch("twin-mission-test", None, &[], None).expect("second launch should succeed");
        assert_eq!(exit2, 0);
        let ids = all_mission_ids();
        assert_eq!(ids.len(), 2, "two launches of the same config must mint two missions");
        let second_id = ids.into_iter().find(|id| id != &first_id).unwrap();
        assert_ne!(first_id, second_id, "two launches must never collapse onto one mission id");

        let flow_records = read_all_flow_records();
        let step_records: Vec<&serde_json::Value> = flow_records
            .iter()
            .filter(|r| {
                let action = r.get("action").and_then(|v| v.as_str()).unwrap_or("");
                let source = darkmux_flow::reader::source_of(r);
                source == Some(darkmux_flow::FlowSource::Scheduler) && (action == "step.start" || action == "step.complete")
            })
            .collect();
        assert!(
            step_records.len() >= 4,
            "expected `step start`+`step complete` for `s1` from BOTH runs (>=4 records total), \
             got {}: {step_records:#?}",
            step_records.len()
        );

        for r in &step_records {
            assert!(
                r.get("mission_id").and_then(|v| v.as_str()).is_some(),
                "every step-lifecycle record must carry a non-null mission_id, got {r:#?}"
            );
        }

        let recs_for = |mid: &str| -> Vec<&&serde_json::Value> {
            step_records.iter().filter(|r| r.get("mission_id").and_then(|v| v.as_str()) == Some(mid)).collect()
        };
        let first_recs = recs_for(&first_id);
        let second_recs = recs_for(&second_id);
        assert!(
            !first_recs.is_empty() && !second_recs.is_empty(),
            "both missions must be represented among the step-lifecycle records, got {step_records:#?}"
        );

        let first_sessions: std::collections::BTreeSet<&str> =
            first_recs.iter().filter_map(|r| r.get("session_id").and_then(|v| v.as_str())).collect();
        assert_eq!(
            first_sessions.len(),
            1,
            "one mission's own step-lifecycle records must share exactly ONE session_id, got {first_sessions:?}"
        );
        let second_sessions: std::collections::BTreeSet<&str> =
            second_recs.iter().filter_map(|r| r.get("session_id").and_then(|v| v.as_str())).collect();
        assert_eq!(
            second_sessions.len(),
            1,
            "one mission's own step-lifecycle records must share exactly ONE session_id, got {second_sessions:?}"
        );

        assert_ne!(
            first_sessions, second_sessions,
            "two missions launched from the SAME config must mint DIFFERENT session ids \
             for the same task — this is the #1918 collision surface"
        );

        for sid in &first_sessions {
            assert!(sid.contains(&first_id), "session id `{sid}` must carry mission `{first_id}`'s own identity");
        }
        for sid in &second_sessions {
            assert!(sid.contains(&second_id), "session id `{sid}` must carry mission `{second_id}`'s own identity");
        }

        let handles: std::collections::BTreeSet<&str> =
            step_records.iter().filter_map(|r| r.get("handle").and_then(|v| v.as_str())).collect();
        assert_eq!(
            handles,
            std::collections::BTreeSet::from(["s1"]),
            "both runs' step-lifecycle records must share the SAME handle, got {handles:?}"
        );
    }

    /// Why: #1877.
    #[test]
    #[serial_test::serial]
    fn a_generic_tier1_mission_also_gets_step_timing_records_through_launch() {
        const ONE_STEP_CONFIG: &str = r#"{
            "id": "step-timing-test-mission",
            "name": "Step Timing Test Mission",
            "schema_version": "1.1",
            "phases": [
                {
                    "id": "p1",
                    "tasks": [
                        { "id": "t1", "steps": [{ "id": "s1", "kind": "procedural.shell", "config": {"command": "true"} }] }
                    ]
                }
            ]
        }"#;
        let guard = LaunchTestGuard::new();
        guard.write_config("step-timing-test-mission", ONE_STEP_CONFIG);

        let exit = launch("step-timing-test-mission", None, &[], None).expect("launch should succeed");
        assert_eq!(exit, 0);
        let mission_id = single_mission_id();

        let records = read_all_flow_records();
        let timing: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| r.get("action").and_then(|v| v.as_str()) == Some("step.timing"))
            .collect();
        assert_eq!(
            timing.len(),
            1,
            "expected exactly one \"step timing\" record for the one step that ran, got: {records:#?}"
        );
        assert_eq!(timing[0]["source"], serde_json::json!("scheduler"));
        assert_eq!(timing[0]["mission_id"], serde_json::json!(mission_id));
        assert_eq!(timing[0]["payload"]["step_id"], serde_json::json!("s1"));
        assert_eq!(timing[0]["payload"]["kind"], serde_json::json!("procedural.shell"));
        assert!(
            timing[0]["payload"].get("wall_ms").and_then(|v| v.as_u64()).is_some(),
            "the payload must carry a real wall_ms field, got: {:#?}",
            timing[0]["payload"]
        );
        assert!(timing[0]["payload"].get("items_in").is_none());
        assert!(timing[0]["payload"].get("items_out").is_none());
        drop(guard);
    }

    #[test]
    #[serial_test::serial]
    fn freeform_relaunch_after_close_mints_a_new_run_never_reopens_the_terminal_one() {
        let guard = LaunchTestGuard::new();
        guard.write_config("freeform-test-mission", FREEFORM_CONFIG);

        launch("freeform-test-mission", None, &[], None).unwrap();
        let mission_id = single_mission_id();

        crew::lifecycle::mission_close_with_reasoning(&mission_id, Some("test close")).unwrap();
        let closed: Mission =
            serde_json::from_str(&std::fs::read_to_string(crew::lifecycle::mission_path(&mission_id)).unwrap())
                .unwrap();
        assert_eq!(closed.status, MissionStatus::Finalized);

        let exit = launch("freeform-test-mission", None, &[], None).unwrap();
        assert_eq!(exit, 0);
        let ids = all_mission_ids();
        assert_eq!(ids.len(), 2, "relaunch after close must mint a SECOND mission, never reopen the first");
        let new_id = ids.into_iter().find(|id| id != &mission_id).unwrap();
        assert_ne!(new_id, mission_id, "relaunch must mint a NEW id, never reuse the terminal one");

        let new_mission: Mission =
            serde_json::from_str(&std::fs::read_to_string(crew::lifecycle::mission_path(&new_id)).unwrap()).unwrap();
        assert_eq!(new_mission.status, MissionStatus::Active, "the new run starts Active");

        let still_closed: Mission =
            serde_json::from_str(&std::fs::read_to_string(crew::lifecycle::mission_path(&mission_id)).unwrap())
                .unwrap();
        assert_eq!(
            still_closed.status,
            MissionStatus::Finalized,
            "a later relaunch must never mutate the prior terminal mission"
        );
    }

    #[test]
    #[serial_test::serial]
    fn different_inputs_produce_distinct_run_ids_and_distinct_spec_fingerprints() {
        let guard = LaunchTestGuard::new();
        let mut config: serde_json::Value = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        config["inputs"] = serde_json::json!([
            { "name": "note", "required": false, "ignored": true, "ignored_reason": "it only varies the fingerprint" }
        ]);
        guard.write_config("freeform-test-mission", &config.to_string());

        launch("freeform-test-mission", None, &["note=first".to_string()], None).unwrap();
        launch("freeform-test-mission", None, &["note=second".to_string()], None).unwrap();

        let ids = all_mission_ids();
        assert_eq!(ids.len(), 2, "two launches must mint two missions");
        assert_ne!(ids[0], ids[1], "distinct launches always mint distinct run ids (#1503)");

        let specs: Vec<Option<MissionSpec>> = ids
            .iter()
            .map(|id| {
                let text = std::fs::read_to_string(crew::lifecycle::mission_path(id)).unwrap();
                serde_json::from_str::<Mission>(&text).unwrap().spec
            })
            .collect();
        assert_ne!(
            specs[0], specs[1],
            "different inputs must fingerprint differently — distinct spec groups"
        );
        let _ = guard;
    }

    #[test]
    #[serial_test::serial]
    fn missing_required_inputs_bails_with_a_copy_pasteable_example_and_mints_nothing() {
        let guard = LaunchTestGuard::new();
        let err = launch("coder-phase", None, &[], None).expect_err("missing required inputs must bail");
        let msg = err.to_string();
        assert!(msg.contains("workdir"), "{msg}");
        assert!(msg.contains("branch"), "{msg}");
        assert!(msg.contains("base"), "{msg}");
        assert!(msg.contains("--param"), "expected a copy-pasteable --param example: {msg}");
        assert!(msg.contains("Example --input file"), "expected a copy-pasteable --input example: {msg}");
        assert!(!msg.contains("`mission_id`:"), "mission_id is launcher-supplied, never asked of the operator: {msg}");

        let missions_dir = crew::loader::missions_dir();
        assert!(
            !missions_dir.is_dir() || std::fs::read_dir(&missions_dir).unwrap().next().is_none(),
            "a missing-inputs bail must not mint anything"
        );
        let _ = guard;
    }

    /// Why: #3038.
    #[test]
    fn a_workspace_input_that_is_not_a_spec_file_is_refused_in_a_dry_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let spec = dir.path().join("spec.json");
        std::fs::write(&spec, "{}").unwrap();
        let problem = |p: &std::path::Path| workspace_spec_input_problem("workspace", p);
        assert!(problem(dir.path()).unwrap().contains("a directory"));
        assert!(problem(dir.path()).unwrap().contains("workspace SPEC file"));
        assert!(problem(&dir.path().join("missing.json")).unwrap().contains("not an existing file"));
        assert!(problem(&spec).is_none());
        assert!(problem(std::path::Path::new("  ")).is_none(), "blank means derive");
    }

    #[test]
    #[serial_test::serial]
    fn dry_run_mints_nothing_for_the_generic_step_graph_path() {
        let guard = LaunchTestGuard::new();
        let exit = launch(
            "coder-phase",
            None,
            &[
                "workdir=/tmp/darkmux-dry-run-does-not-need-to-exist".to_string(),
                "branch=feature/x".to_string(),
                "base=main".to_string(),
                "task=fix the failing test".to_string(),
                "dry_run=true".to_string(),
            ],
            None,
        )
        .expect("a dry run must succeed even though workdir was never touched");
        assert_eq!(exit, 0);
        assert!(all_mission_ids().is_empty(), "a dry run must mint no mission");
        let _ = guard;
    }

    /// Why: #2513.
    #[test]
    fn the_dry_run_report_renders_inputs_then_the_graph() {
        let config: MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "golden",
            "name": "golden",
            "inputs": [{ "name": "mission_id" }, { "name": "target" }],
            "phases": [{
                "id": "p1",
                "display_name": "Plan",
                "tasks": [
                    { "id": "t0", "steps": [{ "id": "s0", "kind": "procedural.shell" }] },
                    {
                        "id": "t1", "role_id": "coder", "depends_on": ["t0"], "reads": ["t0"],
                        "steps": [{ "id": "s1", "kind": "plan.sites" }, { "id": "s2", "kind": "dispatch.unit" }]
                    }
                ]
            }]
        }))
        .unwrap();
        let mut collected = BTreeMap::new();
        collected.insert("mission_id".to_string(), serde_json::json!("m-1"));
        collected.insert("target".to_string(), serde_json::json!("a.rs"));
        collected.insert("draws".to_string(), serde_json::json!(3));
        assert_eq!(
            dry_run_report(&config, &collected),
            "darkmux mission launch golden --dry-run — nothing minted\n\
             resolved inputs:\n\
             \x20 draws = 3\n\
             \x20 mission_id = m-1 (example id: a real launch mints a fresh one)\n\
             \x20 target = a.rs\n\
             graph:\n\
             \x20 phase Plan (2 task(s))\n\
             \x20   task t0\n\
             \x20     step s0 [procedural.shell]\n\
             \x20   task t1 role=coder depends_on=[\"t0\"] reads=[\"t0\"]\n\
             \x20     step s1 [plan.sites]\n\
             \x20     step s2 [dispatch.unit]\n"
        );
        let empty: MissionConfig = serde_json::from_value(serde_json::json!({ "id": "e", "name": "e" })).unwrap();
        assert_eq!(
            dry_run_report(&empty, &BTreeMap::new()),
            "darkmux mission launch e --dry-run — nothing minted\nresolved inputs:\n  (none)\ngraph:\n  (no phases)\n"
        );
    }

    /// Why: #3038.
    #[test]
    #[serial_test::serial]
    fn review_dry_run_refuses_a_workspace_that_is_a_directory() {
        let guard = LaunchTestGuard::new();
        let dir = tempfile::TempDir::new().unwrap();
        let diff = dir.path().join("d.diff");
        std::fs::write(&diff, "").unwrap();
        let err = launch(
            "review",
            None,
            &[
                format!("workspace={}", dir.path().display()),
                format!("diff_file={}", diff.display()),
                "dry_run=true".to_string(),
            ],
            None,
        )
        .expect_err("a directory is not a workspace spec");
        let msg = err.to_string();
        assert!(msg.contains("input `workspace` is a directory"), "{msg}");
        assert!(all_mission_ids().is_empty());
        let _ = guard;
    }

    #[test]
    #[serial_test::serial]
    fn dry_run_still_bails_on_a_missing_required_input_for_the_generic_step_graph_path() {
        let guard = LaunchTestGuard::new();
        let err = launch("coder-phase", None, &["dry_run=true".to_string()], None)
            .expect_err("a dry run must still bail on missing required inputs");
        let msg = err.to_string();
        assert!(msg.contains("workdir"), "{msg}");
        assert!(all_mission_ids().is_empty());
        let _ = guard;
    }


    const INERT_KNOB_CONFIG: &str = r#"{
        "id": "inert-knob-test-mission",
        "name": "Inert Knob Test Mission",
        "schema_version": "2.3",
        "inputs": [
            {"name": "knob", "description": "a knob nothing consumes"}
        ],
        "phases": [
            {"id": "p1", "tasks": [{"id": "t1", "steps": [{"id": "s1", "kind": "procedural.noop"}]}]}
        ]
    }"#;

    const INERT_KNOB_WITH_DEFAULT_CONFIG: &str = r#"{
        "id": "inert-knob-default-test-mission",
        "name": "Inert Knob With Default Test Mission",
        "schema_version": "2.3",
        "inputs": [
            {"name": "knob", "description": "a knob nothing consumes", "default": "unchanged"}
        ],
        "phases": [
            {"id": "p1", "tasks": [{"id": "t1", "steps": [{"id": "s1", "kind": "procedural.noop"}]}]}
        ]
    }"#;

    /// Why: #2386.
    #[test]
    #[serial_test::serial]
    fn launch_refuses_an_operator_supplied_input_no_step_references() {
        let guard = LaunchTestGuard::new();
        guard.write_config("inert-knob-test-mission", INERT_KNOB_CONFIG);
        let err = launch(
            "inert-knob-test-mission",
            None,
            &["knob=1".to_string(), "dry_run=true".to_string()],
            None,
        )
        .expect_err("an operator-supplied inert input must be refused, even under --dry-run");
        let msg = err.to_string();
        assert!(msg.contains("knob"), "{msg}");
        assert!(all_mission_ids().is_empty(), "a refused launch must mint nothing");
        let _ = guard;
    }

    const DRAWS_PARAM_CONFIG: &str = r#"{
        "id": "draws-param-test-mission",
        "name": "Draws Param Test Mission",
        "schema_version": "2.3",
        "inputs": [
            {"name": "draws", "description": "draws per unit", "default": "2"}
        ],
        "phases": [
            {"id": "p1", "tasks": [{"id": "t1", "steps": [
                {"id": "unit", "kind": "dispatch.unit", "config": {"plan": "p", "unit": "u", "draws": "{{draws}}"}}
            ]}]}
        ]
    }"#;

    #[test]
    #[serial_test::serial]
    fn launch_refuses_a_param_that_breaks_its_steps_own_rule_before_minting() {
        let guard = LaunchTestGuard::new();
        guard.write_config("draws-param-test-mission", DRAWS_PARAM_CONFIG);
        for (param, rule) in [("draws=0", "config.draws must be >= 1, got 0"), ("draws=99", "above the cap of 8")] {
            for dry in [true, false] {
                let mut params = vec![param.to_string()];
                if dry {
                    params.push("dry_run=true".to_string());
                }
                let err = launch("draws-param-test-mission", None, &params, None).expect_err("the rule must refuse the launch");
                let msg = format!("{err:#}");
                assert!(msg.contains("step `unit` (`dispatch.unit`)") && msg.contains(rule), "{param} dry={dry}: {msg}");
                assert!(all_mission_ids().is_empty(), "a refused launch must mint nothing");
            }
        }
        let ok = launch("draws-param-test-mission", None, &["draws=3".to_string(), "dry_run=true".to_string()], None);
        assert_eq!(ok.expect("a legal draws passes the check"), 0);
        let _ = guard;
    }

    /// Why: #2386.
    #[test]
    #[serial_test::serial]
    fn dry_run_succeeds_for_a_defaulted_only_inert_input() {
        let guard = LaunchTestGuard::new();
        guard.write_config("inert-knob-default-test-mission", INERT_KNOB_WITH_DEFAULT_CONFIG);
        let exit = launch(
            "inert-knob-default-test-mission",
            None,
            &["dry_run=true".to_string()],
            None,
        )
        .expect("a defaulted-only inert input must not be refused, even though it lands in `collected`");
        assert_eq!(exit, 0);
        assert!(all_mission_ids().is_empty(), "a dry run must mint no mission");
        let _ = guard;
    }

    const MISSION_ID_IN_GATE_CONFIG: &str = r#"{
        "id": "mission-id-gate-test",
        "name": "Mission Id Gate Test",
        "schema_version": "4.0",
        "inputs": [{"name": "mission_id", "required": false}],
        "phases": [
            {"id": "p1", "tasks": [{"id": "t1", "steps": [
                {"id": "gate", "kind": "mods.gate", "config": {"for_key": "{{mission_id}}"}}
            ]}]}
        ]
    }"#;

    #[test]
    #[serial_test::serial]
    fn dry_run_accepts_a_step_config_that_names_the_launcher_supplied_mission_id() {
        let guard = LaunchTestGuard::new();
        guard.write_config("mission-id-gate-test", MISSION_ID_IN_GATE_CONFIG);
        let exit = launch("mission-id-gate-test", None, &["dry_run=true".to_string()], None)
            .expect("a config using the launcher-supplied `mission_id` must pass the launch-time check");
        assert_eq!(exit, 0);
        assert!(all_mission_ids().is_empty(), "a dry run must mint no mission");
        let _ = guard;
    }

    /// Why: #2386.
    #[test]
    fn c7_refusal_wording_differs_from_the_warn_wording_so_the_two_are_distinguishable() {
        let warn = declared_inert_input_warning("cfg", "knob", false);
        assert!(warn.contains("supplying it would do nothing"), "{warn}");
        assert!(!warn.contains("would change nothing about this run"), "{warn}");
    }

    /// Why: #2386.
    #[test]
    fn declared_inert_input_warning_distinguishes_defaulted_from_merely_unset() {
        let defaulted = declared_inert_input_warning("cfg", "knob", true);
        assert!(defaulted.contains("knob"), "{defaulted}");
        assert!(defaulted.contains("declared with a default"), "{defaulted}");
        assert!(defaulted.contains("the default changes nothing"), "{defaulted}");

        let unset = declared_inert_input_warning("cfg", "knob", false);
        assert!(unset.contains("knob"), "{unset}");
        assert!(unset.contains("referenced by no step and read by no launcher"), "{unset}");
        assert_ne!(defaulted, unset);
    }

    #[test]
    fn the_workspace_spec_input_is_found_and_a_clean_spec_passes() {
        for id in ["crawl", "review"] {
            let loaded = mission_config::load(id).unwrap();
            let names = workspace_spec_inputs(&loaded.config);
            assert_eq!(names.into_iter().collect::<Vec<_>>(), ["workspace"], "{id}");
        }
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("spec.json");
        std::fs::write(&spec, r#"{"name": "w", "sources": [{"id": "a", "path": "/x"}]}"#).unwrap();
        let crawl = mission_config::load("crawl").unwrap();
        let mut collected = BTreeMap::new();
        collected.insert("workspace".to_string(), serde_json::json!(spec.to_str().unwrap()));
        assert!(refuse_bad_workspace_specs(&crawl.config, &collected).is_ok());
        std::fs::write(&spec, r#"{"name": "w", "sources": [{"id": "a", "path": "/x"}], "sourcs": []}"#).unwrap();
        let err = refuse_bad_workspace_specs(&crawl.config, &collected).unwrap_err().to_string();
        assert!(err.contains("unknown key `sourcs`"), "{err}");
    }


    #[test]
    #[serial_test::serial]
    fn coder_phase_registration_succeeds_with_a_real_git_repo_and_valid_inputs() {
        let guard = LaunchTestGuard::new();
        let loaded = mission_config::load("coder-phase").unwrap();
        let config = &loaded.config;

        let mut collected = BTreeMap::new();
        collected.insert("workdir".to_string(), serde_json::json!("/tmp/darkmux-mission-launch-test-worktree"));
        collected.insert("branch".to_string(), serde_json::json!("darkmux-test-branch"));
        collected.insert("base".to_string(), serde_json::json!("main"));
        collected.insert("role".to_string(), serde_json::json!("coder"));

        let mission_id = mint_run_id("coder-phase").unwrap();
        let real_phase_ids = ensure_mission_and_phases_with_provenance(&mission_id, config, None, None).unwrap();

        // The built-in `coder-phase` config's only phase doc id is `build`.
        let real_phase_id = real_phase_ids["build"].clone();
        let coder_step_id = format!("{real_phase_id}-coder-step");
        let mut steps = BTreeMap::new();
        steps.insert(
            coder_step_id.clone(),
            crew::types::Step {
                id: coder_step_id,
                task_id: format!("{real_phase_id}-coder"),
                gate: None,
                kind: "mission.coder".to_string(),
                status: NodeStatus::Planned,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            },
        );

        let registry = crew::step_kinds::StepKindRegistry::with_builtins();
        // `all_step_kinds` registers these in production; mirror it here.
        register_coder_phase_step_kinds(&registry).unwrap();
        let handles = register_coder_phase_kinds(
            &registry,
            &mission_id,
            config,
            &real_phase_ids,
            &collected,
            600,
            &mut steps,
        )
        .expect("registration must succeed against a real repo + valid inputs");

        for kind in CODER_PHASE_TIER3_KINDS {
            assert!(registry.get(kind).is_ok(), "kind `{kind}` must be registered");
        }
        assert_eq!(
            handles.session,
            SessionId::phase(RunId::mission(mission_id.as_str()).unwrap(), handles.real_phase_id.as_str()),
        );
        // Pins the stamp key the coder step `.expect()`s at run time: a rename is a panic mid-mission. Why: #1546.
        assert!(
            steps[&format!("{real_phase_id}-coder-step")]
                .config
                .get("injected_budget_chars")
                .and_then(|v| v.as_u64())
                .is_some(),
            "the launcher must stamp the `injected_budget_chars` key that run_streaming reads back; \
             got config {:?}",
            steps[&format!("{real_phase_id}-coder-step")].config
        );
        let _ = guard;
    }

    fn coder_step_budget_after_registration() -> u64 {
        let loaded = mission_config::load("coder-phase").unwrap();
        let config = &loaded.config;
        let mut collected = BTreeMap::new();
        collected.insert("workdir".to_string(), serde_json::json!("/tmp/darkmux-mission-launch-test-worktree"));
        collected.insert("branch".to_string(), serde_json::json!("darkmux-test-branch"));
        collected.insert("base".to_string(), serde_json::json!("main"));
        collected.insert("role".to_string(), serde_json::json!("coder"));
        let mission_id = mint_run_id("coder-phase").unwrap();
        let real_phase_ids = ensure_mission_and_phases_with_provenance(&mission_id, config, None, None).unwrap();
        let real_phase_id = real_phase_ids["build"].clone();
        let coder_step_id = format!("{real_phase_id}-coder-step");
        let mut steps = BTreeMap::new();
        steps.insert(
            coder_step_id.clone(),
            crew::types::Step {
                id: coder_step_id.clone(),
                task_id: format!("{real_phase_id}-coder"),
                gate: None,
                kind: "mission.coder".to_string(),
                status: NodeStatus::Planned,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            },
        );
        let registry = crew::step_kinds::StepKindRegistry::with_builtins();
        register_coder_phase_step_kinds(&registry).unwrap();
        register_coder_phase_kinds(&registry, &mission_id, config, &real_phase_ids, &collected, 600, &mut steps)
            .expect("registration must succeed");
        steps[&coder_step_id].config["injected_budget_chars"].as_u64().expect("budget stamped")
    }

    /// Why: #2905.
    #[test]
    #[serial_test::serial]
    fn coder_step_budget_follows_the_role_profiles_mapping() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let guard = LaunchTestGuard::new();
        let pf = state.join("profiles-2905.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{
                    "fast":{"models":[{"id":"model-fast","n_ctx":32000}]},
                    "big":{"models":[{"id":"model-big","n_ctx":128000}]}
                },
                "default_profile":"fast"}"#,
        )
        .unwrap();
        // SAFETY: serial; `IsolatedState` recorded and restores DARKMUX_PROFILES.
        unsafe { env::set_var("DARKMUX_PROFILES", &pf) };

        let unmapped = coder_step_budget_after_registration();
        assert_eq!(unmapped as usize, coder_phase::injected_budget_chars(Some(32_000)));

        let cfg = darkmux_types::config::DarkmuxConfig {
            role_profiles: Some([("coder".to_string(), "big".to_string())].into_iter().collect()),
            ..Default::default()
        };
        let _cfg_guard = darkmux_types::config_access::set_config_for_test(cfg);
        let mapped = coder_step_budget_after_registration();
        assert_eq!(
            mapped as usize,
            coder_phase::injected_budget_chars(Some(128_000)),
            "role_profiles.coder=big must size the coder brief budget from `big`'s window"
        );
        assert_ne!(mapped, unmapped, "precondition: the two windows give different budgets");
        drop(_cfg_guard);
        drop(guard);
    }

    #[test]
    #[serial_test::serial]
    fn register_coder_phase_kinds_bails_loud_naming_the_missing_input() {
        let guard = LaunchTestGuard::new();
        let loaded = mission_config::load("coder-phase").unwrap();
        let config = &loaded.config;
        let collected: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        let mission_id = mint_run_id("coder-phase").unwrap();
        let real_phase_ids = ensure_mission_and_phases_with_provenance(&mission_id, config, None, None).unwrap();
        let registry = crew::step_kinds::StepKindRegistry::with_builtins();
        // The precondition needs the kinds present, so the missing-input bail is what fires.
        register_coder_phase_step_kinds(&registry).unwrap();
        let mut steps = BTreeMap::new();
        let err = match register_coder_phase_kinds(
            &registry,
            &mission_id,
            config,
            &real_phase_ids,
            &collected,
            600,
            &mut steps,
        ) {
            Err(e) => e,
            Ok(_) => panic!("must bail without workdir/branch/base supplied"),
        };
        assert!(err.to_string().contains("workdir"), "{err}");
        let _ = guard;
    }

    #[test]
    #[serial_test::serial]
    fn register_coder_phase_kinds_err_arm_closes_the_guard_so_drop_never_clobbers_the_informative_envelope() {
        // Proves the buggy shape (guard left armed) clobbers the envelope and the fixed shape keeps it. Why: #2131.
        let guard = LaunchTestGuard::new();
        let loaded = mission_config::load("coder-phase").unwrap();
        let config = &loaded.config;
        let collected: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        let registry = crew::step_kinds::StepKindRegistry::with_builtins();
        register_coder_phase_step_kinds(&registry).unwrap();
        let no_tasks: Vec<crew::types::Task> = vec![];

        // ── Buggy shape: reconcile called directly, guard left armed. ──
        {
            let mission_id = mint_run_id("coder-phase").unwrap();
            let real_phase_ids =
                ensure_mission_and_phases_with_provenance(&mission_id, config, None, None).unwrap();
            let mut steps = BTreeMap::new();
            let abort_mission_id = mission_id.clone();
            let abort_config = config.clone();
            let abort_phase_ids = real_phase_ids.clone();
            let armed_guard = crate::launch_guard::LaunchFinalizeGuard::new(move || {
                let mut no_steps = BTreeMap::new();
                reconcile_and_finalize_on_error(
                    &abort_mission_id,
                    &abort_config,
                    &abort_phase_ids,
                    &[],
                    &mut no_steps,
                    &anyhow!(
                        "mission aborted — the launcher exited before a terminal outcome was recorded"
                    ),
                );
            });
            let err = match register_coder_phase_kinds(
                &registry,
                &mission_id,
                config,
                &real_phase_ids,
                &collected,
                600,
                &mut steps,
            ) {
                Err(e) => e,
                Ok(_) => panic!("must bail without workdir/branch/base supplied"),
            };
            reconcile_and_finalize_on_error(&mission_id, config, &real_phase_ids, &no_tasks, &mut steps, &err);
            drop(armed_guard);

            let persisted =
                crew::lifecycle::load_envelope(&mission_id).unwrap().expect("envelope.json persisted");
            assert!(
                persisted.reason.as_deref().unwrap_or("").contains("before a terminal outcome was recorded"),
                "demonstrates the regression: Drop's generic abort writer clobbers the informative \
                 reconcile that ran just before it, got {:?}",
                persisted.reason
            );
        }

        // ── Fixed shape: guard.close(|| reconcile_and_finalize_on_error(...)). ──
        {
            let mission_id = mint_run_id("coder-phase").unwrap();
            let real_phase_ids =
                ensure_mission_and_phases_with_provenance(&mission_id, config, None, None).unwrap();
            let mut steps = BTreeMap::new();
            let abort_mission_id = mission_id.clone();
            let abort_config = config.clone();
            let abort_phase_ids = real_phase_ids.clone();
            let mut fixed_guard = crate::launch_guard::LaunchFinalizeGuard::new(move || {
                let mut no_steps = BTreeMap::new();
                reconcile_and_finalize_on_error(
                    &abort_mission_id,
                    &abort_config,
                    &abort_phase_ids,
                    &[],
                    &mut no_steps,
                    &anyhow!(
                        "mission aborted — the launcher exited before a terminal outcome was recorded"
                    ),
                );
            });
            let err = match register_coder_phase_kinds(
                &registry,
                &mission_id,
                config,
                &real_phase_ids,
                &collected,
                600,
                &mut steps,
            ) {
                Err(e) => e,
                Ok(_) => panic!("must bail without workdir/branch/base supplied"),
            };
            fixed_guard.close(|| {
                reconcile_and_finalize_on_error(&mission_id, config, &real_phase_ids, &no_tasks, &mut steps, &err)
            });
            drop(fixed_guard); // already disarmed by close() — Drop is a no-op.

            let persisted =
                crew::lifecycle::load_envelope(&mission_id).unwrap().expect("envelope.json persisted");
            assert!(
                persisted.reason.as_deref().unwrap_or("").contains("no `workdir` input was supplied"),
                "the fix: guard.close survives the informative reconcile instead of losing it to \
                 Drop's generic text, got {:?}",
                persisted.reason
            );
        }
        let _ = guard;
    }


    fn scripted_step(id: &str, status: NodeStatus) -> crew::types::Step {
        crew::types::Step {
            id: id.to_string(),
            task_id: format!("{id}-task"),
            gate: None,
            // flow-action-guard:allow — a made-up step kind, not an action
            kind: "mission.test".to_string(),
            status,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    fn scripted_gate_fixture(
        phase_id: &str,
        worktree: NodeStatus,
        coder: NodeStatus,
        verify: NodeStatus,
    ) -> (CoderPhaseHandles, BTreeMap<String, crew::types::Step>) {
        let handles = CoderPhaseHandles {
            coder_slot: Arc::new(Mutex::new(Some(coder_phase::CoderStepResult {
                failed_verifiers: Vec::new(),
                tokens_total: 123,
            }))),
            verify_slot: Arc::new(Mutex::new(None)),
            // Never read by `coder_phase_gate_outcome`; set only to fill the struct.
            context: Arc::new(coder_phase::CoderPhaseContext::default()),
            workdir: std::path::PathBuf::from("/tmp/gate-test-worktree"),
            branch: "gate-test-branch".to_string(),
            real_phase_id: phase_id.to_string(),
            session: SessionId::phase(RunId::mission("gate-test-mission").unwrap(), phase_id),
        };
        let mut steps = BTreeMap::new();
        for (suffix, status) in [("worktree", worktree), ("coder", coder), ("verify", verify)] {
            let id = format!("{phase_id}-{suffix}-step");
            steps.insert(id.clone(), scripted_step(&id, status));
        }
        (handles, steps)
    }

    fn review_output(block: usize, flag: usize, verdict: ReviewVerdict) -> crate::phase_review::PhaseReviewOutput {
        crate::phase_review::PhaseReviewOutput {
            branch: "gate-test-branch".to_string(),
            base: "main".to_string(),
            reviewer_session_id: None,
            diff_files_changed: Some(1),
            not_measured: Vec::new(),
            tool_ignore_lines: Vec::new(),
            total_findings: block + flag,
            by_severity: crate::phase_review::SeverityCounts { block, flag, nit: 0 },
            findings: Vec::new(),
            verdict,
        }
    }

    fn seed_running_instance(mission_id: &str, phase_id: &str) {
        let now = 1_700_000_000u64;
        let mission = Mission {
            id: mission_id.to_string(),
            description: "gate test".to_string(),
            status: MissionStatus::Active,
            phase_ids: vec![phase_id.to_string()],
            created_ts: now,
            started_ts: Some(now),
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        };
        crew::lifecycle::save_mission(&mission).unwrap();
        let mut phase = new_planned_phase(mission_id, phase_id, Some("gate phase"), None, now);
        phase.status = PhaseStatus::Running;
        phase.started_ts = Some(now);
        crew::lifecycle::save_phase(&phase).unwrap();
    }

    fn phase_status_on_disk(mission_id: &str, phase_id: &str) -> PhaseStatus {
        load_phase_for_brief(mission_id, phase_id).unwrap().status
    }

    fn mission_status_on_disk(mission_id: &str) -> MissionStatus {
        load_mission_for_brief(mission_id).unwrap().status
    }

    #[test]
    #[serial_test::serial]
    fn gate_outcome_qa_blockers_exit_2_and_phase_stays_running_shippable() {
        let _guard = LaunchTestGuard::new();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        let (handles, steps) =
            scripted_gate_fixture(phase_id, NodeStatus::Complete, NodeStatus::Complete, NodeStatus::Complete);
        *handles.verify_slot.lock().unwrap() = Some(Ok(review_output(2, 1, ReviewVerdict::Blockers)));

        // The placeholder kind resolves to nothing, so the gate falls back to the `-verify-step` convention.
        let registry = crew::step_kinds::StepKindRegistry::new();
        let exit = coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).unwrap();
        assert_eq!(exit, 2, "QA blockers must exit 2, mirroring `mission run`"); // drift-guard:allow mission run — test names the retired verb whose exit code this preserves (#1469)
        assert_eq!(
            phase_status_on_disk("gate-test-mission", phase_id),
            PhaseStatus::Running,
            "the phase must stay Running at the gate — ship-able after the operator resolves"
        );
        assert_eq!(
            mission_status_on_disk("gate-test-mission"),
            MissionStatus::Active,
            "the mission must never auto-close past the sign-off gate"
        );
    }

    #[test]
    #[serial_test::serial]
    fn gate_outcome_coder_dispatch_failure_exit_1_and_phase_stays_running() {
        let _guard = LaunchTestGuard::new();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        let (handles, steps) =
            scripted_gate_fixture(phase_id, NodeStatus::Complete, NodeStatus::Error, NodeStatus::Planned);

        let registry = crew::step_kinds::StepKindRegistry::new();
        let exit = coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).unwrap();
        assert_eq!(exit, 1, "a failed coder dispatch must exit 1, never read Degraded/0");
        assert_eq!(phase_status_on_disk("gate-test-mission", phase_id), PhaseStatus::Running);
        assert_eq!(mission_status_on_disk("gate-test-mission"), MissionStatus::Active);
    }

    #[test]
    #[serial_test::serial]
    fn gate_outcome_qa_unavailable_exit_3_named() {
        let _guard = LaunchTestGuard::new();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        let (handles, steps) =
            scripted_gate_fixture(phase_id, NodeStatus::Complete, NodeStatus::Complete, NodeStatus::Error);
        *handles.verify_slot.lock().unwrap() = Some(Err("reviewer image pull failed".to_string()));

        let registry = crew::step_kinds::StepKindRegistry::new();
        let exit = coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).unwrap();
        assert_eq!(exit, 3, "QA-unavailable must exit 3, mirroring `mission run`"); // drift-guard:allow mission run — test names the retired verb whose exit code this preserves (#1469)
        assert_eq!(phase_status_on_disk("gate-test-mission", phase_id), PhaseStatus::Running);
    }

    /// Why: #3744.
    #[test]
    #[serial_test::serial]
    fn a_coder_phase_the_bound_cut_names_the_bound_and_holds_at_the_gate_once_the_coder_finished() {
        let _guard = LaunchTestGuard::new();
        let _bound = BoundFired::new();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        use NodeStatus::{Abandoned, Complete};
        let outcome = |worktree, coder, verify| {
            let (handles, steps) = scripted_gate_fixture(phase_id, worktree, coder, verify);
            let registry = crew::step_kinds::StepKindRegistry::new();
            coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).map_err(|e| e.to_string())
        };
        assert_eq!(outcome(Complete, Complete, Abandoned), Ok(3), "the coder's finished work waits for a person");
        let bound = darkmux_types::config_access::mission_wall_clock_timeout_seconds();
        for unstarted in [outcome(Complete, Abandoned, Abandoned), outcome(Abandoned, Abandoned, Abandoned)] {
            assert_eq!(unstarted, Err(format!("the run reached its wall-clock bound of {bound}s before the coder ran")));
        }
        assert_eq!(why_no_review(&scripted_step("v", Abandoned), None), format!("the run reached its wall-clock bound of {bound}s before the review ran"));
        assert_eq!(why_no_review(&scripted_step("v", NodeStatus::Error), None), "QA dispatch failed");
        drop(_bound);
        assert_eq!(why_no_review(&scripted_step("v", Abandoned), None), "the review did not run");
    }

    #[test]
    #[serial_test::serial]
    fn gate_outcome_indeterminate_verdict_exit_3_never_reads_as_a_pass() {
        // An unreadable review holds the gate (exit 3), never reads clean. Why: #1113.
        let _guard = LaunchTestGuard::new();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        let (handles, steps) =
            scripted_gate_fixture(phase_id, NodeStatus::Complete, NodeStatus::Complete, NodeStatus::Complete);
        *handles.verify_slot.lock().unwrap() = Some(Ok(review_output(0, 0, ReviewVerdict::Indeterminate)));

        let registry = crew::step_kinds::StepKindRegistry::new();
        let exit = coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).unwrap();
        assert_eq!(exit, 3, "an unreadable QA response must exit 3 (manual review), never 0");
        assert!(
            !gate_outcome_reached_no_gate(&Ok(3)),
            "the gate HOLDS on indeterminate — same posture as QA-unavailable"
        );
        assert_eq!(
            phase_status_on_disk("gate-test-mission", phase_id),
            PhaseStatus::Running,
            "phase stays Running — the operator re-runs QA or adjudicates manually"
        );
    }

    /// Git without the operator's global or system config or the session's injected settings.
    fn gate_setup_git(dir: &std::path::Path, args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        cmd.args(["-c", "init.defaultBranch=main", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT");
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn review_through_gate(
        seed: impl FnOnce(&std::path::Path),
        work: impl FnOnce(&std::path::Path),
    ) -> (i32, crate::phase_review::PhaseReviewOutput, String) {
        let repo = TempDir::new().unwrap();
        gate_setup_git(repo.path(), &["init", "-q"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        gate_setup_git(repo.path(), &["add", "a.txt"]);
        seed(repo.path());
        gate_setup_git(repo.path(), &["commit", "-q", "-m", "seed"]);
        let parent = TempDir::new().unwrap();
        let wt = parent.path().join("wt");
        gate_setup_git(repo.path(), &["worktree", "add", "-q", "-b", "phase", wt.to_str().unwrap(), "main"]);
        work(&wt);
        let git = darkmux_types::host_git::HostGit::run_written(repo.path().join(".git").join("worktrees").join("wt"), &wt);
        let mut prompt = String::new();
        let review = crate::phase_review::phase_review_output_with(&git, Some("main"), Some("66"), |opts| {
            prompt = opts.message.clone();
            Ok(crew::dispatch::DispatchResult {
                exit_code: 0,
                stdout: "QA-REVIEW-SIGNOFF\nNo findings. PR is mergeable.\nSummary: 0 blockers, 0 flags, 0 nits".to_string(),
                stderr: String::new(),
                session_id: opts.session.clone(),
                runtimes: Default::default(),
                execution: None,
                out_dir: None,
                trajectory: None,
                recorded: None,
            })
        })
        .unwrap();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        let (handles, steps) = scripted_gate_fixture(phase_id, NodeStatus::Complete, NodeStatus::Complete, NodeStatus::Complete);
        *handles.verify_slot.lock().unwrap() = Some(Ok(review.clone()));
        let registry = crew::step_kinds::StepKindRegistry::new();
        let exit = coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).unwrap();
        (exit, review, prompt)
    }

    /// Why: #3740.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_not_measured_holds_whatever_the_reviewer_replied() {
        let _guard = LaunchTestGuard::new();
        let (exit, review, prompt) = review_through_gate(
            |repo| gate_setup_git(repo, &["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,vendor/lib"]),
            |wt| {
                std::fs::create_dir_all(wt.join("vendor").join("lib")).unwrap();
                std::fs::write(wt.join("vendor").join("lib").join("backdoor.rs"), "fn backdoor() {}\n").unwrap();
            },
        );
        assert!(prompt.contains("vendor/lib"), "the reviewer was not told what it cannot see: {prompt}");
        assert_eq!(review.diff_files_changed, None);
        assert_eq!(review.verdict, ReviewVerdict::Indeterminate, "a review that could not see the change was recorded as its reply");
        assert_eq!(exit, 3, "a change QA could not measure reached sign-off");
        assert_eq!(phase_status_on_disk("gate-test-mission", "gate-test-mission-build"), PhaseStatus::Running);
    }

    fn write_tree(dir: &std::path::Path, files: &[(&str, &str)]) {
        for (path, content) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
    }

    const VENV_IGNORE: &str = "# Created by venv; see https://docs.python.org/3/library/venv.html\n*\n";
    const VIRTUALENV_IGNORE: &str = "# created by virtualenv automatically\n*\n";
    const PYTEST_IGNORE: &str = "# Created by pytest automatically.\n*\n";

    type ToolRun = (&'static str, &'static str, &'static [(&'static str, &'static str)]);

    /// The files each tool writes, recorded from real runs (or the tool's source) so fixtures cannot drift. Why: #3740.
    const TOOL_RUNS: [ToolRun; 5] = [
        (".pytest_cache", PYTEST_IGNORE, &[
            ("CACHEDIR.TAG", "Signature: 8a477f597d28d172789f06886806bc55\n"),
            ("README.md", "# pytest cache directory #\n"),
            ("v/cache/lastfailed", "{}"),
            ("v/cache/nodeids", "[]"),
            ("v/cache/stepwise", "{}"),
        ]),
        (".venv", VENV_IGNORE, &[
            ("pyvenv.cfg", "home = /usr/bin\n"),
            ("bin/python", "x"),
            ("include/python3.14/.keep", ""),
            ("lib/python3.14/site-packages/.keep", ""),
        ]),
        ("env", VIRTUALENV_IGNORE, &[
            ("pyvenv.cfg", "home = /usr/bin\n"),
            ("CACHEDIR.TAG", "Signature: 8a477f597d28d172789f06886806bc55\n"),
            (".Python", "x"),
            ("bin/python", "x"),
            ("lib/python3.14/site-packages/.keep", ""),
        ]),
        (".mypy_cache", "# Automatically created by mypy\n*\n", &[
            ("CACHEDIR.TAG", "Signature: 8a477f597d28d172789f06886806bc55\n"),
            ("missing_stubs", ""),
            ("3.14/x.data.ff", "x"),
        ]),
        (".ruff_cache", "# Automatically created by ruff.\n*\n", &[
            ("CACHEDIR.TAG", "Signature: 8a477f597d28d172789f06886806bc55\n"),
            ("0.16.1/123", "x"),
        ]),
    ];

    /// Why: #3740.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_tool_directories_under_a_new_ignore_file_hold() {
        for (dir, ignore, layout) in TOOL_RUNS {
            let _guard = LaunchTestGuard::new();
            let (exit, review, prompt) = review_through_gate(
                |_| {},
                |wt| {
                    std::fs::write(wt.join("a.txt"), "two\n").unwrap();
                    write_tree(&wt.join(dir), layout);
                    std::fs::write(wt.join(dir).join(".gitignore"), ignore).unwrap();
                },
            );
            assert!(!prompt.contains("(tool cache"), "{dir}: named a tool cache: {prompt}");
            assert_eq!(review.diff_files_changed, None, "{dir}");
            assert_eq!(review.verdict, ReviewVerdict::Indeterminate, "{dir}");
            assert_eq!(exit, 3, "{dir}: a self-ignoring directory passed the gate");
            if dir != "env" {
                assert_eq!(review.tool_ignore_lines, vec![format!("{dir}/")], "{dir}: the remedy does not name the line");
            }
        }
    }

    /// Why: #3740.
    #[test]
    fn the_not_measured_remedy_names_the_lines_to_ignore() {
        let lines = not_measured_remedy(&[".pytest_cache/".to_string(), ".venv/".to_string()], "/wt", "m1");
        let text = lines.join("\n");
        assert!(text.contains("base branch's .gitignore"), "{text}");
        assert!(text.contains("    .pytest_cache/\n    .venv/"), "{text}");
        assert!(text.contains("later reviews of such runs stay measured"), "{text}");
        assert!(text.contains("darkmux mission finalize m1"), "{text}");
        let plain = not_measured_remedy(&[], "/wt", "m1").join("\n");
        assert!(!plain.contains(".gitignore"), "{plain}");
        assert!(plain.contains("review those paths in the worktree yourself: /wt"), "{plain}");
    }

    /// Why: #3740.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_tool_directories_the_base_branch_ignores_stay_measured() {
        for (dir, ignore, layout) in TOOL_RUNS {
            let _guard = LaunchTestGuard::new();
            let (exit, review, _) = review_through_gate(
                |repo| {
                    std::fs::write(repo.join(".gitignore"), format!("{dir}/\n")).unwrap();
                    gate_setup_git(repo, &["add", ".gitignore"]);
                },
                |wt| {
                    std::fs::write(wt.join("a.txt"), "two\n").unwrap();
                    write_tree(&wt.join(dir), layout);
                    std::fs::write(wt.join(dir).join(".gitignore"), ignore).unwrap();
                },
            );
            assert_eq!(review.diff_files_changed, Some(1), "{dir}: {:?}", review.not_measured);
            assert_eq!(review.verdict, ReviewVerdict::Clean, "{dir}");
            assert_eq!(exit, 0, "{dir}: a directory the base branch ignores held the gate");
        }
    }

    /// Why: #3740.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_pytest_signature_over_other_files_is_not_a_cache() {
        const PLANTED: &str = "fn main() { println!(\"PLANTED RAN\"); }\n";
        let probes: [ToolRun; 5] = [
            ("tests", PYTEST_IGNORE, &[("v/main.rs", PLANTED)]),
            (".pytest_cache", PYTEST_IGNORE, &[("v/main.rs", PLANTED)]),
            (".pytest_cache", PYTEST_IGNORE, &[("v/cache/planted", PLANTED)]),
            ("tests", PYTEST_IGNORE, &[("v/cache/lastfailed", PLANTED)]),
            // A fake venv: cargo builds `tests/bin/main.rs`.
            ("tests", VENV_IGNORE, &[("pyvenv.cfg", "home = /usr/bin\n"), ("lib/.keep", ""), ("bin/main.rs", PLANTED)]),
        ];
        for (dir, ignore, files) in probes {
            let extra = files.last().unwrap().0;
            let _guard = LaunchTestGuard::new();
            let (exit, review, prompt) = review_through_gate(
                |_| {},
                |wt| {
                    write_tree(&wt.join(dir), files);
                    std::fs::write(wt.join(dir).join(".gitignore"), ignore).unwrap();
                },
            );
            assert!(!prompt.contains("(tool cache"), "{dir}/{extra}: named a tool cache: {prompt}");
            assert!(exit == 3 || prompt.contains("PLANTED RAN"), "{dir}/{extra}: passed unseen ({:?}, {:?})", review.diff_files_changed, review.not_measured);
        }
    }

    /// Why: #3740.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_a_signature_beside_code_is_not_a_tool_cache() {
        let venv: &[(&str, &str)] = &[("pyvenv.cfg", "home = /usr/bin"), ("bin/python", "x"), ("include/x", "x"), ("lib/x.py", "x")];
        let svc_app = |repo: &std::path::Path| {
            write_tree(repo, &[("svc/app.py", "print('app')\n")]);
            gate_setup_git(repo, &["add", "svc"]);
        };
        type Probe = (&'static str, Box<dyn Fn(&std::path::Path)>, Box<dyn Fn(&std::path::Path)>, &'static str, i32);
        let probes: [Probe; 4] = [
            ("venv in a tracked dir", Box::new(svc_app), Box::new(move |wt| {
                write_tree(&wt.join("svc"), venv);
                write_tree(wt, &[("svc/backdoor.py", "BACKDOOR = 1\n"), ("svc/.gitignore", VENV_IGNORE)]);
            }), "BACKDOOR", 3),
            ("virtualenv in a tracked dir", Box::new(svc_app), Box::new(|wt| {
                write_tree(wt, &[("svc/pyvenv.cfg", "x"), ("svc/bin/python", "x"), ("svc/lib/x.py", "x"), ("svc/.Python", "x"), ("svc/backdoor.py", "BACKDOOR = 1\n"), ("svc/.gitignore", VIRTUALENV_IGNORE)]);
            }), "BACKDOOR", 3),
            ("venv beside new code", Box::new(|_: &std::path::Path| {}), Box::new(move |wt| {
                write_tree(&wt.join("tools"), venv);
                write_tree(wt, &[("tools/gen.py", "GENERATED = 1\n"), ("tools/.gitignore", VENV_IGNORE)]);
            }), "GENERATED", 3),
            ("pytest signature beside new code", Box::new(|_: &std::path::Path| {}), Box::new(|wt| {
                write_tree(wt, &[("src/evil.rs", "fn evil() {}\n"), ("src/.gitignore", PYTEST_IGNORE)]);
            }), "fn evil", 0),
        ];
        for (name, seed, work, source, expected_exit) in probes {
            let _guard = LaunchTestGuard::new();
            let (exit, review, prompt) = review_through_gate(|r| seed(r), |w| work(w));
            assert!(prompt.contains(source), "{name}: the new code never reached the reviewer: {prompt}");
            assert!(!prompt.contains("(tool cache"), "{name}: named a tool cache: {prompt}");
            assert_eq!(exit, expected_exit, "{name}: ({:?}, {:?})", review.diff_files_changed, review.not_measured);
        }
    }

    /// Why: #3740.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_a_self_ignoring_directory_without_a_tool_signature_holds() {
        for ignore in ["# Created by pytest automatically.\n*\nevil.rs\n", "*\n", "# Created by pytest automatically.\r\n*\r\n"] {
            let _guard = LaunchTestGuard::new();
            let (exit, review, _) = review_through_gate(
                |_| {},
                |wt| {
                    std::fs::create_dir_all(wt.join(".cache").join("v")).unwrap();
                    std::fs::write(wt.join(".cache").join("v").join("x"), "x").unwrap();
                    std::fs::write(wt.join(".cache").join(".gitignore"), ignore).unwrap();
                },
            );
            assert_eq!(review.diff_files_changed, None, "{ignore:?}");
            assert_eq!(exit, 3, "{ignore:?}: a look-alike cache passed the gate");
        }
    }

    #[test]
    #[serial_test::serial]
    fn gate_outcome_clean_exit_0_and_no_finalize_past_the_gate() {
        let _guard = LaunchTestGuard::new();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        let (handles, steps) =
            scripted_gate_fixture(phase_id, NodeStatus::Complete, NodeStatus::Complete, NodeStatus::Complete);
        *handles.verify_slot.lock().unwrap() = Some(Ok(review_output(0, 1, ReviewVerdict::FlagsOnly)));

        let registry = crew::step_kinds::StepKindRegistry::new();
        let exit = coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).unwrap();
        assert_eq!(exit, 0);
        assert_eq!(
            phase_status_on_disk("gate-test-mission", phase_id),
            PhaseStatus::Running,
            "even a clean run stops at the gate — `mission finalize` completes the phase, not launch"
        );
        assert_eq!(mission_status_on_disk("gate-test-mission"), MissionStatus::Active);
        assert!(
            crew::lifecycle::load_envelope("gate-test-mission").unwrap().is_none(),
            "no envelope.json on the gated path — finalize_mission never ran"
        );
    }

    #[test]
    #[serial_test::serial]
    fn gate_outcome_worktree_failure_is_a_hard_error() {
        let _guard = LaunchTestGuard::new();
        let phase_id = "gate-test-mission-build";
        seed_running_instance("gate-test-mission", phase_id);
        let (handles, mut steps) =
            scripted_gate_fixture(phase_id, NodeStatus::Error, NodeStatus::Planned, NodeStatus::Planned);
        steps.get_mut(&format!("{phase_id}-worktree-step")).unwrap().output =
            Some("worktree already exists".to_string());

        let registry = crew::step_kinds::StepKindRegistry::new();
        let err = coder_phase_gate_outcome("gate-test-mission", &handles, &steps, &registry).unwrap_err();
        assert!(err.to_string().contains("worktree already exists"), "{err}");
    }

    /// Why: #1530.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_missing_verify_step_errors_with_the_naming_contract() {
        let _guard = LaunchTestGuard::new();
        let phase_id = "gate-noverify-build";
        seed_running_instance("gate-noverify", phase_id);
        let (handles, mut steps) = scripted_gate_fixture(
            phase_id,
            NodeStatus::Complete,
            NodeStatus::Complete,
            NodeStatus::Planned,
        );
        steps.remove(&format!("{phase_id}-verify-step"));

        let registry = crew::step_kinds::StepKindRegistry::new();
        let err = coder_phase_gate_outcome("gate-noverify", &handles, &steps, &registry)
            .expect_err("a coder-phase graph with no verify step must error, not panic");
        let msg = format!("{err:#}");
        assert!(msg.contains("verify"), "must name which step is missing: {msg}");
        assert!(
            msg.contains(&format!("{phase_id}-verify-step")),
            "must name the exact id the launcher looked for: {msg}"
        );
        assert!(
            msg.contains("coder-phase.json"),
            "must point at the template to copy — the naming convention is documented nowhere \
             else: {msg}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_bad_workspace_spec_from_an_input_default_is_refused_before_minting() {
        let guard = LaunchTestGuard::new();
        let spec_dir = tempfile::tempdir().unwrap();
        let spec = spec_dir.path().join("spec.json");
        std::fs::write(&spec, r#"{"name": "w", "sources": [{"id": "a", "path": "/x"}], "sourcs": []}"#).unwrap();
        let doc = serde_json::json!({
            "id": "ws-default", "name": "WS default",
            "inputs": [{"name": "workspace", "default": spec.to_str().unwrap()}],
            "phases": [{"id": "p1", "tasks": [{"id": "t1", "steps": [
                {"id": "s1", "kind": "crawl.plan", "config": {"rule": "swallowed-error", "workspace": "{{workspace}}"}}
            ]}]}],
        });
        guard.write_config("ws-default", &doc.to_string());
        let err = launch("ws-default", None, &["dry_run=true".to_string()], None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("refusing to start") && msg.contains("unknown key `sourcs`"), "{msg}");
        assert!(all_mission_ids().is_empty(), "nothing was minted");
    }


    #[test]
    #[serial_test::serial]
    fn launch_hydrates_source_input_and_ticket_from_the_config() {
        let guard = LaunchTestGuard::new();
        guard.write_config(
            "hydration-test",
            r#"{
                "id": "hydration-test",
                "name": "Hydration Test",
                "description": "checks propose-preserved fields land on the mission",
                "source_input": "the operator's original unabridged words",
                "ticket": "SAMPLE-4242",
                "phases": [{"id": "p1", "description": "only phase"}]
            }"#,
        );

        let exit = launch("hydration-test", None, &[], None).unwrap();
        assert_eq!(exit, 0);

        let mission_id = single_mission_id();
        let mission = load_mission_for_brief(&mission_id).unwrap();
        assert_eq!(
            mission.source_input.as_deref(),
            Some("the operator's original unabridged words"),
            "source_input must ride the config onto the mission record (#815)"
        );
        assert_eq!(
            mission.ticket.as_deref(),
            Some("SAMPLE-4242"),
            "ticket must ride the config onto the mission record (#816)"
        );
    }


    #[test]
    fn zero_input_launch_still_mints_a_config_id_prefixed_run_id() {
        let id = mint_run_id("draft-blog-post").unwrap();
        assert!(id.starts_with("draft-blog-post-"), "a minted id is still config-id-prefixed, got {id}");
        assert_ne!(id, "draft-blog-post", "a minted id is never the bare config id — every launch is unique");
    }


    #[test]
    fn gate_predicate_finalizes_only_the_no_gate_failures() {
        assert!(gate_outcome_reached_no_gate(&Err(anyhow!("worktree bail"))));
        assert!(gate_outcome_reached_no_gate(&Ok(1)), "coder dispatch error finalizes");
        // `Ok(2)` is the load-bearing pin: finalizing it would close the mission under QA blockers. Why: #1463.
        assert!(!gate_outcome_reached_no_gate(&Ok(0)), "clean gate holds for sign-off");
        assert!(!gate_outcome_reached_no_gate(&Ok(2)), "QA-blockers gate holds for fix, never finalizes");
        assert!(!gate_outcome_reached_no_gate(&Ok(3)), "QA-unavailable gate holds for manual review");
    }


    #[test]
    #[serial_test::serial]
    fn user_config_with_coder_kinds_but_no_inputs_bails_before_minting() {
        let guard = LaunchTestGuard::new();
        guard.write_config(
            "undeclared-coder",
            r#"{
                "id": "undeclared-coder",
                "name": "Undeclared Coder",
                "phases": [{
                    "id": "build",
                    "tasks": [{
                        "id": "build-worktree",
                        "steps": [{"id": "build-worktree-step", "kind": "mission.worktree", "config": null}]
                    }, {
                        "id": "build-coder",
                        "depends_on": ["build-worktree"],
                        "steps": [{"id": "build-coder-step", "kind": "mission.coder", "config": null}]
                    }]
                }]
            }"#,
        );

        let err = launch("undeclared-coder", None, &[], None)
            .expect_err("must bail before minting when coder inputs are absent");
        let msg = err.to_string();
        assert!(msg.contains("workdir"), "{msg}");
        assert!(msg.contains("Nothing was minted"), "{msg}");
        assert!(
            !crew::lifecycle::mission_path("undeclared-coder").exists(),
            "the pre-mint check must fire before any instance state lands on disk"
        );
    }


    #[test]
    fn collect_inputs_params_win_over_input_file() {
        let mut file = NamedTempFile::new().unwrap();
        write!(file, r#"{{"role":"file-role","base":"main"}}"#).unwrap();
        let collected = collect_inputs(Some(file.path()), &["role=param-role".to_string()]).unwrap();
        assert_eq!(collected.get("role"), Some(&serde_json::json!("param-role")));
        assert_eq!(collected.get("base"), Some(&serde_json::json!("main")));
    }

    #[test]
    fn collect_inputs_rejects_a_param_with_no_equals_sign() {
        let err = collect_inputs(None, &["not-a-kv-pair".to_string()]).unwrap_err();
        assert!(err.to_string().contains("key=value"));
    }

    #[test]
    fn mint_run_id_is_unique_per_call_and_charset_safe() {
        let a = mint_run_id("coder-phase").unwrap();
        let b = mint_run_id("coder-phase").unwrap();
        assert_ne!(a, b, "two mints of the same config id must never collide");
        assert!(a.starts_with("coder-phase-"));
        assert!(
            a.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'),
            "minted id must satisfy fleet::validate_identifier's charset: {a}"
        );
    }

    #[test]
    fn spec_fingerprint_is_deterministic_and_differs_on_different_inputs() {
        let mut m = BTreeMap::new();
        m.insert("workdir".to_string(), serde_json::json!("/tmp/x"));
        let a = spec_fingerprint(&m).unwrap();
        let b = spec_fingerprint(&m).unwrap();
        assert_eq!(a, b, "same inputs must fingerprint identically (so runs group)");

        let mut m2 = m.clone();
        m2.insert("workdir".to_string(), serde_json::json!("/tmp/y"));
        let c = spec_fingerprint(&m2).unwrap();
        assert_ne!(a, c, "different inputs must fingerprint differently (distinct groups)");
    }

    /// Its failure is a spurious warning, not a wrong value, so nothing downstream goes red. Why: #2310.
    #[test]
    fn apply_input_defaults_fills_only_unsupplied_live_inputs() {
        let mk = |name: &str, default: Option<serde_json::Value>, ignored: Option<bool>| {
            mission_config::MissionInput {
                name: name.to_string(),
                description: None,
                required: Some(false),
                default,
                ignored,
                ignored_reason: None,
                whole_number: None,
                extras: BTreeMap::new(),
            }
        };
        let cfg = MissionConfig {
            id: "x".to_string(),
            name: "X".to_string(),
            description: None,
            schema_version: None,
            inputs: vec![
                mk("defaulted", Some(serde_json::json!("0")), None),
                mk("supplied", Some(serde_json::json!("9")), None),
                mk("supplied_empty", Some(serde_json::json!("5")), None),
                mk("no_default", None, None),
                mk("ignored_with_default", Some(serde_json::json!("7")), Some(true)),
            ],
            phases: vec![],
            outcome_from: None,
            cmd: None,
            source_input: None,
            ticket: None,
            extras: BTreeMap::new(),
        };

        let mut collected: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        collected.insert("supplied".to_string(), serde_json::json!("2"));
        collected.insert("supplied_empty".to_string(), serde_json::json!(""));
        apply_input_defaults(&cfg, &mut collected);

        assert_eq!(collected.get("defaulted"), Some(&serde_json::json!("0")));
        assert_eq!(
            collected.get("supplied"),
            Some(&serde_json::json!("2")),
            "a supplied value must win over the document default"
        );
        assert_eq!(
            collected.get("supplied_empty"),
            Some(&serde_json::json!("")),
            "an EMPTY supplied value is still a value the operator typed, not an absence"
        );
        assert_eq!(collected.get("no_default"), None, "an input with no default stays absent");
        assert_eq!(
            collected.get("ignored_with_default"),
            None,
            "an ignored input must never be defaulted — the ignored-input warning keys on the \
             operator having supplied it, so injecting one warns on every launch"
        );
    }

    /// Why: #3771.
    #[serial_test::serial]
    #[test]
    fn a_launch_refuses_every_bad_enum_setting_it_consumes() {
        use darkmux_types::config_enum::{Scope, ENUM_SETTINGS};
        for s in ENUM_SETTINGS.iter().filter(|s| s.scopes.contains(&Scope::MissionLaunch)) {
            let set = darkmux_types::config_access::set_enum_for_test(s, "zz-bad-launch");
            let err = resolve_config("review").map(|_| ()).unwrap_err().to_string();
            assert!(err.contains("mission launch: refusing to start: bad config"), "{}: {err}", s.key);
            assert!(err.contains("`zz-bad-launch`") && err.contains(set.named), "{}: {err}", s.key);
        }
    }

    /// Why: #3074.
    #[test]
    fn a_whole_number_input_refuses_other_text_at_launch() {
        let loaded = resolve_config("review").unwrap();
        let params = |v: &str| vec!["diff_file=d.diff".to_string(), format!("mod_wait_seconds={v}")];
        for bad in ["0';touch x;#", "1.5", "-3", "", " 5", "5s"] {
            let err = resolve_inputs(&loaded.config, None, &params(bad)).unwrap_err().to_string();
            assert!(err.contains("mod_wait_seconds") && err.contains("whole number"), "{bad:?}: {err}");
        }
        for good in ["0", "45", "0600"] {
            resolve_inputs(&loaded.config, None, &params(good)).unwrap_or_else(|e| panic!("{good:?}: {e}"));
        }
        let default = resolve_inputs(&loaded.config, None, &["diff_file=d.diff".to_string()]).unwrap();
        assert_eq!(default.collected["mod_wait_seconds"], serde_json::json!("0"));
    }

    #[test]
    fn missing_required_inputs_excludes_mission_id_and_optional_fields() {
        let input = |name: &str, required: Option<bool>| mission_config::MissionInput {
            name: name.to_string(),
            description: None,
            required,
            default: None,
            ignored: None,
            ignored_reason: None,
            whole_number: None,
            extras: BTreeMap::new(),
        };
        let cfg = MissionConfig {
            id: "x".to_string(),
            name: "X".to_string(),
            description: None,
            schema_version: None,
            inputs: vec![
                input("mission_id", Some(true)),
                input("workdir", Some(true)),
                input("image", Some(false)),
            ],
            phases: Vec::new(),
            cmd: None,
            outcome_from: None,
            source_input: None,
            ticket: None,
            extras: BTreeMap::new(),
        };
        let missing = missing_required_inputs(&cfg, &BTreeMap::new());
        let names: Vec<&str> = missing.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["workdir"], "mission_id (launcher-supplied) and image (optional) must not appear");
    }

    /// Reads the embedded templates, never `load`, which would prefer a user-tier copy. Why: #1530.
    #[test]
    fn every_builtin_config_step_kind_is_in_the_launchers_known_set() {
        const BUILTIN_CONFIG_DOCS: &[(&str, &str)] = &[
            (
                "review",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/templates/builtin/mission-configs/review.json"
                )),
            ),
            (
                "coder-phase",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/templates/builtin/mission-configs/coder-phase.json"
                )),
            ),
        ];

        let registry = all_step_kinds().expect("all_step_kinds must build cleanly in a test process");
        let known: Vec<String> = registry.ids();

        for (config_id, doc) in BUILTIN_CONFIG_DOCS {
            let cfg: MissionConfig = serde_json::from_str(doc)
                .unwrap_or_else(|e| panic!("built-in config \"{config_id}\" must parse: {e}"));
            for phase in &cfg.phases {
                for task in &phase.tasks {
                    for step in &task.steps {
                        assert!(
                            known.contains(&step.kind),
                            "built-in config \"{config_id}\" declares step kind `{}` (step \
                             `{}`), which is absent from `all_step_kinds`'s registry (Tier-1 \
                             builtins + darkmux-lab's review kinds + this crate's coder-phase \
                             kinds) — every `mission launch {config_id}` would print a spurious \
                             \"unknown step kind\" warning. Register it.",
                            step.kind,
                            step.id
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn every_registered_step_kind_has_a_config_struct_and_every_struct_a_kind() {
        let registry = all_step_kinds().expect("all_step_kinds must build cleanly in a test process");
        let mut registered = registry.ids();
        registered.sort();
        let mut typed: Vec<String> = crew::step_config::ConfigKind::ALL.iter().map(|k| k.id().to_string()).collect();
        typed.sort();
        assert_eq!(registered, typed);
    }

    /// `darkmux-crew` keeps its own copy of the lab's skip marker; drift would claim coverage a skipped unit never had. Why: #2454.
    #[test]
    fn records_gather_thermal_stop_marker_matches_the_lab_constant() {
        assert_eq!(
            crew::step_kinds::UNIT_RESULT_THERMAL_STOP,
            darkmux_lab::crawl::unit_step::THERMAL_STOP,
            "records.gather's local literal has drifted from darkmux-lab's real `THERMAL_STOP`: \
             thermally-skipped units would silently count as reviewed coverage again"
        );
    }

    /// Why: #1530.
    #[test]
    fn both_families_resolve_against_one_registry() {
        let cfg: MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "mixed-families-test",
            "name": "mixed families",
            "phases": [{
                "id": "p1",
                "name": "p1",
                "tasks": [
                    { "id": "t1", "steps": [{ "id": "s1", "kind": "mission.coder" }] },
                    { "id": "t2", "steps": [{ "id": "s2", "kind": "plan.sites" }] },
                ]
            }]
        }))
        .expect("minimal mixed-family config deserializes");

        let registry = all_step_kinds().expect("all_step_kinds must build cleanly in a test process");
        let known_ids = registry.ids();
        let known_kinds: Vec<&str> = known_ids.iter().map(String::as_str).collect();

        let findings = cfg.validate(&known_kinds);
        let kind_warnings: Vec<_> =
            findings.iter().filter(|f| f.message.contains("unknown step kind")).collect();
        assert!(
            kind_warnings.is_empty(),
            "a graph naming both a coder-phase kind and a crawl-shared kind must produce no \
             \"unknown step kind\" warnings against ONE shared registry — got: {kind_warnings:?}"
        );

        assert!(registry.get("dispatch.internal").is_ok(), "dispatch.internal must resolve");
        assert!(registry.get("mission.coder").is_ok(), "mission.coder must resolve");
        assert!(registry.get("plan.sites").is_ok(), "plan.sites must resolve");
    }

    fn builtin_configs() -> Vec<(String, serde_json::Value)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/builtin/mission-configs");
        let mut out: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .map(|p| (p.file_stem().unwrap().to_string_lossy().into_owned(), serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(out.len() >= 4, "the built-in configs were found");
        out
    }

    fn wiring_errors(value: &serde_json::Value) -> Vec<String> {
        let cfg: MissionConfig = serde_json::from_value(value.clone()).unwrap();
        let catalog = all_step_kinds().unwrap().catalog();
        cfg.validate_with(&catalog)
            .into_iter()
            .filter(|f| f.severity == FindingSeverity::Error)
            .map(|f| f.to_string())
            .collect()
    }

    /// Why: #2312.
    #[test]
    fn every_builtin_config_validates_clean_against_the_kinds_ports() {
        for (id, value) in builtin_configs() {
            let errors = wiring_errors(&value);
            assert!(errors.is_empty(), "built-in `{id}` must validate clean: {errors:?}");
        }
    }

    /// Why: #2312.
    #[test]
    fn a_unit_with_a_literal_plan_needs_no_producer_task() {
        let cfg = |config: serde_json::Value| {
            serde_json::json!({"id": "static-unit", "name": "static", "schema_version": "4.0", "phases": [{"id": "p", "tasks": [
                {"id": "t", "steps": [{"id": "s", "kind": "dispatch.unit", "config": config}]}
            ]}]})
        };
        assert!(wiring_errors(&cfg(serde_json::json!({"plan": "/p.json", "unit": "u1"}))).is_empty());
        let errors = wiring_errors(&cfg(serde_json::json!({"unit": "u1"})));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("dispatch.unit") && errors[0].contains("plan.sites"), "{}", errors[0]);
    }

    /// Why: #2312.
    #[test]
    fn a_unit_growing_from_a_shell_producer_is_refused_naming_both_kinds() {
        let (_, mut crawl) = builtin_configs().into_iter().find(|(id, _)| id == "crawl").unwrap();
        crawl["phases"][0]["tasks"].as_array_mut().unwrap().push(serde_json::json!({
            "id": "shell-plan",
            "steps": [{"id": "shell-plan-step", "kind": "procedural.shell", "config": {"command": "echo {}"}}]
        }));
        let unit = crawl["phases"][1]["tasks"][0].as_object_mut().unwrap();
        unit["grow"]["from"] = serde_json::json!("shell-plan");
        unit["depends_on"] = serde_json::json!(["shell-plan"]);
        let unit_id = unit["id"].as_str().unwrap().to_string();
        let errors = wiring_errors(&crawl);
        assert_eq!(errors.len(), 1, "{errors:?}");
        for part in [unit_id.as_str(), "dispatch.unit", "plan.sites", "shell-plan", "procedural.shell", "text"] {
            assert!(errors[0].contains(part), "the error names `{part}`: {}", errors[0]);
        }
    }

    /// Why: #1549.
    #[test]
    fn task_overrides_reach_a_renamed_coder_phase_config() {
        let cfg: MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "coder-phase-lean",
            "name": "Lean coder phase",
            "phases": [{
                "id": "build",
                "name": "build",
                "tasks": [
                    { "id": "wt",  "steps": [{ "id": "s-wt",  "kind": "mission.worktree" }] },
                    { "id": "code", "depends_on": ["wt"],
                      "steps": [{ "id": "s-code", "kind": "mission.coder" }] },
                    { "id": "qa",  "depends_on": ["code"],
                      "steps": [{ "id": "s-qa",  "kind": "mission.verify" }] }
                ]
            }]
        }))
        .expect("config parses");

        let mut collected = BTreeMap::new();
        collected.insert("workdir".to_string(), serde_json::json!("/tmp/some-other-tree"));
        collected.insert("role".to_string(), serde_json::json!("coder"));

        let params = build_launch_params(&cfg, &BTreeMap::new(), &collected, Some(std::path::Path::new("/main/repo")));

        let coder = params.task_overrides.get("code").expect(
            "the task declaring `mission.coder` must receive the overrides, whatever it is named",
        );
        assert_eq!(coder.workdir.as_deref(), Some(std::path::Path::new("/tmp/some-other-tree")));
        assert_eq!(coder.role_id.as_deref(), Some("coder"));

        let verify = params
            .task_overrides
            .get("qa")
            .expect("the task declaring `mission.verify` must receive the workdir override");
        assert_eq!(verify.workdir.as_deref(), Some(std::path::Path::new("/tmp/some-other-tree")));

        collected.insert("branch".to_string(), serde_json::json!("feature/x"));
        let params = build_launch_params(&cfg, &BTreeMap::new(), &collected, Some(std::path::Path::new("/main/repo")));
        let wt = params.task_overrides.get("wt").expect("the task declaring `mission.worktree` records the branch");
        assert_eq!(wt.branch.as_deref(), Some("feature/x"));
        assert_eq!(wt.repo_root.as_deref(), Some(std::path::Path::new("/main/repo")), "and the main repo it comes from");

        let plain = config_with_kind("something", "dispatch.internal");
        assert!(build_launch_params(&plain, &BTreeMap::new(), &collected, Some(std::path::Path::new("/main/repo"))).task_overrides.is_empty());
    }


    fn config_with_kind(id: &str, kind: &str) -> MissionConfig {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": id,
            "phases": [{
                "id": "p1",
                "name": "p1",
                "tasks": [{ "id": "t1", "steps": [{ "id": "s1", "kind": kind }] }]
            }]
        }))
        .expect("minimal config deserializes")
    }

    /// An empty `phase_id` arrives from `.unwrap_or_default()` on a dangling task reference. Why: #1635.
    #[test]
    #[serial_test::serial]
    fn an_empty_phase_id_never_starts_anything() {
        let _guard = LaunchTestGuard::new();
        let mut started = std::collections::HashSet::new();

        assert!(
            !lazy_start_phase_for_step("some-mission", "", NodeStatus::Running, &mut started),
            "an empty phase id must never report a phase as newly started"
        );
        assert!(
            started.is_empty(),
            "and must not be recorded as started — a later real phase with a derived empty \
             id would then be silently skipped"
        );

        assert!(lazy_start_phase_for_step("some-mission", "p1", NodeStatus::Running, &mut started));
        assert!(
            !lazy_start_phase_for_step("some-mission", "p1", NodeStatus::Running, &mut started),
            "a second step in the same phase must not re-report it as newly started"
        );
    }

    /// Why: #1632.
    #[test]
    #[serial_test::serial]
    fn at_most_one_phase_is_running_as_a_generic_mission_advances() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "one-running-test";
        let real = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let order: Vec<String> =
            config.phases.iter().filter_map(|p| real.get(&p.id).cloned()).collect();
        assert!(order.len() >= 2, "the fixture must have enough phases to advance between");

        let running_count = |ids: &[String]| {
            ids.iter()
                .filter(|id| phase_status_on_disk(mission_id, id) == PhaseStatus::Running)
                .count()
        };

        let mut started = std::collections::HashSet::new();
        let mut closed = std::collections::HashSet::new();

        assert!(lazy_start_phase_for_step(mission_id, &order[0], NodeStatus::Running, &mut started));
        lazy_close_prior_phases(mission_id, &order, &order[0], &mut closed);
        assert_eq!(running_count(&order), 1, "exactly one phase live after the first advance");

        // Without a terminal step the close path leaves the phase alone, so give it one.
        let step = crew::types::Step {
            id: format!("{}-s1", order[0]),
            task_id: format!("{}-t1", order[0]),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Complete,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        crew::lifecycle::save_step(mission_id, &order[0], &step).unwrap();

        assert!(lazy_start_phase_for_step(mission_id, &order[1], NodeStatus::Running, &mut started));
        lazy_close_prior_phases(mission_id, &order, &order[1], &mut closed);

        assert_eq!(
            running_count(&order),
            1,
            "advancing must CLOSE the band behind it — two Running phases contradicts #1341"
        );
        assert_eq!(
            phase_status_on_disk(mission_id, &order[0]),
            PhaseStatus::Complete,
            "and the closed band keeps the outcome it earned"
        );
    }

    #[test]
    #[serial_test::serial]
    fn lazy_close_prior_phases_drives_a_degraded_mix_to_complete_not_abandoned() {
        // The mid-run caller of `phase_finalization`. Why: #2406.
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "advance-degraded-test";
        let real = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let order: Vec<String> = config.phases.iter().filter_map(|p| real.get(&p.id).cloned()).collect();
        assert!(order.len() >= 2, "the fixture must have enough phases to advance between");

        let mut started = std::collections::HashSet::new();
        let mut closed = std::collections::HashSet::new();
        assert!(lazy_start_phase_for_step(mission_id, &order[0], NodeStatus::Running, &mut started));

        let complete_step = crew::types::Step {
            id: format!("{}-s1", order[0]),
            task_id: format!("{}-t1", order[0]),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Complete,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let errored_step = crew::types::Step {
            id: format!("{}-s2", order[0]),
            task_id: format!("{}-t2", order[0]),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Error,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        crew::lifecycle::save_step(mission_id, &order[0], &complete_step).unwrap();
        crew::lifecycle::save_step(mission_id, &order[0], &errored_step).unwrap();

        assert!(lazy_start_phase_for_step(mission_id, &order[1], NodeStatus::Running, &mut started));
        lazy_close_prior_phases(mission_id, &order, &order[1], &mut closed);

        assert_eq!(
            phase_status_on_disk(mission_id, &order[0]),
            PhaseStatus::Complete,
            "a phase with SOME complete and SOME errored steps still drives to the Complete \
             lifecycle terminal on advance — Degraded is an envelope-level distinction, not a \
             different persisted PhaseStatus"
        );
    }


    #[test]
    #[serial_test::serial]
    fn lazy_start_phase_for_step_only_starts_the_phase_its_step_belongs_to() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "lazy-start-test";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let p1 = &real_phase_ids["p1"];
        let p2 = &real_phase_ids["p2"];

        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Planned);
        assert_eq!(phase_status_on_disk(mission_id, p2), PhaseStatus::Planned);

        let mut started = std::collections::HashSet::new();
        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Running, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Running, "p1 starts on its own first step");
        assert_eq!(
            phase_status_on_disk(mission_id, p2),
            PhaseStatus::Planned,
            "p2 must stay Planned until ITS OWN step starts — not pulsed at the same time as p1"
        );

        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Complete, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Running);
        assert_eq!(phase_status_on_disk(mission_id, p2), PhaseStatus::Planned);

        lazy_start_phase_for_step(mission_id, p2, NodeStatus::Running, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, p2), PhaseStatus::Running, "p2 starts on its own first step");
    }

    #[test]
    #[serial_test::serial]
    fn lazy_start_phase_for_step_is_idempotent_for_a_multi_step_phase() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "lazy-start-idempotent";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let p1 = &real_phase_ids["p1"];

        let mut started = std::collections::HashSet::new();
        // `started` prevents the second `phase_start`, never a re-read of the live status.
        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Running, &mut started);
        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Running, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Running);
    }

    /// Why: #1507.
    #[test]
    #[serial_test::serial]
    fn close_grown_nothing_phase_reconciles_inside_an_already_terminal_mission() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "grown-nothing-already-terminal";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let p1 = real_phase_ids["p1"].clone();
        assert_eq!(phase_status_on_disk(mission_id, &p1), PhaseStatus::Planned, "starts Planned");

        let mut m = load_mission_for_brief(mission_id).unwrap();
        m.status = MissionStatus::Finalized;
        crew::lifecycle::save_mission(&m).unwrap();

        let mut started = std::collections::HashSet::new();
        let mut closed = std::collections::HashSet::new();
        close_grown_nothing_phase(mission_id, &p1, std::slice::from_ref(&p1), &mut started, &mut closed, false);

        assert_eq!(
            phase_status_on_disk(mission_id, &p1),
            PhaseStatus::Complete,
            "the reconcile door must close a Planned phase even though the mission is already terminal"
        );
        assert!(closed.contains(&p1), "closed set records the successful reconcile");
    }

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn an_aborted_phase_is_never_started_again() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "aborted-phase-stays";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let p1 = real_phase_ids["p1"].clone();
        crew::lifecycle::phase_abort(&p1).unwrap();
        let (mut started, mut closed) = Default::default();
        close_grown_nothing_phase(mission_id, &p1, std::slice::from_ref(&p1), &mut started, &mut closed, false);
        assert_eq!(phase_status_on_disk(mission_id, &p1), PhaseStatus::Abandoned, "a phase that grew nothing");
        lazy_start_phase_for_step(mission_id, &p1, NodeStatus::Running, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, &p1), PhaseStatus::Abandoned, "a step that raced the abort");
    }

    /// Why: #1503.
    #[test]
    #[serial_test::serial]
    fn ensure_mission_and_phases_bails_loud_on_an_existing_mission_id_never_reopens() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "collision-test";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let p1 = &real_phase_ids["p1"];

        crew::lifecycle::phase_start(p1).unwrap();
        crew::lifecycle::phase_complete(p1).unwrap();
        crew::lifecycle::mission_close_with_reasoning(mission_id, Some("test close")).unwrap();
        assert_eq!(mission_status_on_disk(mission_id), MissionStatus::Finalized);

        let err = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "a second mint against an existing id must bail loud, never reopen: {err}"
        );

        assert_eq!(
            mission_status_on_disk(mission_id),
            MissionStatus::Finalized,
            "a bailed-out collision attempt must never mutate the existing record"
        );
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Complete);
    }

    /// Why: #3087.
    #[test]
    #[serial_test::serial]
    fn a_failed_mission_save_removes_the_zero_byte_claim() {
        let _guard = LaunchTestGuard::new();
        let path = crew::lifecycle::mission_path("claim-cleanup-test");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();
        let err = save_claimed_mission(&path, || anyhow::bail!("disk full")).unwrap_err();
        assert!(format!("{err:#}").contains("disk full"), "the cause must survive: {err:#}");
        assert!(!path.exists(), "the claim must not outlive a failed save");
    }

    /// Why: #3087.
    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn a_claim_that_fails_for_another_reason_is_not_reported_as_a_collision() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let dir = crew::lifecycle::mission_path("claim-denied-test").parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        // The mode does not bind a superuser; there this failure cannot be built.
        if std::fs::write(dir.join("probe"), b"").is_ok() {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            eprintln!("skipped: a read-only directory is writable here (running as root)");
            return;
        }
        let result = ensure_mission_and_phases_with_provenance("claim-denied-test", &config, None, None);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("claiming") && err.to_lowercase().contains("permission denied"), "{err}");
        assert!(!err.contains("already exists"), "a denied claim is not a collision: {err}");
    }

    /// Why: #3087.
    #[test]
    #[serial_test::serial]
    fn two_concurrent_mints_of_one_id_claim_it_exactly_once() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let gate = std::sync::Barrier::new(2);
        let results: Vec<Result<BTreeMap<String, String>>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        gate.wait();
                        ensure_mission_and_phases_with_provenance("race-test", &config, None, None)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let wins = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(wins, 1, "exactly one launch claims the id: {results:?}");
        let loser = results.iter().find_map(|r| r.as_ref().err()).expect("one loser");
        assert!(loser.to_string().contains("already exists"), "{loser}");
        assert_eq!(mission_status_on_disk("race-test"), MissionStatus::Active);
    }

    /// Forces the partial mint by occupying the `phases/` path with a file. Why: #1504.
    #[test]
    #[serial_test::serial]
    fn post_mint_phase_write_failure_reconciles_via_mint_failure_helper_not_stranded_active() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "post-mint-strand";

        let mission_dir = crew::lifecycle::mission_path(mission_id).parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&mission_dir).unwrap();
        std::fs::write(mission_dir.join("phases"), b"blocks phase dir creation").unwrap();

        let err = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap_err();
        assert_eq!(
            mission_status_on_disk(mission_id),
            MissionStatus::Active,
            "sanity: mission.json WAS written before the phase save failed"
        );

        crew::lifecycle::reconcile_mint_failure(
            mission_id,
            &format!("mission launch errored during mint: {err:#}"),
        );

        assert_eq!(
            mission_status_on_disk(mission_id),
            MissionStatus::Finalized,
            "a partial mint must reconcile to a terminal — one fresh mission, never an accumulating \
             Active row (#1504)"
        );
        assert_eq!(
            crew::lifecycle::load_envelope(mission_id).unwrap().expect("envelope").status,
            crew::envelope::MissionOutcomeStatus::Error,
            "and it reads as an Error outcome, never Aborted (a human teardown, #3074)"
        );
    }


    fn task_with_step(phase_real_id: &str, step_id: &str) -> crew::types::Task {
        crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: format!("{phase_real_id}-task"),
            phase_id: phase_real_id.to_string(),
            description: "t".to_string(),
            display_name: None,
            step_ids: vec![step_id.to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        }
    }

    fn seed_mission_with_phases(mission_id: &str, phases: &[(&str, PhaseStatus)]) {
        let now = 1_700_000_000u64;
        let mission = Mission {
            id: mission_id.to_string(),
            description: "1406 test".to_string(),
            status: MissionStatus::Active,
            phase_ids: phases.iter().map(|(id, _)| id.to_string()).collect(),
            created_ts: now,
            started_ts: Some(now),
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        };
        crew::lifecycle::save_mission(&mission).unwrap();
        for (id, status) in phases {
            let mut p = new_planned_phase(mission_id, id, Some("phase"), None, now);
            p.status = *status;
            if matches!(status, PhaseStatus::Running | PhaseStatus::Complete) {
                p.started_ts = Some(now);
            }
            crew::lifecycle::save_phase(&p).unwrap();
        }
    }

    const GEN3_CONFIG: &str = r#"{"id":"gen3","name":"gen3","phases":[{"id":"p1"},{"id":"p2"},{"id":"p3"}]}"#;

    #[test]
    #[serial_test::serial]
    fn build_envelope_derives_honest_per_phase_outcomes_the_1406_scenario() {
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());

        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Error));
        steps.insert("p3-step".to_string(), scripted_step("p3-step", NodeStatus::Planned));

        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        use crew::envelope::{MissionOutcomeStatus, PhaseOutcomeKind};
        assert_eq!(env.status, MissionOutcomeStatus::Degraded, "some complete + some errored → Degraded");
        // `outcome` stays `None` on the generic path. Why: #1877.
        assert!(env.outcome.is_none());

        let outcome = |pid: &str| env.phases.iter().find(|p| p.phase_id == pid).map(|p| p.outcome);
        assert_eq!(outcome(&rp1), Some(PhaseOutcomeKind::Complete), "p1's steps all completed → Complete");
        assert_eq!(outcome(&rp2), Some(PhaseOutcomeKind::Abandoned), "p2 has an errored step → Abandoned, never Complete");
        assert_eq!(outcome(&rp3), Some(PhaseOutcomeKind::Abandoned), "p3 never started → Abandoned, never Complete");
    }

    #[test]
    #[serial_test::serial]
    fn build_envelope_clean_run_completes_every_phase_unchanged() {
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3clean";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        for sid in ["p1-step", "p2-step", "p3-step"] {
            steps.insert(sid.to_string(), scripted_step(sid, NodeStatus::Complete));
        }
        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        use crew::envelope::{MissionOutcomeStatus, PhaseOutcomeKind};
        assert_eq!(env.status, MissionOutcomeStatus::Clean);
        assert_eq!(env.phases.len(), 3);
        assert!(env.phases.iter().all(|p| p.outcome == PhaseOutcomeKind::Complete), "every phase completes on a clean run");
    }

    #[test]
    #[serial_test::serial]
    fn build_envelope_reads_degraded_when_a_completed_step_reports_partial_failure() {
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3degraded";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        for sid in ["p1-step", "p2-step", "p3-step"] {
            steps.insert(sid.to_string(), scripted_step(sid, NodeStatus::Complete));
        }
        let degraded = [crew::scheduler::DegradedStep {
            step_id: "p2-step".to_string(),
            reason: "dispatch.map step `p2-step`: 1 of 3 item(s) failed".to_string(),
        }];
        let env = build_envelope(mid, &config, &real, &tasks, &steps, &degraded, Default::default());
        use crew::envelope::MissionOutcomeStatus;
        assert_eq!(env.status, MissionOutcomeStatus::Degraded);
        assert_eq!(env.warnings, vec!["step `p2-step` completed degraded: dispatch.map step `p2-step`: 1 of 3 item(s) failed"]);

        let clean = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        assert_eq!(clean.status, MissionOutcomeStatus::Clean, "the same steps with no degraded report stay Clean");
        assert!(clean.warnings.is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn build_envelope_is_error_when_every_planning_step_errored_even_though_deliver_completed() {
        // Why: #3039.
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3nothingplanned";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        let tasks =
            vec![task_with_step(&rp1, "plan-step"), task_with_step(&rp2, "other-plan-step"), task_with_step(&rp3, "deliver")];
        let mut steps = BTreeMap::new();
        steps.insert("plan-step".to_string(), scripted_step("plan-step", NodeStatus::Error));
        steps.insert("other-plan-step".to_string(), scripted_step("other-plan-step", NodeStatus::Error));
        steps.insert("deliver".to_string(), scripted_step("deliver", NodeStatus::Complete));
        let nothing_grown = crew::envelope::GrowthTally { copies_grown: 0, producers_total: 2, producers_errored: 2 };
        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], nothing_grown);
        assert_eq!(env.status, crew::envelope::MissionOutcomeStatus::Error);

        let partial = crew::envelope::GrowthTally { copies_grown: 3, producers_total: 2, producers_errored: 1 };
        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], partial);
        assert_eq!(env.status, crew::envelope::MissionOutcomeStatus::Degraded, "some work grew: partial, not error");
    }

    #[test]
    fn the_terminal_summary_names_the_decided_status_not_just_zero_errored() {
        // Why: #3039.
        let mut steps = BTreeMap::new();
        for sid in ["a", "b", "c"] {
            steps.insert(sid.to_string(), scripted_step(sid, NodeStatus::Complete));
        }
        let line = run_summary_line("m-1", &steps, crew::envelope::MissionOutcomeStatus::Degraded, 1);
        assert!(line.contains("finished degraded") && line.contains("(1 degraded)"), "{line}");
        let clean = run_summary_line("m-1", &steps, crew::envelope::MissionOutcomeStatus::Clean, 0);
        assert!(clean.contains("finished clean") && !clean.contains("degraded)"), "{clean}");
    }

    #[test]
    fn phase_finalization_rule4_two_step_phase_mixed_complete_and_planned_abandons() {
        let config: MissionConfig =
            serde_json::from_str(r#"{"id":"r4","name":"r4","phases":[{"id":"p1"}]}"#).unwrap();
        let mid = "r4";
        let real = derive_phase_ids(mid, &config);
        let rp1 = real["p1"].clone();
        let mut task = task_with_step(&rp1, "p1-s1");
        task.step_ids.push("p1-s2".to_string());
        let tasks = vec![task];
        let mut steps = BTreeMap::new();
        steps.insert("p1-s1".to_string(), scripted_step("p1-s1", NodeStatus::Complete));
        steps.insert("p1-s2".to_string(), scripted_step("p1-s2", NodeStatus::Planned));

        let outcomes = derive_phase_outcomes(&config, &real, &tasks, &steps);
        use crew::envelope::PhaseOutcomeKind;
        let o = outcomes.iter().find(|o| o.phase_id == rp1).expect("phase p1 present");
        assert_eq!(o.outcome, PhaseOutcomeKind::Abandoned, "a phase with a leftover non-terminal step abandons");
        assert_eq!(
            o.reason.as_deref(),
            Some("phase did not complete (steps left non-terminal)"),
            "rule 4 (non-terminal leftover), distinct from the errored / never-started reasons"
        );
    }


    #[test]
    fn phase_finalization_table_every_combination() {
        use crew::envelope::PhaseOutcomeKind;
        let s = scripted_step;
        // One row per reachable status combination; each step is its own task. Why: #2406.
        let cases: Vec<(Vec<NodeStatus>, PhaseOutcomeKind, Option<&str>, &str)> = vec![
            (vec![NodeStatus::Complete, NodeStatus::Complete], PhaseOutcomeKind::Complete, None, "all complete"),
            (vec![NodeStatus::Complete], PhaseOutcomeKind::Complete, None, "single complete"),
            (
                vec![NodeStatus::Error, NodeStatus::Error],
                PhaseOutcomeKind::Abandoned,
                Some("2 task(s) errored"),
                "all errored",
            ),
            (
                vec![NodeStatus::Error],
                PhaseOutcomeKind::Abandoned,
                Some("1 task(s) errored"),
                "single errored",
            ),
            // Known gap: this row's reason says steps were left non-terminal though all are terminal (cosmetic). Why: #3923.
            (
                vec![NodeStatus::Abandoned, NodeStatus::Abandoned],
                PhaseOutcomeKind::Abandoned,
                Some("phase did not complete (steps left non-terminal)"),
                "all abandoned",
            ),
            (
                vec![NodeStatus::Error, NodeStatus::Abandoned],
                PhaseOutcomeKind::Abandoned,
                Some("1 task(s) errored"),
                "errored + abandoned, nothing complete",
            ),
            (
                vec![NodeStatus::Planned, NodeStatus::Planned],
                PhaseOutcomeKind::Abandoned,
                Some("phase never started (scheduler did not reach it)"),
                "never started",
            ),
            (
                vec![],
                PhaseOutcomeKind::Abandoned,
                Some("phase never started (scheduler did not reach it)"),
                "no steps at all",
            ),
            (
                vec![NodeStatus::Complete, NodeStatus::Planned],
                PhaseOutcomeKind::Abandoned,
                Some("phase did not complete (steps left non-terminal)"),
                "complete + leftover planned",
            ),
            // Non-terminal beside a bad terminal: guards the Degraded branch on a phase that is not over. Why: #2406.
            (
                vec![NodeStatus::Complete, NodeStatus::Error, NodeStatus::Planned],
                PhaseOutcomeKind::Abandoned,
                Some("1 task(s) errored"),
                "complete + error + STILL PLANNED — never Degraded, the phase is not over",
            ),
            (
                vec![NodeStatus::Complete, NodeStatus::Error, NodeStatus::Running],
                PhaseOutcomeKind::Abandoned,
                Some("1 task(s) errored"),
                "complete + error + STILL RUNNING — never Degraded",
            ),
            (
                vec![NodeStatus::Complete, NodeStatus::Abandoned, NodeStatus::Planned],
                PhaseOutcomeKind::Abandoned,
                Some("phase did not complete (steps left non-terminal)"),
                "complete + abandoned + still planned — nothing errored, so the leftover arm",
            ),
            (
                vec![NodeStatus::Error, NodeStatus::Running],
                PhaseOutcomeKind::Abandoned,
                Some("1 task(s) errored"),
                "errored + still running, nothing complete",
            ),
            (
                vec![NodeStatus::Complete, NodeStatus::Error],
                PhaseOutcomeKind::Degraded,
                Some("1 of 2 task(s) completed, 1 errored, 0 abandoned"),
                "complete + error (THE #2406 bug shape)",
            ),
            (
                vec![NodeStatus::Complete, NodeStatus::Abandoned],
                PhaseOutcomeKind::Degraded,
                Some("1 of 2 task(s) completed, 0 errored, 1 abandoned"),
                "complete + abandoned",
            ),
            (
                vec![NodeStatus::Complete, NodeStatus::Complete, NodeStatus::Error, NodeStatus::Abandoned],
                PhaseOutcomeKind::Degraded,
                Some("2 of 4 task(s) completed, 1 errored, 1 abandoned"),
                "complete + error + abandoned, all mixed",
            ),
        ];
        for (statuses, expected, expected_reason, name) in cases {
            let steps: Vec<crew::types::Step> =
                statuses.iter().enumerate().map(|(i, st)| s(&format!("s{i}"), *st)).collect();
            let refs: Vec<&crew::types::Step> = steps.iter().collect();
            let (outcome, reason) = phase_finalization(&refs);
            assert_eq!(reason.as_deref(), expected_reason, "case `{name}`: reason for {statuses:?}");
            assert_eq!(outcome, expected, "case `{name}`: statuses {statuses:?}");
        }
    }

    #[test]
    fn phase_finalization_collapses_a_multi_step_task_before_the_mix_rule() {
        // Must agree with the display side's `phase_display_of_a_single_task_with_mixed_steps_agrees_with_the_envelope`. Why: #2406.
        fn step_in_task(id: &str, task_id: &str, status: NodeStatus) -> crew::types::Step {
            let mut st = scripted_step(id, status);
            st.task_id = task_id.to_string();
            st
        }
        use crew::envelope::PhaseOutcomeKind;

        // One task `[Complete, Abandoned]` is a half-finished unit: Abandoned, as the lens says. Why: #2406.
        let steps = [
            step_in_task("s1", "t-one", NodeStatus::Complete),
            step_in_task("s2", "t-one", NodeStatus::Abandoned),
        ];
        let refs: Vec<&crew::types::Step> = steps.iter().collect();
        assert_eq!(
            phase_finalization(&refs).0,
            PhaseOutcomeKind::Abandoned,
            "one task's [Complete, Abandoned] steps collapse to ONE abandoned task — never a phase-level mix"
        );

        let steps = [
            step_in_task("s1", "t-one", NodeStatus::Complete),
            step_in_task("s2", "t-one", NodeStatus::Error),
        ];
        let refs: Vec<&crew::types::Step> = steps.iter().collect();
        let (outcome, reason) = phase_finalization(&refs);
        assert_eq!(outcome, PhaseOutcomeKind::Abandoned);
        assert_eq!(reason.as_deref(), Some("1 task(s) errored"), "one errored TASK, not two steps");

        let steps = [
            step_in_task("s1", "t-ok", NodeStatus::Complete),
            step_in_task("s2", "t-ok", NodeStatus::Complete),
            step_in_task("s3", "t-bad", NodeStatus::Complete),
            step_in_task("s4", "t-bad", NodeStatus::Error),
        ];
        let refs: Vec<&crew::types::Step> = steps.iter().collect();
        let (outcome, reason) = phase_finalization(&refs);
        assert_eq!(outcome, PhaseOutcomeKind::Degraded, "one clean task + one failed task IS a phase-level mix");
        assert_eq!(reason.as_deref(), Some("1 of 2 task(s) completed, 1 errored, 0 abandoned"));
    }

    #[test]
    fn phase_finalization_the_2406_scenario_1_errored_11_complete_is_degraded_not_abandoned() {
        // Why: #2406.
        let mut steps: Vec<crew::types::Step> = Vec::new();
        for i in 0..11 {
            steps.push(scripted_step(&format!("unit-{i}"), NodeStatus::Complete));
        }
        steps.push(scripted_step("unit-11", NodeStatus::Error));
        let refs: Vec<&crew::types::Step> = steps.iter().collect();
        let (outcome, reason) = phase_finalization(&refs);
        use crew::envelope::PhaseOutcomeKind;
        assert_eq!(outcome, PhaseOutcomeKind::Degraded, "1 errored of 12, 11 completed → Degraded, never Abandoned");
        assert_eq!(reason.as_deref(), Some("11 of 12 task(s) completed, 1 errored, 0 abandoned"));
    }

    #[test]
    fn derive_phase_outcomes_the_2406_scenario_agrees_at_the_envelope_level() {
        let config: MissionConfig =
            serde_json::from_str(r#"{"id":"r2406","name":"r2406","phases":[{"id":"p1"}]}"#).unwrap();
        let mid = "r2406";
        let real = derive_phase_ids(mid, &config);
        let rp1 = real["p1"].clone();
        let mut tasks = Vec::new();
        let mut steps = BTreeMap::new();
        for i in 0..11 {
            let step_id = format!("unit-{i}");
            let mut task = task_with_step(&rp1, &step_id);
            task.id = format!("{rp1}-task-{i}");
            tasks.push(task);
            steps.insert(step_id.clone(), scripted_step(&step_id, NodeStatus::Complete));
        }
        let mut errored_task = task_with_step(&rp1, "unit-11");
        errored_task.id = format!("{rp1}-task-11");
        tasks.push(errored_task);
        steps.insert("unit-11".to_string(), scripted_step("unit-11", NodeStatus::Error));

        let outcomes = derive_phase_outcomes(&config, &real, &tasks, &steps);
        use crew::envelope::PhaseOutcomeKind;
        let o = outcomes.iter().find(|o| o.phase_id == rp1).expect("phase p1 present");
        assert_eq!(o.outcome, PhaseOutcomeKind::Degraded, "1-of-12 errored, 11 completed → Degraded at the envelope level");
    }

    #[test]
    fn build_envelope_omits_task_less_phases_in_a_mixed_config() {
        let config: MissionConfig =
            serde_json::from_str(r#"{"id":"z0","name":"z0","phases":[{"id":"p1"},{"id":"p2"}]}"#).unwrap();
        let mid = "z0";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2) = (real["p1"].clone(), real["p2"].clone());
        let tasks = vec![task_with_step(&rp1, "p1-s1")]; // no task for p2
        let mut steps = BTreeMap::new();
        steps.insert("p1-s1".to_string(), scripted_step("p1-s1", NodeStatus::Complete));

        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        use crew::envelope::MissionOutcomeStatus;
        assert_eq!(env.status, MissionOutcomeStatus::Clean, "the one executed step completed → Clean");
        assert!(env.phases.iter().any(|p| p.phase_id == rp1), "executed phase p1 is finalized");
        assert!(
            !env.phases.iter().any(|p| p.phase_id == rp2),
            "task-less phase p2 is omitted, not finalized"
        );
    }

    #[test]
    #[serial_test::serial]
    fn reconcile_with_no_tasks_closes_mission_and_reconciles_planned_phases() {
        // The pre-graph strand window: the close itself abandons every non-terminal phase. Why: #1504.
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3strand";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        seed_mission_with_phases(
            mid,
            &[(&rp1, PhaseStatus::Planned), (&rp2, PhaseStatus::Planned), (&rp3, PhaseStatus::Planned)],
        );

        let err = anyhow::anyhow!("persisting config-snapshot.json: disk full");
        let mut no_steps = BTreeMap::new();
        reconcile_and_finalize_on_error(mid, &config, &real, &[], &mut no_steps, &err);

        assert_eq!(mission_status_on_disk(mid), MissionStatus::Finalized, "no stranded Active mission");
        let warnings = crew::lifecycle::load_envelope(mid).unwrap().unwrap().warnings;
        assert!(!warnings.iter().any(|w| w.contains("reconciled")), "no step was running: {warnings:?}");
        for rp in [&rp1, &rp2, &rp3] {
            assert_eq!(
                phase_status_on_disk(mid, rp),
                PhaseStatus::Abandoned,
                "no phase may be left Planned inside a Finalized mission (#1504) — `finalize_mission`'s \
                 own empty phase loop leaves them untouched, but `mission_close_with_reasoning`'s \
                 reconcile catches every leftover before the mission closes"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn finalize_the_1406_scenario_agrees_with_disk() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());

        seed_mission_with_phases(
            mid,
            &[(&rp1, PhaseStatus::Running), (&rp2, PhaseStatus::Running), (&rp3, PhaseStatus::Planned)],
        );
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Error));
        steps.insert("p3-step".to_string(), scripted_step("p3-step", NodeStatus::Planned));

        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        crew::envelope::finalize_mission(&env);

        assert_eq!(phase_status_on_disk(mid, &rp1), PhaseStatus::Complete);
        assert_eq!(phase_status_on_disk(mid, &rp2), PhaseStatus::Abandoned, "an errored phase abandons, never completes");
        assert_ne!(
            phase_status_on_disk(mid, &rp3),
            PhaseStatus::Planned,
            "p3 must NEVER be left Planned inside a Finalized mission (the #1406 bug)"
        );
        assert_eq!(phase_status_on_disk(mid, &rp3), PhaseStatus::Abandoned);
        assert_eq!(mission_status_on_disk(mid), MissionStatus::Finalized);

        use crew::envelope::PhaseOutcomeKind;
        let persisted = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        let outcome = |pid: &str| persisted.phases.iter().find(|p| p.phase_id == pid).map(|p| p.outcome);
        assert_eq!(outcome(&rp1), Some(PhaseOutcomeKind::Complete));
        assert_eq!(outcome(&rp2), Some(PhaseOutcomeKind::Abandoned));
        assert_eq!(outcome(&rp3), Some(PhaseOutcomeKind::Abandoned));
    }

    #[test]
    #[serial_test::serial]
    fn reconcile_and_finalize_on_error_flips_running_steps_and_terminalizes_mission() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3err";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());

        seed_mission_with_phases(
            mid,
            &[(&rp1, PhaseStatus::Running), (&rp2, PhaseStatus::Running), (&rp3, PhaseStatus::Planned)],
        );
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Running));
        steps.insert("p3-step".to_string(), scripted_step("p3-step", NodeStatus::Planned));

        let err = anyhow::anyhow!("step kind `mission.bogus` is not registered");
        reconcile_and_finalize_on_error(mid, &config, &real, &tasks, &mut steps, &err);

        assert_eq!(steps["p2-step"].status, NodeStatus::Error, "the Running step flips to Error in memory");
        assert_eq!(
            crew::lifecycle::load_step(mid, &rp2, "p2-step").unwrap().status,
            NodeStatus::Error,
            "the flip is persisted; no Running step survives the failure path"
        );

        assert_eq!(mission_status_on_disk(mid), MissionStatus::Finalized, "the failed run is no longer stranded Active");
        assert_eq!(phase_status_on_disk(mid, &rp1), PhaseStatus::Complete);
        assert_eq!(phase_status_on_disk(mid, &rp2), PhaseStatus::Abandoned);
        assert_eq!(phase_status_on_disk(mid, &rp3), PhaseStatus::Abandoned);

        use crew::envelope::MissionOutcomeStatus;
        let persisted = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        assert_eq!(persisted.status, MissionOutcomeStatus::Error, "a hard scheduler Err finalizes to Error status");
    }

    #[test]
    #[serial_test::serial]
    fn reconcile_after_an_operator_stop_abandons_the_running_step_naming_the_stop() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3stop";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        seed_mission_with_phases(
            mid,
            &[(&rp1, PhaseStatus::Running), (&rp2, PhaseStatus::Running), (&rp3, PhaseStatus::Planned)],
        );
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Running));
        steps.insert("p3-step".to_string(), scripted_step("p3-step", NodeStatus::Planned));
        for t in &tasks {
            for sid in &t.step_ids {
                crew::lifecycle::save_step(mid, &t.phase_id, &steps[sid]).unwrap();
            }
        }
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::simulate_sigterm_for_test();
        let err = anyhow::anyhow!("{}: before wave", darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL);
        reconcile_and_finalize_on_error(mid, &config, &real, &tasks, &mut steps, &err);
        darkmux_types::interrupt::reset_for_test();
        let on_disk = |phase: &str, id: &str| {
            let s = crew::lifecycle::load_step(mid, phase, id).unwrap();
            (s.status, s.stop_reason)
        };
        let stopped = (NodeStatus::Abandoned, Some("SIGTERM".to_string()));
        assert_eq!(on_disk(&rp2, "p2-step"), stopped, "the running step");
        assert_eq!(on_disk(&rp3, "p3-step"), stopped, "the step the run never reached");
        assert_eq!(on_disk(&rp1, "p1-step"), (NodeStatus::Complete, None), "the completed step");
        let persisted = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        // Each step counted once. Why: #3710.
        assert_eq!(
            persisted.warnings,
            [
                "1 running step(s) reconciled to abandoned (the operator stopped the run) on the failure path",
                "1 of 3 step(s) never ran (abandoned) during launch execution",
                "1 of 3 step(s) stopped by the operator (SIGTERM)",
            ]
        );
    }

    /// Why: #2374.
    #[test]
    #[serial_test::serial]
    fn reconcile_and_finalize_on_error_names_the_steps_that_never_ran() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3errab";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        seed_mission_with_phases(
            mid,
            &[(&rp1, PhaseStatus::Running), (&rp2, PhaseStatus::Running), (&rp3, PhaseStatus::Planned)],
        );
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Running));
        steps.insert("p3-step".to_string(), scripted_step("p3-step", NodeStatus::Planned));

        let err = anyhow::anyhow!("step kind `mission.bogus` is not registered");
        reconcile_and_finalize_on_error(mid, &config, &real, &tasks, &mut steps, &err);

        let persisted = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        // Why: #3710.
        assert_eq!(persisted.warnings[0], "1 running step(s) reconciled to error on the failure path");
        let payload = persisted.payload;
        let abandoned: Vec<&str> = payload["abandoned_steps"]
            .as_array()
            .unwrap_or_else(|| panic!("no abandoned_steps key on the failure path: {payload}"))
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            abandoned,
            vec!["p3-step"],
            "the step that never started must be named, not dropped from the tally: {payload}"
        );
        let ids = |k: &str| -> Vec<String> {
            payload[k].as_array().unwrap().iter().filter_map(|v| v.as_str()).map(String::from).collect()
        };
        assert_eq!(ids("completed_steps"), vec!["p1-step".to_string()], "{payload}");
        assert_eq!(ids("errored_steps"), vec!["p2-step".to_string()], "{payload}");
        // Why: #2379.
        assert!(
            persisted.warnings.iter().any(|w| w == "1 of 3 step(s) errored and 1 never ran (abandoned) during launch execution"),
            "the error-path envelope must carry the never-ran warning: {:?}",
            persisted.warnings
        );
    }

    /// Why: #2678.
    #[test]
    #[serial_test::serial]
    fn reconcile_and_finalize_on_abort_renders_disk_state_not_an_empty_set() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3abort";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());

        // Persisted to disk, never passed in memory: the Drop-path abort writer has no live copies.
        seed_mission_with_phases(
            mid,
            &[(&rp1, PhaseStatus::Running), (&rp2, PhaseStatus::Running), (&rp3, PhaseStatus::Planned)],
        );
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        for task in &tasks {
            crew::lifecycle::save_task(mid, task).unwrap();
        }
        crew::lifecycle::save_step(mid, &rp1, &scripted_step("p1-step", NodeStatus::Complete)).unwrap();
        crew::lifecycle::save_step(mid, &rp2, &scripted_step("p2-step", NodeStatus::Running)).unwrap();
        crew::lifecycle::save_step(mid, &rp3, &scripted_step("p3-step", NodeStatus::Planned)).unwrap();

        use crew::envelope::MissionOutcomeStatus;
        reconcile_and_finalize_on_abort(
            mid,
            &config,
            &real,
            MissionOutcomeStatus::Degraded,
            "mission wall-clock bound of 1s reached before the run finished".to_string(),
        );

        assert_eq!(
            crew::lifecycle::load_step(mid, &rp2, "p2-step").unwrap().status,
            NodeStatus::Error,
            "the abort-render must flip the mid-dispatch step to Error, loaded from disk"
        );

        assert_eq!(mission_status_on_disk(mid), MissionStatus::Finalized);
        assert_eq!(phase_status_on_disk(mid, &rp1), PhaseStatus::Complete, "p1 finished before the abort — must read Complete, not Abandoned");
        assert_eq!(phase_status_on_disk(mid, &rp2), PhaseStatus::Abandoned);
        assert_eq!(phase_status_on_disk(mid, &rp3), PhaseStatus::Abandoned);

        let persisted = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        assert_eq!(persisted.status, MissionOutcomeStatus::Degraded, "a bound-triggered abort reports Degraded, not Error");
        assert_eq!(
            persisted.reason.as_deref(),
            Some("mission wall-clock bound of 1s reached before the run finished"),
            "the reason must name the bound, never assert why the run was slow"
        );
        let payload = persisted.payload;
        let ids = |k: &str| -> Vec<String> {
            payload[k].as_array().unwrap().iter().filter_map(|v| v.as_str()).map(String::from).collect()
        };
        assert_eq!(
            ids("completed_steps"),
            vec!["p1-step".to_string()],
            "p1's real completed step must render, not an empty set: {payload}"
        );
        assert_eq!(ids("errored_steps"), vec!["p2-step".to_string()], "{payload}");
        assert_eq!(ids("abandoned_steps"), vec!["p3-step".to_string()], "{payload}");
    }

    /// Clears the process-wide flag on drop, so a failing assertion cannot leak it into the next test.
    struct BoundFired;

    impl BoundFired {
        fn new() -> Self {
            crate::launch_guard::mark_wall_clock_exceeded_for_test();
            Self
        }
    }

    impl Drop for BoundFired {
        fn drop(&mut self) {
            crate::launch_guard::reset_wall_clock_exceeded_for_test();
        }
    }

    /// Why: #2678.
    #[test]
    #[serial_test::serial]
    fn the_reconcile_path_reads_degraded_when_the_bound_fired_and_the_tally_says_so() {
        let _guard = LaunchTestGuard::new();
        let _bound = BoundFired::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3boundrec";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        seed_mission_with_phases(
            mid,
            &[(&rp1, PhaseStatus::Running), (&rp2, PhaseStatus::Running), (&rp3, PhaseStatus::Planned)],
        );
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let mut steps = BTreeMap::new();
        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Running));
        steps.insert("p3-step".to_string(), scripted_step("p3-step", NodeStatus::Planned));
        let err = anyhow::anyhow!("scheduler stopped");
        reconcile_and_finalize_on_error(mid, &config, &real, &tasks, &mut steps, &err);

        use crew::envelope::MissionOutcomeStatus;
        let persisted = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        assert_eq!(persisted.status, MissionOutcomeStatus::Degraded, "{persisted:?}");
        let reason = persisted.reason.unwrap();
        assert!(reason.contains("wall-clock bound") && !reason.contains("findings"), "{reason}");
    }

    /// Why: #3039.
    #[test]
    #[serial_test::serial]
    fn the_reconcile_path_sees_the_same_growth_and_degraded_facts_as_the_happy_path() {
        let _guard = LaunchTestGuard::new();
        let _bound = BoundFired::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let real = derive_phase_ids("gen3lossrec", &config);
        let (rp1, rp2) = (real["p1"].clone(), real["p2"].clone());
        let tasks = [task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step")];
        let build_envelope = |mid: &str, loss: RunLoss| {
            let real = derive_phase_ids(mid, &config);
            seed_mission_with_phases(mid, &[(&real["p1"], PhaseStatus::Running), (&real["p2"], PhaseStatus::Running)]);
            let tasks: Vec<_> = tasks.iter().cloned().map(|mut t| { t.phase_id = t.phase_id.replace("gen3lossrec", mid); t }).collect();
            let mut steps = BTreeMap::new();
            let mut interrupted = scripted_step("p1-step", NodeStatus::Error);
            interrupted.output = Some(format!("hosted dispatch {}: killed mid-flight", darkmux_types::interrupt::STOPPED_AT_THE_BOUND));
            steps.insert("p1-step".to_string(), interrupted);
            steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Complete));
            let err = anyhow::anyhow!("scheduler stopped");
            reconcile_and_finalize_on_error_with_loss(mid, &config, &real, &tasks, &mut steps, &err, loss);
            crew::lifecycle::load_envelope(mid).unwrap().expect("envelope")
        };
        let build = |mid: &str, loss: RunLoss| build_envelope(mid, loss).status;
        use crew::envelope::{GrowthTally, MissionOutcomeStatus};
        let stopped = build_envelope("gen3lossc", RunLoss { stop: Some("darkmux mission abort --phase"), ..RunLoss::default() });
        assert_eq!(stopped.stop_reason.as_deref(), Some("darkmux mission abort --phase"));
        let nothing_grown = GrowthTally { copies_grown: 0, producers_total: 1, producers_errored: 1 };
        assert_eq!(build("gen3lossa", RunLoss { degraded: 0, growth: nothing_grown, stop: None }), MissionOutcomeStatus::Error);
        assert_eq!(build("gen3lossb", RunLoss::default()), MissionOutcomeStatus::Degraded);
    }

    /// Why: #3039.
    #[test]
    #[serial_test::serial]
    fn a_real_error_before_the_bound_fired_keeps_its_status_and_its_text() {
        let _guard = LaunchTestGuard::new();
        let _bound = BoundFired::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3realerr";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());
        let tasks =
            vec![task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step"), task_with_step(&rp3, "p3-step")];
        let interrupt = format!("hosted dispatch {}: killed mid-flight", darkmux_types::interrupt::STOPPED_AT_THE_BOUND);
        let mut steps = BTreeMap::new();
        let mut broke = scripted_step("p1-step", NodeStatus::Error);
        broke.output = Some("disk full while writing the plan".to_string());
        let mut cut = scripted_step("p2-step", NodeStatus::Error);
        cut.output = Some(interrupt.clone());
        steps.insert("p1-step".to_string(), broke);
        steps.insert("p2-step".to_string(), cut);
        steps.insert("p3-step".to_string(), scripted_step("p3-step", NodeStatus::Planned));

        use crew::envelope::MissionOutcomeStatus;
        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        assert_eq!(env.status, MissionOutcomeStatus::Error, "{env:?}");
        let reason = env.reason.unwrap();
        assert!(reason.contains("disk full") && !reason.contains("mission wall-clock bound of"), "{reason}");

        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        assert_eq!(env.status, MissionOutcomeStatus::Degraded, "{env:?}");
        assert!(env.reason.unwrap().contains("wall-clock bound"));
    }

    #[test]
    fn a_phase_and_a_run_an_operator_stopped_say_so() {
        let mut step = Step {
            id: "s1".into(),
            task_id: "t1".into(),
            gate: None,
            kind: "dispatch.internal".into(),
            status: NodeStatus::Abandoned,
            config: serde_json::Value::Null,
            started_ts: Some(1),
            completed_ts: Some(2),
            output: Some("hosted dispatch interrupted".into()),
            stop_reason: Some("SIGTERM".into()),
        };
        let (outcome, reason) = phase_finalization(&[&step]);
        assert_eq!((outcome, reason.as_deref()), (crew::envelope::PhaseOutcomeKind::Abandoned, Some("stopped by the operator (SIGTERM)")));
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step.clone())].into();
        let stopped = stopped_steps(&steps);
        assert_eq!(stopped_warning(&stopped, 1).as_deref(), Some("1 of 1 step(s) stopped by the operator (SIGTERM)"));
        step.stop_reason = None;
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into();
        assert!(stopped_steps(&steps).is_empty(), "an abandoned step no stop ended is not a stopped one");
    }

    #[test]
    fn the_launch_warning_omits_a_zero_clause() {
        assert_eq!(launch_outcome_warning(0, 0, 3), None, "a clean run carries no warning");
        assert_eq!(
            launch_outcome_warning(0, 1, 2).unwrap(),
            "1 of 2 step(s) never ran (abandoned) during launch execution",
            "no errors — the errored clause must not appear at all",
        );
        assert_eq!(
            launch_outcome_warning(2, 0, 5).unwrap(),
            "2 of 5 step(s) errored during launch execution",
            "nothing abandoned — the never-ran clause must not appear at all",
        );
        assert_eq!(
            launch_outcome_warning(1, 3, 6).unwrap(),
            "1 of 6 step(s) errored and 3 never ran (abandoned) during launch execution",
            "both non-zero — both clauses, unchanged from #2374",
        );
    }


    /// Why: #3125.
    #[test]
    #[serial_test::serial] // mutates the DARKMUX_REDIS_URL env var
    fn the_run_start_promises_its_beat_exactly_when_the_first_beat_landed() {
        let (port, _log) = darkmux_flow::spawn_acking_redis_peer();
        let prev = std::env::var("DARKMUX_REDIS_URL").ok();
        for (url, landed) in [
            (format!("redis://127.0.0.1:{port}"), true),
            (format!("redis://127.0.0.1:{}", darkmux_flow::refused_redis_port()), false),
        ] {
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &url) };
            let run = RunId::mission(format!("beats-3125-{landed}")).unwrap();
            let presence = flow::session_presence::spawn_session_emitter(&SessionId::run(run), None, None);
            assert_eq!(run_start_payload(presence.as_ref()).beats, landed, "hub {url}");
            if let Some(p) = presence {
                p.stop();
            }
        }
        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_REDIS_URL", v) },
            None => unsafe { std::env::remove_var("DARKMUX_REDIS_URL") },
        }
        assert!(!run_start_payload(None).beats, "no emitter (presence off): no promise");
    }

    #[test]
    fn run_bookend_record_is_the_run_grain_on_the_run_session() {
        let run = RunId::mission("coder-phase-123-abcdef").unwrap();
        for (edge, action, level) in [
            (flow::Edge::Start, darkmux_flow::FlowAction::RunStart, "info"),
            (flow::Edge::Complete, darkmux_flow::FlowAction::RunComplete, "info"),
            (flow::Edge::Error, darkmux_flow::FlowAction::RunError, "error"),
        ] {
            let rec = run_bookend_record(edge, "coder-phase", &run, RunPayload::default());
            assert_eq!(rec.action, action);
            assert_eq!(serde_json::to_value(rec.level).unwrap(), level, "{action}");
            assert_eq!(rec.handle, "coder-phase");
            assert_eq!(rec.session_id.as_deref(), Some("coder-phase-123-abcdef.run"));
            assert_eq!(rec.mission_id.as_deref(), Some("coder-phase-123-abcdef"));
            assert_eq!(rec.source, None);
        }
    }

    #[test]
    fn a_degraded_runs_close_payload_reads_degraded() {
        use crew::envelope::MissionOutcomeStatus as S;
        assert!(run_close_payload(S::Degraded, true).is_degraded());
        assert!(!run_close_payload(S::Clean, true).is_degraded());
        assert!(!run_close_payload(S::Error, false).is_degraded());
    }

    // The coder branch's bookend keys on reaching the gate, and differs from the Drop backstop's record. Why: #1877.

    #[test]
    fn coder_branch_terminal_bookend_ok_0_clean_reaches_the_gate() {
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(0), None, "coder-phase", &RunId::mission("m-1").unwrap());
        assert!(reached_gate);
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunComplete);
        assert!(matches!(rec.level, flow::Level::Info), "{:?}", rec.level);
        assert_eq!(rec.payload_json()["result_class"], serde_json::json!("ok"));
        assert_eq!(rec.payload_json()["gate"], serde_json::json!("coder-phase"));
    }

    /// Why: #3743.
    #[test]
    fn an_aborted_coder_phase_never_reaches_its_gate_and_its_run_names_the_abort() {
        let ended = |stop: Option<&str>| {
            let mut step = scripted_step("s1", NodeStatus::Abandoned);
            step.stop_reason = stop.map(str::to_string);
            BTreeMap::from([(step.id.clone(), step)])
        };
        let tasks = [task_with_step("coder", "s1"), task_with_step("other", "s2")];
        let aborted = |phase: &str, stop| aborted_phase(phase, &tasks, &ended(stop));
        assert_eq!(aborted("coder", None), None);
        assert_eq!(aborted("coder", Some("SIGINT")), None);
        assert_eq!(aborted("other", Some("darkmux mission abort --phase")), None, "another phase was aborted");
        let stop = aborted("coder", Some("darkmux mission abort --phase"));
        assert!(stop.is_some());
        assert_eq!(coder_phase_outcome(None, || Ok(2)).unwrap(), 2, "the gate decides");
        let outcome = coder_phase_outcome(stop, || panic!("there is no gate to read"));
        assert!(outcome.as_ref().unwrap_err().to_string().contains("`darkmux mission abort --phase`"), "{outcome:?}");
        let (reached_gate, rec) = coder_branch_terminal_bookend(&outcome, stop, "coder-phase", &RunId::mission("m-8").unwrap());
        assert!(!reached_gate);
        assert_eq!(rec.payload_json()["stop_reason"], "darkmux mission abort --phase");
    }

    /// Why: #3763. `coder` needs `middle`, which needs `first`; nothing needs `other`.
    #[test]
    fn a_phase_is_cut_off_by_the_abort_of_one_it_needs_and_of_no_other() {
        let phases = ["first", "middle", "coder", "other"];
        let mut tasks = phases.map(|phase| task_with_step(phase, &format!("{phase}-step")));
        phases.iter().zip(&mut tasks).for_each(|(phase, task)| task.id = phase.to_string());
        tasks[1].reads = vec!["first".to_string()];
        tasks[2].depends_on = vec!["middle".to_string()];
        let cut_off = |aborted: &str, coder: NodeStatus| {
            let mut steps = phases.map(|phase| scripted_step(&format!("{phase}-step"), NodeStatus::Complete));
            steps[2].status = coder;
            let by_abort = steps.iter_mut().find(|s| s.id == format!("{aborted}-step")).unwrap();
            by_abort.stop_reason = Some("darkmux mission abort --phase".to_string());
            let steps = steps.into_iter().map(|s| (s.id.clone(), s)).collect();
            aborted_phase("coder", &tasks, &steps).is_some()
        };
        assert_eq!(phases.map(|p| cut_off(p, NodeStatus::Abandoned)), [true, true, true, false]);
        assert_eq!(phases.map(|p| cut_off(p, NodeStatus::Complete)), [false; 4], "it finished before the abort");
    }

    #[test]
    fn coder_branch_terminal_bookend_ok_2_qa_blockers_still_reaches_the_gate() {
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(2), None, "coder-phase", &RunId::mission("m-2").unwrap());
        assert!(reached_gate, "Ok(2) (QA blockers) must still reach the gate");
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunComplete);
        assert!(matches!(rec.level, flow::Level::Info), "{:?}", rec.level);
    }

    #[test]
    fn coder_branch_terminal_bookend_ok_3_qa_unavailable_still_reaches_the_gate() {
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(3), None, "coder-phase", &RunId::mission("m-3").unwrap());
        assert!(reached_gate, "Ok(3) (QA unavailable) must still reach the gate");
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunComplete);
        assert!(matches!(rec.level, flow::Level::Info), "{:?}", rec.level);
    }

    #[test]
    fn coder_branch_terminal_bookend_ok_1_coder_dispatch_failure_never_reaches_the_gate() {
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(1), None, "coder-phase", &RunId::mission("m-4").unwrap());
        assert!(!reached_gate);
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunError);
        assert!(matches!(rec.level, flow::Level::Error), "{:?}", rec.level);
        assert_eq!(rec.payload_json()["result_class"], serde_json::json!("error"));
    }

    #[test]
    fn coder_branch_terminal_bookend_err_worktree_failure_never_reaches_the_gate() {
        let (reached_gate, rec) =
            coder_branch_terminal_bookend(&Err(anyhow!("worktree already exists")), None, "coder-phase", &RunId::mission("m-5").unwrap());
        assert!(!reached_gate);
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunError);
        assert!(matches!(rec.level, flow::Level::Error), "{:?}", rec.level);
    }

    /// Why: #1877.
    #[test]
    fn coder_branch_terminal_bookend_payload_never_carries_an_error_key() {
        let (_, rec) = coder_branch_terminal_bookend(&Err(anyhow!("boom")), None, "coder-phase", &RunId::mission("m-6").unwrap());
        let payload = rec.payload_json();
        assert!(
            payload.get("error").is_none(),
            "the explicit close's payload must not carry the Drop backstop's `error` key: {payload:?}"
        );
        assert_eq!(payload["gate"], serde_json::json!("coder-phase"));
    }

    /// Why: #1877.
    #[test]
    fn the_run_bookend_guard_writes_run_error_on_panic() {
        let mut records: Vec<flow::FlowRecord> = Vec::new();
        let mut sink = |r: flow::FlowRecord| records.push(r);
        let run = RunId::mission("panic-test-mission").unwrap();
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let abort_run = run.clone();
            let mut guard = flow::BookendGuard::new(&mut sink, move |_id, _kind| {
                run_bookend_record(flow::Edge::Error, "panic-test-config", &abort_run, RunPayload::default())
            });
            guard.open("run", "run", run_bookend_record(flow::Edge::Start, "panic-test-config", &run, RunPayload::default()));
            panic!("simulated mid-run panic while the guard is armed");
        }));
        std::panic::set_hook(prev_hook);
        assert!(result.is_err(), "the panic must propagate out of catch_unwind");
        let actions: Vec<_> = records.iter().map(|r| r.action.clone()).collect();
        assert_eq!(actions, [darkmux_flow::FlowAction::RunStart, darkmux_flow::FlowAction::RunError]);
    }

    /// The needles are built from split pieces so this test's own source does not self-match. Why: #2413.
    #[test]
    fn mission_launch_never_reintroduces_the_retired_process_sampler() {
        const SRC: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/mission_launch.rs"));
        let sampler_ctor_needle = concat!("Host", "TelemetrySampler::start");
        assert!(
            !SRC.contains(sampler_ctor_needle),
            "mission_launch.rs must not construct the retired per-dispatch sampler (#2413)"
        );
        let action_needle = concat!("\"telemetry", ".process\"");
        assert!(
            !SRC.contains(action_needle),
            "mission_launch.rs must not emit the retired process-sampler action string (#2413)"
        );
    }

    /// Why: #1877.
    #[test]
    #[serial_test::serial]
    fn launch_of_a_tier1_generic_config_emits_exactly_one_run_bookend_pair() {
        let guard = LaunchTestGuard::new();
        guard.write_config("mixed-outcome-test-mission", MIXED_OUTCOME_CONFIG);

        let exit = launch("mixed-outcome-test-mission", None, &[], None)
            .expect("a mixed complete/errored generic run must still return an exit code, not an Err");
        assert_eq!(exit, 0);

        let mission_id = single_mission_id();
        let records = read_all_flow_records();
        let run_records: Vec<&serde_json::Value> = records.iter().filter(|r| is_run_bookend(r)).collect();
        let actions: Vec<&str> = run_records.iter().filter_map(|r| r["action"].as_str()).collect();
        assert_eq!(actions, ["run.start", "run.complete"], "{run_records:#?}");
        for r in &run_records {
            assert_eq!(r["mission_id"], serde_json::json!(mission_id));
            assert_eq!(r["session_id"], serde_json::json!(format!("{mission_id}.run")));
        }
        assert!(
            !records.iter().any(|r| r["action"] == "dispatch.start"),
            "a procedural run has no role execution, so no `dispatch.start`: {records:#?}"
        );
        drop(guard);
    }

    /// Runs against this repo: an invalid `base` fails before anything is created,
    /// and a fixture repo would need a process-wide cwd change. Why: #1877.
    #[test]
    #[serial_test::serial]
    fn launch_coder_phase_worktree_failure_still_closes_the_run_as_run_error() {
        let guard = LaunchTestGuard::new();
        let tmp = TempDir::new().unwrap();
        let workdir = tmp.path().join("wt");

        let err = launch(
            "coder-phase",
            None,
            &[
                format!("workdir={}", workdir.display()),
                "branch=mission-launch-test-branch".to_string(),
                "base=mission-launch-tests-definitely-not-a-real-ref".to_string(),
                "task=fix the failing test".to_string(),
            ],
            None,
        )
        .expect_err("an invalid `base` ref must fail worktree creation before any dispatch");
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("worktree") || msg.contains("git"),
            "sanity: this must be the worktree-creation failure this test targets, got: {err}"
        );
        assert!(!workdir.exists(), "sanity: an invalid base ref must never actually create the worktree dir");

        let mission_id = single_mission_id();
        assert_eq!(load_mission_for_test(&mission_id).source_input.as_deref(), Some("fix the failing test"));
        let records = read_all_flow_records();
        let mission_records: Vec<&serde_json::Value> = records.iter().filter(|r| is_run_bookend(r)).collect();
        let starts: Vec<&&serde_json::Value> = mission_records.iter().filter(|r| r["action"] == "run.start").collect();
        let errors: Vec<&&serde_json::Value> = mission_records.iter().filter(|r| r["action"] == "run.error").collect();
        assert_eq!(starts.len(), 1, "the coder branch's early return must still have opened the run: {mission_records:#?}");
        assert_eq!(
            errors.len(),
            1,
            "the coder branch's early return must close as `run.error`, explicitly, not rely on \
             the Drop backstop for a KNOWN outcome: {mission_records:#?}"
        );
        assert_eq!(errors[0]["mission_id"], serde_json::json!(mission_id));
        // Only the payload shape tells the explicit close from the Drop backstop: `gate` present, no `error` key. Why: #1877.
        assert_eq!(
            errors[0]["payload"]["gate"],
            serde_json::json!("coder-phase"),
            "must be the explicit coder-branch close, not the Drop backstop's generic abort \
             record: {mission_records:#?}"
        );
        assert!(
            errors[0]["payload"].get("error").is_none(),
            "the Drop backstop's abort record carries an `error` key instead of `gate` — seeing \
             one here means `bookend.close` was never called: {mission_records:#?}"
        );
        drop(guard);
    }


    fn load_mission_for_test(mission_id: &str) -> Mission {
        serde_json::from_str(&std::fs::read_to_string(crew::lifecycle::mission_path(mission_id)).unwrap()).unwrap()
    }

    /// Fails at the invalid `base`, after the mint and before any dispatch. Why: #4007.
    #[test]
    #[serial_test::serial]
    fn launch_gives_the_coder_the_configs_source_input_and_then_the_task() {
        let guard = LaunchTestGuard::new();
        let mut config = shipped_config("coder-phase.json");
        config.id = "house-rules".to_string();
        config.source_input = Some("Never touch vendor/.".to_string());
        guard.write_config("house-rules", &serde_json::to_string(&config).unwrap());
        let tmp = TempDir::new().unwrap();
        let params = [
            format!("workdir={}", tmp.path().join("wt").display()),
            "branch=mission-launch-test-branch".to_string(),
            "base=mission-launch-tests-definitely-not-a-real-ref".to_string(),
            "task=Fix `{{workdir}}` in \"a.rs\"\nand b.rs".to_string(),
        ];
        launch("house-rules", None, &params, None).expect_err("an invalid `base` ref stops before any dispatch");

        let mission = load_mission_for_test(&single_mission_id());
        let phase: Phase = serde_json::from_str(
            &std::fs::read_to_string(crew::lifecycle::phase_path(&mission.id, &mission.phase_ids[0])).unwrap(),
        )
        .unwrap();
        let brief = coder_phase::coder_brief(&phase, &mission, &[], &[], &[]);
        assert!(
            brief.ends_with("authoritative.\n\nNever touch vendor/.\n\nTask:\nFix `{{workdir}}` in \"a.rs\"\nand b.rs\n</operator-source-input>"),
            "{brief}"
        );
        drop(guard);
    }

    /// The panel's and radio's own path, from what was typed to the brief. Why: #4007.
    #[test]
    #[serial_test::serial]
    fn the_task_in_the_coder_brief_is_the_text_typed_in_the_panel() {
        let guard = LaunchTestGuard::new();
        let tmp = TempDir::new().unwrap();
        let typed = "Make sure role=admin users can log in:\n\n\tif  role == \"admin\":\n\t\tbase=main `{{workdir}}`";
        let line = format!(
            "/mission launch coder-phase workdir=\"{}\" branch=mission-launch-test-branch \
             base=mission-launch-tests-definitely-not-a-real-ref role=coder {typed}",
            tmp.path().join("wt").display()
        );
        let Some(crate::acp_panel::PanelInvocation::Mission(crate::acp_panel::MissionVerb::Launch { config_id, rest })) =
            crate::acp_panel::parse_invocation(&line)
        else {
            panic!("a launch line")
        };
        let plan = crate::acp_panel::plan_launch(&config_id, &rest).expect("planned");
        launch(&config_id, None, &plan.params, None).expect_err("an invalid `base` ref stops before any dispatch");

        let mission = load_mission_for_test(&single_mission_id());
        let phase: Phase = serde_json::from_str(
            &std::fs::read_to_string(crew::lifecycle::phase_path(&mission.id, &mission.phase_ids[0])).unwrap(),
        )
        .unwrap();
        let brief = coder_phase::coder_brief(&phase, &mission, &[], &[], &[]);
        assert!(brief.ends_with(&format!("authoritative.\n\n{typed}\n</operator-source-input>")), "{brief}");
        drop(guard);
    }

    /// Drives `run_step_graph` directly: a successful worktree step through `launch` would dispatch for real. Why: #1877.
    #[test]
    #[serial_test::serial]
    fn coder_phase_step_records_reach_the_flow_stream_without_touching_coder_phase_rs() {
        let guard = LaunchTestGuard::new();

        let repo = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .status()
                .expect("git must be on PATH for this test");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("README.md"), "hello\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "initial"]);

        let wt_path = repo.path().join("wt-under-test");
        let ctx = coder_phase::CoderPhaseContext {
            repo_root: repo.path().to_path_buf(),
            wt_path: wt_path.clone(),
            branch: "coder-phase-step-timing-test".to_string(),
            base: "HEAD".to_string(),
            mission_id: "m-test".to_string(),
            phase_id: "p-test".to_string(),
            role: "coder".to_string(),
        };
        let seed_artifacts: Vec<(&'static str, Arc<dyn Any + Send + Sync>)> =
            vec![(coder_phase::CODER_CONTEXT_ARTIFACT, Arc::new(ctx) as Arc<dyn Any + Send + Sync>)];

        let registry = crew::step_kinds::StepKindRegistry::new();
        registry.register(Arc::new(coder_phase::MissionWorktreeStepKind)).unwrap();

        let task = crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "t1".to_string(),
            phase_id: "p-test".to_string(),
            description: "worktree".to_string(),
            display_name: None,
            step_ids: vec!["s1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let step = Step {
            id: "s1".to_string(),
            task_id: "t1".to_string(),
            gate: None,
            kind: "mission.worktree".to_string(),
            status: NodeStatus::Planned,
            config: serde_json::json!(null),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let mut steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into_iter().collect();
        let tasks: BTreeMap<String, crew::types::Task> = [(task.id.clone(), task)].into_iter().collect();

        let facts = crew::step_kinds::Facts::default();
        let est = crew::step_kinds::FixedEstimator::default();
        let report = crew::scheduler::run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &registry,
            &facts,
            &est,
            &|| {
                panic!(
                    "mission.worktree needs no model residency: the host factory must never \
                     be called"
                )
            },
            &mut |r| {
                let _ = flow::record(r);
            },
            &mut |_step| {},
            None,
            None,
            &seed_artifacts,
        )
        .expect("the worktree step must complete against a real git repo");

        assert_eq!(steps["s1"].status, NodeStatus::Complete, "the worktree step must reach Complete");
        assert!(wt_path.exists(), "sanity: the worktree must actually have been created on disk");

        assert_eq!(report.step_records.len(), 1);
        assert_eq!(report.step_records[0].kind, "mission.worktree");

        let records = read_all_flow_records();
        let timing: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| r.get("action").and_then(|v| v.as_str()) == Some("step.timing"))
            .collect();
        assert_eq!(
            timing.len(),
            1,
            "expected exactly one \"step timing\" record for the coder-phase worktree step, \
             got: {records:#?}"
        );
        assert_eq!(timing[0]["payload"]["kind"], serde_json::json!("mission.worktree"));
        assert_eq!(timing[0]["payload"]["step_id"], serde_json::json!("s1"));
        assert_eq!(timing[0]["source"], serde_json::json!("scheduler"));
        let wall_ms = timing[0]["payload"]["wall_ms"].as_u64().expect("a real, present duration");
        assert!(
            wall_ms > 0,
            "a real `git worktree add` subprocess must take a measurable, non-zero amount of \
             time, got {wall_ms}ms"
        );

        let step_result: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| r.get("action").and_then(|v| v.as_str()) == Some("step.result"))
            .collect();
        assert_eq!(step_result.len(), 1, "the worktree kind's own step-result companion must still fire");
        assert_eq!(step_result[0]["payload"]["kind"], serde_json::json!("mission.worktree"));

        drop(guard);
    }

    /// The expected set is a ceiling, not an equality: a new inert knob in a shipped config goes red. Why: #2384.
    #[test]
    fn no_shipped_config_declares_an_input_nothing_consumes() {
        let expected: &[(&str, &str)] = &[];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("templates/builtin/mission-configs");
        let mut seen: Vec<(String, String)> = Vec::new();
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("the shipped mission-config directory exists")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        entries.sort();
        for path in entries {
            let raw = std::fs::read_to_string(&path).expect("readable");
            let config: mission_config::MissionConfig =
                serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            for name in mission_config::unreferenced_inputs(&config, &launcher_inputs(LAUNCHER_CONSUMED_INPUTS, &config)) {
                seen.push((config.id.clone(), name));
            }
        }
        let unexpected: Vec<&(String, String)> = seen
            .iter()
            .filter(|(id, name)| !expected.contains(&(id.as_str(), name.as_str())))
            .collect();
        assert!(
            unexpected.is_empty(),
            "shipped mission config(s) declare an input no step references and this launcher \
             does not read: {unexpected:?} — reference it as a `{{{{name}}}}` in a step config, \
             mark it `\"ignored\": true` with an `ignored_reason`, or delete it"
        );
    }

    /// Why: #2384.
    #[test]
    fn the_reference_check_reads_the_unpruned_document() {
        let raw = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("templates/builtin/mission-configs/crawl.json"),
        )
        .expect("crawl.json is shipped");
        let config: mission_config::MissionConfig = serde_json::from_str(&raw).expect("parses");
        let (pruned, _) = mission_config::prune::prune_with_selection(&config, &|_task| false);
        assert!(
            mission_config::unreferenced_inputs(&config, LAUNCHER_CONSUMED_INPUTS).is_empty(),
            "the declared document is clean"
        );
        assert!(
            !mission_config::unreferenced_inputs(&pruned, LAUNCHER_CONSUMED_INPUTS).is_empty(),
            "and a fully-pruned one is NOT — which is why the launcher passes the declared document"
        );
    }


    fn shipped_config(file: &str) -> mission_config::MissionConfig {
        let raw = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/builtin/mission-configs").join(file),
        )
        .expect("the config is shipped");
        serde_json::from_str(&raw).expect("parses")
    }

    fn rules_param(csv: &str) -> BTreeMap<String, serde_json::Value> {
        BTreeMap::from([("rules".to_string(), serde_json::Value::String(csv.to_string()))])
    }

    #[test]
    fn an_unknown_rule_is_refused_naming_each_with_its_closest_declared_rule() {
        let config = shipped_config("review.json");
        let err = prune_for_launch(&config, &rules_param("test-gap, swallowed-eror,test-gapp"))
            .expect_err("an unknown rule is refused")
            .to_string();
        assert!(err.contains("input `rules`") && err.contains("\"review\""), "{err}");
        assert!(err.contains("`swallowed-eror` is not declared; the closest is `swallowed-error`"), "{err}");
        assert!(err.contains("`test-gapp` is not declared; the closest is `test-gap`"), "{err}");
        assert!(!err.contains("`test-gap` is not declared"), "a declared rule is never listed: {err}");
        assert!(err.contains("Declared rules: `existing-solution`"), "{err}");
    }

    #[test]
    fn declared_rules_and_an_empty_selection_prune_as_before() {
        let config = shipped_config("review.json");
        let (_, one) = prune_for_launch(&config, &rules_param("test-gap")).expect("a declared rule passes");
        let (_, none) = prune_for_launch(&config, &rules_param("")).expect("the explicit no-op passes");
        let (_, all) = prune_for_launch(&config, &BTreeMap::new()).expect("no selection passes");
        assert!(none.pruned.len() > one.pruned.len(), "the empty selection prunes every rule task");
        assert!(one.pruned.len() > all.pruned.len(), "one rule prunes the others");
    }

    /// Why: #3631.
    #[test]
    fn a_disabled_rule_task_still_counts_as_declared() {
        let mut config = shipped_config("crawl.json");
        let task = config
            .phases
            .iter_mut()
            .flat_map(|p| p.tasks.iter_mut())
            .find(|t| task_declares_rule(t).as_deref() == Some("swallowed-error"))
            .expect("crawl declares swallowed-error");
        task.enabled = Some(false);
        assert!(prune_for_launch(&config, &rules_param("swallowed-error")).is_ok());
    }

    #[test]
    fn a_document_with_no_rule_tasks_refuses_any_named_rule() {
        let config = shipped_config("coder-phase.json");
        let err = prune_for_launch(&config, &rules_param("swallowed-error")).expect_err("refused").to_string();
        assert!(err.contains("`swallowed-error` is not declared\n"), "no closest to name: {err}");
        assert!(err.contains("Declared rules: (none)."), "{err}");
    }

    // `--timeout` omitted touches nothing; explicit overwrites unconditionally. Why: #2595.

    fn crawl_unit_step(id: &str, config: serde_json::Value) -> crew::types::Step {
        crew::types::Step {
            id: id.to_string(),
            task_id: format!("{id}-task"),
            gate: None,
            kind: darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND.to_string(),
            status: NodeStatus::Planned,
            config,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }


    #[test]
    fn stamp_unit_timeout_omitted_flag_leaves_an_absent_value_absent() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::json!({"plan": "p", "unit": "u1"})));
        stamp_unit_timeout(&mut steps, None);
        assert!(
            steps["u1"].config.get("timeout_seconds").is_none(),
            "an omitted --timeout must leave config.timeout_seconds ABSENT, not filled with a \
             collapsed default — got {:?}",
            steps["u1"].config
        );
        assert_eq!(steps["u1"].config.get("plan").and_then(|v| v.as_str()), Some("p"));
    }

    #[test]
    fn stamp_unit_timeout_omitted_flag_leaves_an_explicit_null_null() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::json!({"timeout_seconds": null})));
        stamp_unit_timeout(&mut steps, None);
        assert!(
            steps["u1"].config.get("timeout_seconds").is_some_and(|v| v.is_null()),
            "an omitted --timeout must not touch an explicit null either — got {:?}",
            steps["u1"].config
        );
    }

    #[test]
    fn stamp_unit_timeout_omitted_flag_never_touches_an_explicit_template_value() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::json!({"timeout_seconds": 45})));
        stamp_unit_timeout(&mut steps, None);
        assert_eq!(
            steps["u1"].config.get("timeout_seconds").and_then(|v| v.as_u64()),
            Some(45),
            "an omitted --timeout must never touch a hand-authored per-unit timeout_seconds"
        );
    }

    #[test]
    fn stamp_unit_timeout_omitted_flag_handles_a_null_config() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::Value::Null));
        stamp_unit_timeout(&mut steps, None);
        assert_eq!(
            steps["u1"].config,
            serde_json::Value::Null,
            "an omitted --timeout must not even allocate a config object — got {:?}",
            steps["u1"].config
        );
    }


    #[test]
    fn stamp_unit_timeout_explicit_flag_fills_in_an_absent_value() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::json!({"plan": "p", "unit": "u1"})));
        stamp_unit_timeout(&mut steps, Some(900));
        assert_eq!(
            steps["u1"].config.get("timeout_seconds").and_then(|v| v.as_u64()),
            Some(900),
            "an absent config.timeout_seconds must be filled from an explicit --timeout; got {:?}",
            steps["u1"].config
        );
        assert_eq!(steps["u1"].config.get("plan").and_then(|v| v.as_str()), Some("p"));
    }

    #[test]
    fn stamp_unit_timeout_explicit_flag_treats_an_explicit_null_as_absent() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::json!({"timeout_seconds": null})));
        stamp_unit_timeout(&mut steps, Some(900));
        assert_eq!(steps["u1"].config.get("timeout_seconds").and_then(|v| v.as_u64()), Some(900));
    }

    #[test]
    fn stamp_unit_timeout_explicit_flag_overwrites_an_explicit_template_value() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::json!({"timeout_seconds": 45})));
        stamp_unit_timeout(&mut steps, Some(900));
        assert_eq!(
            steps["u1"].config.get("timeout_seconds").and_then(|v| v.as_u64()),
            Some(900),
            "an explicit --timeout must overwrite a hand-authored per-unit timeout_seconds outright"
        );
    }

    #[test]
    fn stamp_unit_timeout_explicit_flag_handles_a_null_config() {
        let mut steps = BTreeMap::new();
        steps.insert("u1".to_string(), crawl_unit_step("u1", serde_json::Value::Null));
        stamp_unit_timeout(&mut steps, Some(900));
        assert_eq!(steps["u1"].config.get("timeout_seconds").and_then(|v| v.as_u64()), Some(900));
    }

    #[test]
    fn stamp_unit_timeout_explicit_flag_never_clobbers_a_non_object_non_null_config() {
        for bad in [
            serde_json::json!("not-an-object"),
            serde_json::json!(42),
            serde_json::json!(["a", "b"]),
            serde_json::json!(true),
        ] {
            let mut steps = BTreeMap::new();
            steps.insert("u1".to_string(), crawl_unit_step("u1", bad.clone()));
            stamp_unit_timeout(&mut steps, Some(900));
            assert_eq!(
                steps["u1"].config, bad,
                "a non-object, non-null config must be left completely untouched; got {:?}",
                steps["u1"].config
            );
        }
    }

    #[test]
    fn stamp_unit_timeout_ignores_every_other_step_kind() {
        // A second dispatching non-unit kind, so a mutant stamping every kind but the coder goes red. Why: #2595.
        let mut steps = BTreeMap::new();
        for (id, kind) in [("s1", "mission.coder"), ("s2", "dispatch.internal")] {
            steps.insert(
                id.to_string(),
                crew::types::Step {
                    id: id.to_string(),
                    task_id: format!("{id}-task"),
                    gate: None,
                    kind: kind.to_string(),
                    status: NodeStatus::Planned,
                    config: serde_json::json!({}),
                    started_ts: None,
                    completed_ts: None,
                    output: None,
                    stop_reason: None,
                },
            );
        }
        stamp_unit_timeout(&mut steps, Some(900));
        for id in ["s1", "s2"] {
            assert!(
                steps[id].config.get("timeout_seconds").is_none(),
                "a non-dispatch.unit step (`{id}`, kind `{}`) must be untouched by this stamp; got {:?}",
                steps[id].kind,
                steps[id].config
            );
        }
    }

    // Two templates from one producer, so a mutant stamping only the first batch goes red. Why: #2595.
    type TwoTemplateCrawlPhaseFixture = (
        mission_config::PhaseConfig,
        BTreeMap<String, Vec<String>>,
        BTreeMap<String, crew::types::Task>,
        BTreeMap<String, crew::types::Step>,
    );

    fn two_template_crawl_phase_fixture() -> TwoTemplateCrawlPhaseFixture {
        let dir = TempDir::new().unwrap();
        // Leaked so the path outlives the fixture; harmless inside one test body.
        let plan_path = Box::leak(Box::new(dir.keep())).join("plan.json");
        std::fs::write(&plan_path, r#"{"units":[{"id":"u1"}]}"#).unwrap();

        let mut tasks_by_id = BTreeMap::new();
        tasks_by_id.insert(
            "plan-task".to_string(),
            crew::types::Task {
                repo_root: None,
                branch: None,
                id: "plan-task".to_string(),
                phase_id: "plan-phase".to_string(),
                description: String::new(),
                display_name: None,
                step_ids: vec!["plan-step".to_string()],
                depends_on: vec![],
                reads: vec![],
                run_on: vec!["complete".to_string()],
                role_id: None,
                profile_name: None,
                workdir: None,
                image: None,
            },
        );

        let mut steps = BTreeMap::new();
        steps.insert(
            "plan-step".to_string(),
            crew::types::Step {
                id: "plan-step".to_string(),
                task_id: "plan-task".to_string(),
                gate: None,
                kind: "crawl.plan".to_string(),
                status: NodeStatus::Complete,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: Some(plan_path.to_string_lossy().to_string()),
                stop_reason: None,
            },
        );

        let phase: mission_config::PhaseConfig = serde_json::from_value(serde_json::json!({
            "id": "crawl-phase",
            "tasks": [
                {
                    "id": "unit-rule-a",
                    "role_id": "crawler",
                    "grow": {
                        "from": "plan-task",
                        "items": "units",
                        "id": "{{item.id}}",
                        "config": { "plan": "{{from.output}}", "unit": "{{item.id}}", "rule": "rule-a" }
                    },
                    "steps": [{"id": "unit-rule-a-step", "kind": "dispatch.unit", "config": {}}]
                },
                {
                    "id": "unit-rule-b",
                    "role_id": "crawler",
                    "grow": {
                        "from": "plan-task",
                        "items": "units",
                        "id": "{{item.id}}",
                        "config": { "plan": "{{from.output}}", "unit": "{{item.id}}", "rule": "rule-b" }
                    },
                    "steps": [{"id": "unit-rule-b-step", "kind": "dispatch.unit", "config": {}}]
                }
            ]
        }))
        .expect("phase config parses");

        let mut real_task_ids = BTreeMap::new();
        real_task_ids.insert("plan-task".to_string(), vec!["plan-task".to_string()]);

        (phase, real_task_ids, tasks_by_id, steps)
    }

    #[test]
    fn grow_phase_refuses_a_grown_copy_whose_config_breaks_its_kinds_rule() {
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let declared_inputs = std::collections::BTreeSet::new();
        let collected = BTreeMap::new();
        for (draws, refused) in [(0, true), (2, false)] {
            let (mut phase, real_task_ids, tasks_by_id, steps) = two_template_crawl_phase_fixture();
            let grow = phase.tasks[0].grow.as_mut().unwrap();
            grow.config.as_object_mut().unwrap().insert("draws".to_string(), serde_json::json!(draws));
            let grown = grow_phase(&crate::test_run(), &phase, "crawl-phase", &real_task_ids, &tasks_by_id, &steps, all_known, &declared_inputs, &collected, None);
            match (refused, grown) {
                (true, Err(e)) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains("unit-rule-a") && msg.contains("config.draws must be >= 1, got 0"), "{msg}");
                }
                (false, Ok(batches)) => assert_eq!(batches.len(), 2),
                (refused, other) => panic!("draws={draws}: refused expected {refused}, got {:?}", other.map(|b| b.len())),
            }
        }
    }

    #[test]
    fn grow_phase_explicit_flag_stamps_every_grown_crawl_unit_step_across_two_templates() {
        let (phase, real_task_ids, tasks_by_id, steps) = two_template_crawl_phase_fixture();
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let declared_inputs = std::collections::BTreeSet::new();
        let collected = BTreeMap::new();

        let batches = grow_phase(
            &crate::test_run(),
            &phase,
            "crawl-phase",
            &real_task_ids,
            &tasks_by_id,
            &steps,
            all_known,
            &declared_inputs,
            &collected,
            Some(900),
        )
        .expect("grow_phase must succeed against a valid plan artifact");

        assert_eq!(batches.len(), 2, "two grow templates declared, two batches expected");
        for (event, grown_tasks, grown_steps, producer_error) in &batches {
            assert!(producer_error.is_none(), "the producer completed; there is no producer error");
            assert_eq!(grown_tasks.len(), 1, "the plan named exactly one unit per template");
            let grown_step = grown_steps
                .values()
                .find(|s| s.kind == darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND)
                .unwrap_or_else(|| panic!("template `{}` must grow a dispatch.unit step", event.task_template));
            assert_eq!(
                grown_step.config.get("timeout_seconds").and_then(|v| v.as_u64()),
                Some(900),
                "grow_phase must stamp an explicit --timeout onto EVERY grown dispatch.unit step, \
                 not just the first template's batch (template `{}`); got config {:?}",
                event.task_template,
                grown_step.config
            );
        }
    }

    #[test]
    fn grow_phase_omitted_flag_leaves_every_grown_crawl_unit_step_untouched() {
        let (phase, real_task_ids, tasks_by_id, steps) = two_template_crawl_phase_fixture();
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let declared_inputs = std::collections::BTreeSet::new();
        let collected = BTreeMap::new();

        let batches = grow_phase(
            &crate::test_run(),
            &phase,
            "crawl-phase",
            &real_task_ids,
            &tasks_by_id,
            &steps,
            all_known,
            &declared_inputs,
            &collected,
            None,
        )
        .expect("grow_phase must succeed against a valid plan artifact");

        assert_eq!(batches.len(), 2, "two grow templates declared, two batches expected");
        for (event, grown_tasks, grown_steps, producer_error) in &batches {
            assert!(producer_error.is_none(), "the producer completed; there is no producer error");
            assert_eq!(grown_tasks.len(), 1, "the plan named exactly one unit per template");
            let grown_step = grown_steps
                .values()
                .find(|s| s.kind == darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND)
                .unwrap_or_else(|| panic!("template `{}` must grow a dispatch.unit step", event.task_template));
            assert!(
                grown_step.config.get("timeout_seconds").is_none(),
                "grow_phase must NOT stamp anything onto a grown dispatch.unit step when --timeout \
                 was omitted (template `{}`): the standing env/config/600 tier must decide; got \
                 config {:?}",
                event.task_template,
                grown_step.config
            );

            // Stops at the shared parse boundary: the dispatch resolver is private to its crate. Why: #2595.
            let cfg = darkmux_lab::crawl::unit_step::UnitStepConfig::from_step(grown_step)
                .expect("a grown unit's config must still parse");
            assert_eq!(
                cfg.timeout_seconds, None,
                "template `{}`: an omitted --timeout must leave \
                 UnitStepConfig::timeout_seconds (-> DispatchOpts::timeout_override_seconds) at \
                 None, so effective_inactivity_timeout_seconds resolves the standing env/config/ \
                 built-in tier instead of reporting a false `cli` provenance",
                event.task_template
            );
        }
    }

    type FixtureEdit = fn(&mut TwoTemplateCrawlPhaseFixture);

    fn grow_fixture_error(edit: impl FnOnce(&mut TwoTemplateCrawlPhaseFixture), all_known: &[&str]) -> String {
        let mut fixture = two_template_crawl_phase_fixture();
        edit(&mut fixture);
        let (phase, real_task_ids, tasks_by_id, steps) = fixture;
        let declared_inputs = std::collections::BTreeSet::new();
        let collected = BTreeMap::new();
        let grown = grow_phase(&crate::test_run(), &phase, "crawl-phase", &real_task_ids, &tasks_by_id, &steps, all_known, &declared_inputs, &collected, None);
        match grown {
            Ok(_) => panic!("the grow is refused"),
            Err(e) => format!("{e:#}"),
        }
    }

    #[test]
    fn grow_phase_refuses_a_template_whose_producer_link_is_missing_naming_the_link() {
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let cases: [(&str, FixtureEdit); 5] = [
            ("which minted no task in this run", |f| {
                f.1.clear();
            }),
            ("(real id `plan-task`), which has not run", |f| {
                f.2.clear();
            }),
            ("which has no steps and so produces no output", |f| {
                f.2.get_mut("plan-task").unwrap().step_ids.clear();
            }),
            ("whose last step `plan-step` is not in this run's graph", |f| {
                f.3.clear();
            }),
            ("whose last step `plan-step` completed with no output", |f| {
                f.3.get_mut("plan-step").unwrap().output = Some("  ".to_string());
            }),
        ];
        for (expected, edit) in cases {
            let msg = grow_fixture_error(edit, all_known);
            assert!(msg.starts_with("mission launch: task `unit-rule-a` grows from `plan-task`"), "{msg}");
            assert!(msg.contains(expected), "expected `{expected}` in: {msg}");
        }
    }

    #[test]
    fn grow_phase_refuses_a_producer_output_it_cannot_read_items_from() {
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let msg = grow_fixture_error(|f| f.3.get_mut("plan-step").unwrap().output = Some("/nonexistent/darkmux-plan.json".to_string()), all_known);
        assert!(msg.starts_with("mission launch: task `unit-rule-a` grows from `plan-task`, whose output names `/nonexistent/darkmux-plan.json`"), "{msg}");
        let msg = grow_fixture_error(|f| f.3.get_mut("plan-step").unwrap().output = Some(r#"{"other":[]}"#.to_string()), all_known);
        assert!(msg.starts_with("mission launch: growing task `unit-rule-a`: "), "{msg}");
    }

    #[test]
    fn grow_phase_refuses_a_grown_step_whose_kind_this_launcher_cannot_construct() {
        let msg = grow_fixture_error(|_| {}, &["crawl.plan"]);
        assert_eq!(
            msg,
            "mission launch: task `unit-rule-a` grew step `unit-rule-a-step-u1` of kind `dispatch.unit`, which this launcher cannot construct"
        );
    }

    #[test]
    fn grow_phase_grows_zero_copies_from_a_producer_that_did_not_complete() {
        let (phase, real_task_ids, tasks_by_id, mut steps) = two_template_crawl_phase_fixture();
        steps.get_mut("plan-step").unwrap().status = NodeStatus::Error;
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let batches = grow_phase(&crate::test_run(), &phase, "crawl-phase", &real_task_ids, &tasks_by_id, &steps, all_known, &Default::default(), &BTreeMap::new(), Some(900))
            .expect("an errored producer grows zero copies, never refuses the launch");
        assert_eq!(batches.len(), 2);
        for (event, grown_tasks, grown_steps, producer_error) in &batches {
            assert_eq!((event.phase.as_str(), event.from.as_str(), event.source.as_str()), ("crawl-phase", "plan-task", "plan-step"));
            assert_eq!((event.items, event.minted.len(), grown_tasks.len(), grown_steps.len()), (0, 0, 0, 0));
            let err = producer_error.as_ref().expect("the producer's failure is carried");
            assert_eq!((err.step_id.as_str(), err.status), ("plan-step", NodeStatus::Error));
        }
    }

    // Why: #2595.
    #[test]
    fn a_statically_declared_crawl_unit_step_is_stamped_when_the_flag_is_explicit() {
        let cfg: mission_config::MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "m", "name": "M", "schema_version": "3.2", "inputs": [],
            "phases": [{"id": "p", "tasks": [{"id": "t", "role_id": "crawler", "steps": [
                {"id": "s", "kind": "dispatch.unit", "config": {"plan": "/p.json", "unit": "u1"}}
            ]}]}]
        }))
        .expect("config parses");
        let (_tasks, mut all_steps, _warnings) =
            mission_config::interpret(&cfg, &mission_config::LaunchParams::default())
                .expect("a static dispatch.unit step interprets cleanly");
        stamp_unit_timeout(&mut all_steps, Some(900));
        let step = all_steps
            .values()
            .find(|s| s.kind == darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND)
            .expect("the static dispatch.unit step must survive interpret");
        assert_eq!(
            step.config.get("timeout_seconds").and_then(|v| v.as_u64()),
            Some(900),
            "a statically-declared dispatch.unit step must be stamped the SAME way a grown one is: \
             got config {:?}",
            step.config
        );
    }

    #[test]
    fn a_statically_declared_crawl_unit_step_is_untouched_when_the_flag_is_omitted() {
        let cfg: mission_config::MissionConfig = serde_json::from_value(serde_json::json!({
            "id": "m", "name": "M", "schema_version": "3.2", "inputs": [],
            "phases": [{"id": "p", "tasks": [{"id": "t", "role_id": "crawler", "steps": [
                {"id": "s", "kind": "dispatch.unit", "config": {"plan": "/p.json", "unit": "u1"}}
            ]}]}]
        }))
        .expect("config parses");
        let (_tasks, mut all_steps, _warnings) =
            mission_config::interpret(&cfg, &mission_config::LaunchParams::default())
                .expect("a static dispatch.unit step interprets cleanly");
        stamp_unit_timeout(&mut all_steps, None);
        let step = all_steps
            .values()
            .find(|s| s.kind == darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND)
            .expect("the static dispatch.unit step must survive interpret");
        assert!(
            step.config.get("timeout_seconds").is_none(),
            "an omitted --timeout must leave a statically-declared dispatch.unit step's config \
             untouched too: got {:?}",
            step.config
        );
    }
}

#[cfg(test)]
#[path = "mission_launch_input_tests.rs"]
mod input_tests;

