//! The launch-owned worktree, coder and QA steps of `mission launch coder-phase`, and its terminals.
//! It stops at a gate: adjudicating findings and merging belong to the orchestrator and operator. Why: #1426, #44.

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use darkmux_types::host_git::HostGit;
use std::path::{Path, PathBuf};

use crate::crew;
use crate::fleet;
use crate::flow;
use crate::phase_teardown::{
    commits_only_here, delete_command, files_git_skips, mission_made_branch, remove_worktree, settle_branch, what_is_at,
    what_it_holds, AtPath,
};
use darkmux_types::session_id::{RunId, SessionId};
use darkmux_flow::payload::{MissionRunTerminalPayload, StepResultPayload};
use darkmux_types::style;
use darkmux_types::user_files::{escape_text, escape_text_keeping_lines};

/// Mission-level events outside the step graph: the whole-mission teardown. Best-effort. Why: #1463.
fn emit_run_record(
    level: flow::Level,
    session: &SessionId,
    phase_id: &str,
    payload: darkmux_flow::Payload,
) {
    let _ = flow::record(crew::dispatch::build_session_record(level, "mission-run", session, Some(phase_id), payload));
}

/// The kind-specific companion to the scheduler's step bookends: one action, with `kind` and a free-form `payload`. Why: #1230.
pub(crate) fn emit_step_result(
    level: flow::Level,
    session: &SessionId,
    phase_id: &str,
    payload: StepResultPayload,
) {
    let _ = flow::record(crew::dispatch::build_session_record(
        level,
        "mission-run",
        session,
        Some(phase_id),
        darkmux_flow::Payload::StepResult(payload),
    ));
}

/// Never `--show-toplevel`: inside a phase worktree that is the phase dir, and launch and teardown must agree on
/// the repo name. Why: #846, #3800.
pub(crate) fn repo_root() -> Result<PathBuf> {
    let here = std::env::current_dir().context("reading the current directory")?;
    darkmux_types::checkout::main_repository(&here).ok_or_else(|| {
        anyhow!(
            "`darkmux mission` must be invoked from inside a git repository. cd into the engagement's \
             repo first."
        )
    })
}

/// Outside the main working tree: git refuses a nested worktree, and teardown recomputes the path.
fn worktree_path(repo_root: &Path, phase_id: &str) -> PathBuf {
    let repo_name = repo_root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".to_string());
    darkmux_types::workdir::worktrees_base_dir()
        .join(repo_name)
        .join(phase_id)
}

/// The phase id is already validated as a safe git ref component.
fn branch_name(phase_id: &str) -> String {
    format!("darkmux/{phase_id}")
}

/// Launch and teardown both resolve the branch here, so they agree; a template that cannot expand falls back. Why: #816.
fn conventions_branch(
    phase: &crew::types::Phase,
    mission: &crew::types::Mission,
    conv: Option<&crate::conventions::Conventions>,
) -> String {
    let default = branch_name(&phase.id);
    let Some(template) = conv.and_then(|c| c.branch_template.as_deref()) else {
        return default;
    };
    let vars = crate::conventions::Vars {
        ticket: mission.ticket.as_deref(),
        phase: &phase.id,
        mission: &mission.id,
        subject: "",
    };
    match crate::conventions::expand(template, &vars) {
        Some(b) if crate::conventions::valid_branch(&b) => b,
        Some(b) => {
            eprintln!(
                "darkmux: warning: conventions branch_template expanded to an invalid git ref ({b:?}); using `{default}`"
            );
            default
        }
        None => {
            eprintln!(
                "darkmux: warning: conventions branch_template references {{ticket}} but mission `{}` has no ticket (set one: a `ticket` key on the mission config); using `{default}`",
                mission.id
            );
            default
        }
    }
}

/// Phases are strictly linear: the first `Planned` phase whose predecessors are all `Complete`. Why: #1341.
fn select_phase(
    phases: &[crew::types::Phase],
    mission_phase_ids: &[String],
    mission_id: &str,
    explicit: Option<&str>,
) -> Result<crew::types::Phase> {
    use crew::types::PhaseStatus;

    if let Some(id) = explicit {
        let s = phases
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow::anyhow!("phase `{id}` not found"))?;
        if s.mission_id != mission_id {
            bail!(
                "phase `{id}` belongs to mission `{}`, not `{mission_id}`",
                s.mission_id
            );
        }
        if matches!(s.status, PhaseStatus::Complete) {
            bail!("phase `{id}` is already Complete (terminal): nothing to run");
        }
        return Ok(s.clone());
    }

    let phase_by_id: std::collections::BTreeMap<&str, &crew::types::Phase> =
        phases.iter().map(|p| (p.id.as_str(), p)).collect();

    let mut ready: Vec<&crew::types::Phase> = Vec::new();
    let mut all_prior_complete = true;
    for phase_id in mission_phase_ids {
        let Some(phase) = phase_by_id.get(phase_id.as_str()) else { continue };
        if all_prior_complete && phase.status == PhaseStatus::Planned {
            ready.push(phase);
            break;
        }
        if phase.status != PhaseStatus::Complete {
            all_prior_complete = false;
        }
    }

    match ready.as_slice() {
        [] => bail!(
            "mission `{mission_id}` has no ready phase to run (need a Planned phase whose \
             predecessor in mission order is Complete). Pass `--phase <id>` to target one \
             explicitly, or check `darkmux mission show {mission_id}`."
        ),
        [one] => Ok((*one).clone()),
        many => {
            let ids: Vec<&str> = many.iter().map(|s| s.id.as_str()).collect();
            bail!(
                "mission `{mission_id}` has {} ready phases ({}): unexpected for a strictly \
                 linear mission (hand-edited JSON?). This resolves one phase at a time: \
                 pass `--phase <id>` to choose.",
                many.len(),
                ids.join(", ")
            )
        }
    }
}

/// An existing worktree path is a bail, never clobbered: the operator decides.
fn add_worktree(repo_root: &Path, wt_path: &Path, branch: &str, base: &str) -> Result<()> {
    if wt_path.exists() {
        bail!(
            "worktree already exists at {}: a previous `mission launch coder-phase` for this \
             phase hasn't been finalized or torn down. Inspect it, run \
             `darkmux mission finalize <mission>` once its work is merged, `darkmux mission abort \
             <mission>` to discard the mission (both keep a worktree with work found nowhere else, \
             and print how to delete it), or `git worktree remove {}` to discard just this worktree.",
            wt_path.display(),
            wt_path.display()
        );
    }
    if let Some(parent) = wt_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating worktree parent dir {}", parent.display()))?;
    }
    let out = HostGit::trusted(repo_root)
        .output(&["worktree", "add", "-b", branch, &wt_path.to_string_lossy(), base])
        .context("running `git worktree add`")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "git worktree add failed (base `{base}`, branch `{branch}`): {}",
            stderr.trim()
        );
    }
    Ok(())
}

// Rich per-step results ride the run-scoped `ArtifactBus`: they do not fit `StepOutcome.output`. Why: #1530.

use crew::step_config::{load, ConfigKind, MissionCoderConfig};
use crew::step_kinds::{resolve_local_seat, CwdPolicy, Port, SeatClaim, StepKind, StepOutcome, StepRunCtx};
use std::any::Any;
use std::sync::{Arc, Mutex};

// The caller seeds its own `Arc` clone of each slot before the graph runs, and reads it back after.
// The defaults below are only a safety net. Why: #1530.
pub(crate) const CODER_RESULT_ARTIFACT: &str = "coder.result";
pub(crate) const CODER_VERIFY_RESULT_ARTIFACT: &str = "coder.verify-result";

fn make_coder_result_artifact() -> Arc<dyn Any + Send + Sync> {
    Arc::new(Mutex::new(None::<CoderStepResult>))
}

fn make_coder_verify_result_artifact() -> Arc<dyn Any + Send + Sync> {
    Arc::new(Mutex::new(
        None::<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>,
    ))
}

// The run's identity rides the bus so the three kinds stay stateless; one kind's own data goes in its `Step.config`. Why: #1530.
pub(crate) const CODER_CONTEXT_ARTIFACT: &str = "coder.context";

/// Always overwritten by the caller-seed before any step reads it. Why: #1530.
#[derive(Clone, Default)]
pub(crate) struct CoderPhaseContext {
    pub(crate) repo_root: PathBuf,
    pub(crate) wt_path: PathBuf,
    pub(crate) branch: String,
    pub(crate) base: String,
    pub(crate) mission_id: String,
    pub(crate) phase_id: String,
    pub(crate) role: String,
}

fn make_coder_context_artifact() -> Arc<dyn Any + Send + Sync> {
    Arc::new(CoderPhaseContext::default())
}

/// Stays Tier 3: the `/diff` endpoint depends on its exact `mission.worktree` record. Why: #1352.
pub(crate) struct MissionWorktreeStepKind;

impl StepKind for MissionWorktreeStepKind {
    /// Needs no model residency, so it never queues behind an endpoint's concurrency limit. Why: #2394.
    fn seat(
        &self,
        _step: &crew::types::Step,
        _task: &crew::types::Task,
        _input: &std::collections::BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        SeatClaim::NoModel
    }

    fn id(&self) -> &'static str {
        ConfigKind::MissionWorktree.id()
    }

    fn display_name(&self) -> &'static str {
        "Worktree"
    }

    /// The graph's first step provides the context; `Port::data` is annotation only, the real dependency is `depends_on`. Why: #1530.
    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 2] =
            [Port::data("worktree"), Port::artifact(CODER_CONTEXT_ARTIFACT, make_coder_context_artifact)];
        &PORTS
    }

    /// So an abort during the checkout finds, and deletes, what git made. Why: #3743.
    fn result_outlives_abort(&self) -> bool {
        true
    }

    /// Runs against `ctx.repo_root`, resolved at launch; not a builtins member, so audited by hand. Why: #2577.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(
        &self,
        step: &crew::types::Step,
        _task: &crew::types::Task,
        _input: &std::collections::BTreeMap<String, String>,
        run_ctx: &StepRunCtx,
    ) -> Result<StepOutcome> {
        let ctx = run_ctx
            .artifact::<CoderPhaseContext>(CODER_CONTEXT_ARTIFACT)
            .expect("register_coder_phase_kinds seeds the coder.context artifact before the graph runs");
        let session = SessionId::phase(run_ctx.run_id().clone(), &ctx.phase_id);
        add_worktree(&ctx.repo_root, &ctx.wt_path, &ctx.branch, &ctx.base)?;

        println!(
            "{}",
            style::success(&format!("✓ worktree ready at {}", ctx.wt_path.display()))
        );
        emit_step_result(
            flow::Level::Info,
            &session,
            &ctx.phase_id,
            StepResultPayload {
                role: Some(ctx.role.to_string()),
                base: Some(ctx.base.to_string()),
                branch: Some(ctx.branch.to_string()),
                worktree: Some(ctx.wt_path.display().to_string()),
                ..StepResultPayload::new(&step.id, "mission.worktree")
            },
        );

        Ok(StepOutcome {
            output: ctx.wt_path.display().to_string(),
            flow_records: Vec::new(),
            degraded: None,
        })
    }
}

/// Rides the bus: it does not fit `StepOutcome.output`. Why: #1530.
pub(crate) struct CoderStepResult {
    pub(crate) failed_verifiers: Vec<darkmux_trajectory::FailedExec>,
    pub(crate) tokens_total: u64,
}

/// Calls `dispatch::dispatch` directly: `dispatch_routed` with no machine is identical, and fleet depends on crew.
/// A non-zero exit is a step `Err`, so verify is unreachable after a failed coder. Why: #1352, #1530.
pub(crate) struct MissionCoderStepKind;

impl StepKind for MissionCoderStepKind {
    fn id(&self) -> &'static str {
        ConfigKind::MissionCoder.id()
    }

    fn display_name(&self) -> &'static str {
        "Coder"
    }

    /// Reads the context `mission.worktree` provides, so it does not declare it again. Why: #1530.
    fn requires(&self) -> &'static [Port] {
        const PORTS: [Port; 2] =
            [Port::data("worktree"), Port::artifact(CODER_CONTEXT_ARTIFACT, make_coder_context_artifact)];
        &PORTS
    }

    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 2] =
            [Port::data("coder-output"), Port::artifact(CODER_RESULT_ARTIFACT, make_coder_result_artifact)];
        &PORTS
    }

    /// Spawns no subprocess; dispatches with an explicit workdir. Audited by hand. Why: #2577.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(
        &self,
        step: &crew::types::Step,
        _task: &crew::types::Task,
        _input: &std::collections::BTreeMap<String, String>,
        run_ctx: &StepRunCtx,
    ) -> Result<StepOutcome> {
        let result_slot = run_ctx
            .artifact::<Mutex<Option<CoderStepResult>>>(CODER_RESULT_ARTIFACT)
            .expect("register_coder_phase_kinds seeds the coder.result artifact before the graph runs");
        let ctx = run_ctx
            .artifact::<CoderPhaseContext>(CODER_CONTEXT_ARTIFACT)
            .expect("register_coder_phase_kinds seeds the coder.context artifact before the graph runs");
        let session = SessionId::phase(run_ctx.run_id().clone(), &ctx.phase_id);

        // Composed here, the brief's one call site. Why: #1546.
        // Caution freshness only sorts, inert while mission ids are minted per run; not if reuse returns. Why: #1503.
        let cfg: MissionCoderConfig = load(step, ConfigKind::MissionCoder)?;
        let stamped = |key: &str| {
            anyhow!("register_coder_phase_kinds always stamps `{key}` onto the coder step's config; step `{}` has none", step.id)
        };
        let injected_budget_chars = cfg.injected_budget_chars.ok_or_else(|| stamped("injected_budget_chars"))?.0 as usize;
        // Printed here: a step `Err` reaches no console, and the envelope would blame the dispatch. Why: #1546.
        let message = coder_brief_with_injected_context(
            &ctx.mission_id,
            &ctx.phase_id,
            &ctx.wt_path,
            injected_budget_chars,
        )
        .inspect_err(|e| {
            eprintln!("{}", style::error(&format!("✗ composing the coder brief failed: {e:#}")));
        })?;

        // Rebuilt fresh: `DispatchOpts` is not `Clone`. Why: #1530.
        let timeout_seconds = cfg.timeout_seconds.ok_or_else(|| stamped("timeout_seconds"))?.saturating_u32();
        let image = cfg.image;

        let opts = crew::dispatch::DispatchOpts {
            declared_runtimes: Default::default(),
            workdir_git_writable: false,
            finding_sites: None,
            // Why: #2914.
            allow_utility_model: false,
            remote_origin: None,
            live_channel: true,
            brief_refs: Vec::new(),
            workspace_read_only: false,
            record_context: None,
            resume_from: None,
            host_out: None,
            max_turns_override: None,
            timeout_override_seconds: None, // (#2480)
            role_id: ctx.role.clone(),
            message,
            session: session.clone(),
            timeout_seconds,
            skip_preflight: false,
            json: true,
            workdir: Some(ctx.wt_path.clone()),
            phase_id: Some(ctx.phase_id.clone()),
            machine: None,
            wait: true,
            compaction: crew::dispatch::CompactionDispatchArgs::default(),
            profile_name: None,
            config_path: None,
            force_container: false,
            max_completion_tokens: None,
            image,
            sandbox: None,
            model_base_url_override: None,
            // Attributes this seat's live records to the coder card: the dispatch runs under its phase's session. Why: #1483.
            step_id: Some(step.id.clone()),
            system_prompt_override: None,
            lab_inputs: None,
        };
        let result = crew::dispatch::dispatch(opts)?;
        if let Some(execution) = &result.execution {
            eprintln!(
                "{}",
                style::dim(&format!("darkmux coder-phase: role execution `{execution}`"))
            );
        }

        let tokens = coder_tokens(&result);

        if result.exit_code != 0 {
            let exit_code = result.exit_code;
            let why = coder_failure(&result);
            eprintln!("{}", escape_text_keeping_lines(result.stderr.trim_end()));
            eprintln!(
                "{}",
                style::error(&format!(
                    "✗ {why}\nThe worktree is left \
                     at {} for inspection. Re-launching `darkmux mission launch coder-phase` \
                     into it will refuse until you tear it down: \
                     `darkmux mission abort {} --phase {}`. That keeps the worktree if it holds \
                     work found nowhere else, and prints how to delete it.",
                    ctx.wt_path.display(),
                    ctx.mission_id,
                    ctx.phase_id,
                ))
            );
            print_token_line(&tokens);
            emit_step_result(
                flow::Level::Error,
                &session,
                &ctx.phase_id,
                StepResultPayload {
                    exit_code: Some(i64::from(exit_code)),
                    total_tokens: Some(tokens.total),
                    ..StepResultPayload::new(&step.id, "mission.coder")
                },
            );
            *result_slot.lock().expect("mission.coder result mutex poisoned") = Some(CoderStepResult {
                failed_verifiers: Vec::new(),
                tokens_total: tokens.total,
            });
            anyhow::bail!("{why}");
        }

        println!("{}", style::success("✓ coder dispatch complete"));
        print_token_line(&tokens);

        let failed_verifiers = parse_failed_verifiers(&result.stdout);
        emit_step_result(
            if failed_verifiers.is_empty() {
                flow::Level::Info
            } else {
                flow::Level::Warn
            },
            &session,
            &ctx.phase_id,
            StepResultPayload {
                count: Some(failed_verifiers.len() as u64),
                failed_verifiers: Some(failed_verifiers.clone()),
                total_tokens: Some(tokens.total),
                ..StepResultPayload::new(&step.id, "mission.coder")
            },
        );

        let stdout = result.stdout.clone();
        let tokens_total = tokens.total;
        *result_slot.lock().expect("mission.coder result mutex poisoned") = Some(CoderStepResult {
            failed_verifiers,
            tokens_total,
        });

        Ok(StepOutcome {
            output: stdout,
            flow_records: Vec::new(),
            degraded: None,
        })
    }

    /// Without the context there is no role to resolve: the claim names that. Why: #2394.
    fn seat(
        &self,
        _step: &crew::types::Step,
        _task: &crew::types::Task,
        _input: &std::collections::BTreeMap<String, String>,
        run_ctx: &StepRunCtx,
    ) -> SeatClaim {
        let Some(ctx) = run_ctx.artifact::<CoderPhaseContext>(CODER_CONTEXT_ARTIFACT) else {
            return SeatClaim::LocalModelUnresolved {
                reason: format!("no `{CODER_CONTEXT_ARTIFACT}` on the run's artifact bus"),
            };
        };
        resolve_local_seat(&ctx.role, None, None, &format!("mission-coder:{}", ctx.phase_id))
    }

}

/// The role is always `code-reviewer`, fixed inside `phase_review_output_at`. Stays Tier 3. Why: #1352.
pub(crate) struct MissionVerifyStepKind;

impl StepKind for MissionVerifyStepKind {
    fn id(&self) -> &'static str {
        ConfigKind::MissionVerify.id()
    }

    fn display_name(&self) -> &'static str {
        "Verify (QA)"
    }

    /// No `worktree` data port: it arrives through the context artifact, which `depends_on` could never meet. Why: #2312.
    fn requires(&self) -> &'static [Port] {
        const PORTS: [Port; 2] = [
            Port::data("coder-output"),
            Port::artifact(CODER_CONTEXT_ARTIFACT, make_coder_context_artifact),
        ];
        &PORTS
    }

    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 1] =
            [Port::artifact(CODER_VERIFY_RESULT_ARTIFACT, make_coder_verify_result_artifact)];
        &PORTS
    }

    /// The pipeline's sign-off gate: the gate outcome finds this step by it, not by id. Why: #1530.
    fn is_gate(&self) -> bool {
        true
    }

    /// Git runs against `ctx.wt_path`; audited by hand. Why: #2577.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(
        &self,
        _step: &crew::types::Step,
        // Never read: the reviewer is always `code-reviewer`, whose prompt names itself. Why: #1550.
        _task: &crew::types::Task,
        _input: &std::collections::BTreeMap<String, String>,
        run_ctx: &StepRunCtx,
    ) -> Result<StepOutcome> {
        let result_slot = run_ctx
            .artifact::<Mutex<Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>>>(
                CODER_VERIFY_RESULT_ARTIFACT,
            )
            .expect("register_coder_phase_kinds seeds the coder.verify-result artifact before the graph runs");
        let ctx = run_ctx
            .artifact::<CoderPhaseContext>(CODER_CONTEXT_ARTIFACT)
            .expect("register_coder_phase_kinds seeds the coder.context artifact before the graph runs");
        println!(
            "\n{}",
            style::header("▶ local QA: dispatching `code-reviewer` against the worktree diff…")
        );

        // The run had the worktree mounted read-write: git reads it through the main repository's git dir. Why: #3457.
        let review = worktree_host_git(&ctx.repo_root, &ctx.wt_path).and_then(|git| {
            crate::phase_review::phase_review_output_at(&git, Some(&ctx.base), Some(&ctx.phase_id))
        });
        match review {
            Ok(review) => {
                print_review_summary(&review);
                let verdict = review.verdict.to_string();
                *result_slot.lock().expect("mission.verify result mutex poisoned") = Some(Ok(review));
                Ok(StepOutcome {
                    output: verdict,
                    flow_records: Vec::new(),
                    degraded: None,
                })
            }
            Err(e) => {
                let msg = format!("{e:#}");
                eprintln!(
                    "{}",
                    style::warn(&format!(
                        "⚠ QA could not run ({msg}). The coder's work is in the worktree: review \
                         the diff manually before shipping."
                    ))
                );
                *result_slot.lock().expect("mission.verify result mutex poisoned") = Some(Err(msg.clone()));
                Err(anyhow::anyhow!(msg))
            }
        }
    }

    fn seat(
        &self,
        _step: &crew::types::Step,
        // Never read, as in `run_streaming`. Why: #1550.
        _task: &crew::types::Task,
        _input: &std::collections::BTreeMap<String, String>,
        run_ctx: &StepRunCtx,
    ) -> SeatClaim {
        let Some(ctx) = run_ctx.artifact::<CoderPhaseContext>(CODER_CONTEXT_ARTIFACT) else {
            return SeatClaim::LocalModelUnresolved {
                reason: format!("no `{CODER_CONTEXT_ARTIFACT}` on the run's artifact bus"),
            };
        };
        resolve_local_seat("code-reviewer", None, None, &format!("mission-verify:{}", ctx.phase_id))
    }

}

/// Reads back the worktree launch recorded on the phase's tasks; the derived path when none did. An older record may
/// hold a relative path, which git read from the repository: refused where the cwd reads it as another. Why: #1463, #3743.
fn resolve_run_workdir(mission_id: &str, phase_id: &str, root: &Path) -> Result<PathBuf> {
    use darkmux_types::workdir::absolute_in;
    let recorded = crew::lifecycle::load_tasks_for_phase(mission_id, phase_id)
        .ok()
        .into_iter()
        .flatten()
        .find_map(|t| t.workdir)
        .unwrap_or_else(|| worktree_path(root, phase_id));
    let wt = absolute_in(root, &recorded);
    if std::env::current_dir().is_ok_and(|cwd| absolute_in(&cwd, &recorded) != wt) {
        bail!("its worktree was recorded as {}: run this from {}", recorded.display(), root.display());
    }
    Ok(wt)
}

/// Refused inside the worktree or under the worktrees base: git would read the run's config and HEAD as the main repository's. Why: #3457.
pub(crate) fn refuse_as_main_repo(root: &Path, wt_path: &Path) -> Result<()> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let root_c = canon(root);
    if root_c.starts_with(canon(wt_path)) {
        bail!(
            "{} is inside the worktree {}, not the main repository: run `darkmux mission` from \
             the main checkout",
            root.display(),
            wt_path.display()
        );
    }
    let base = darkmux_types::workdir::worktrees_base_dir();
    if root_c.starts_with(canon(&base)) {
        bail!(
            "{} is under darkmux's worktrees dir {}, not a main repository: run `darkmux mission` \
             from the main checkout",
            root.display(),
            base.display()
        );
    }
    Ok(())
}

/// A cwd inside a coder worktree answers with whatever a run left in its `.git`: nothing is created from it. Why: #3457.
pub(crate) fn launch_repo_root(wt_path: &Path) -> Result<PathBuf> {
    let root = repo_root()?;
    refuse_as_main_repo(&root, wt_path)?;
    Ok(root)
}

/// The repo recorded at launch, else `ambient`; `None` skips the git teardown. Why: #3457.
fn teardown_target(mission_id: &str, phase_id: &str, ambient: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
    let recorded = crew::lifecycle::load_tasks_for_phase(mission_id, phase_id)
        .ok()
        .into_iter()
        .flatten()
        .find_map(|t| t.repo_root);
    let root = recorded.or_else(|| ambient.map(Path::to_path_buf))?;
    let resolved = resolve_run_workdir(mission_id, phase_id, &root).and_then(|wt| refuse_as_main_repo(&root, &wt).map(|()| wt));
    match resolved {
        Ok(wt_path) => Some((root, wt_path)),
        Err(e) => {
            eprintln!("{}", style::warn(&format!("skipping the git teardown of phase {phase_id}: {e:#}")));
            None
        }
    }
}

/// `None` for task records written before the field existed. Why: #3457.
fn resolve_run_branch(mission_id: &str, phase_id: &str) -> Option<String> {
    crew::lifecycle::load_tasks_for_phase(mission_id, phase_id)
        .ok()
        .into_iter()
        .flatten()
        .find_map(|t| t.branch)
}

/// Found from the main repository by its `gitdir` back-link, never the worktree's own `.git`. Why: #3457.
pub(crate) fn worktree_admin_dir(repo_root: &Path, wt_path: &Path) -> Result<PathBuf> {
    refuse_as_main_repo(repo_root, wt_path)?;
    let common = HostGit::trusted(repo_root)
        .stdout(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("`git rev-parse --git-common-dir` failed in {}", repo_root.display()))?;
    let wt = wt_path.canonicalize().with_context(|| format!("resolving {}", wt_path.display()))?;
    let want = wt.join(".git");
    let entries = std::fs::read_dir(common.join("worktrees")).into_iter().flatten().flatten();
    for admin in entries.map(|e| e.path()) {
        if back_link(&admin).as_deref() == Some(want.as_path()) {
            return Ok(admin);
        }
    }
    bail!(
        "{} has no worktree registered at {}, so darkmux will not run git there: its `.git` \
         is whatever the run left in it",
        repo_root.display(),
        wt.display()
    )
}

/// Its last component is not followed: a run may have replaced `.git` with a symlink.
fn back_link(admin: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(admin.join("gitdir")).ok()?;
    let link = PathBuf::from(text.trim_end_matches(['\n', '\r']));
    // git 2.48's `worktree.useRelativePaths` writes it relative to `admin`.
    let link = if link.is_relative() { admin.join(link) } else { link };
    Some(link.parent()?.canonicalize().ok()?.join(link.file_name()?))
}

/// Git discovers nothing from what the run wrote. Why: #3457.
pub(crate) fn worktree_host_git(repo_root: &Path, wt_path: &Path) -> Result<HostGit> {
    Ok(HostGit::run_written(worktree_admin_dir(repo_root, wt_path)?, wt_path))
}

/// Replaces whatever a run left at `.git`, so `git worktree remove` validates; `remove_dir_all` does not follow symlinks. Why: #3457.
fn restore_worktree_pointer(wt_path: &Path, admin: &Path) -> std::io::Result<()> {
    let dot_git = wt_path.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(&dot_git)?,
        Ok(_) => std::fs::remove_file(&dot_git)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::write(&dot_git, format!("gitdir: {}\n", admin.display()))
}

fn mission_ended(mission_id: &str) -> bool {
    use crew::types::MissionStatus::{Aborted, Finalized};
    let missions = crew::loader::load_missions().unwrap_or_default();
    missions.iter().any(|m| m.id == mission_id && matches!(m.status, Finalized | Aborted))
}

/// Closes the mission only when every phase is terminal, each outcome from its on-disk status. Best-effort. Why: #1433.
/// Not routed through `RunOutcome`: it has no route to `Error` yet, so that would change a status. Why: #1877.
/// A mission that already ended keeps its recorded outcome. Why: #3743.
fn finalize_mission_if_complete(mission_id: &str) {
    use crew::envelope::{MissionEnvelope, MissionOutcomeStatus, PhaseOutcome, PhaseOutcomeKind};
    use crew::types::PhaseStatus;

    if mission_ended(mission_id) {
        return;
    }
    let phases = match crew::loader::load_phases() {
        Ok(p) => p,
        Err(_) => return,
    };
    let mine: Vec<&crew::types::Phase> =
        phases.iter().filter(|p| p.mission_id == mission_id).collect();
    if mine.is_empty() {
        return;
    }
    let all_terminal = mine
        .iter()
        .all(|p| matches!(p.status, PhaseStatus::Complete | PhaseStatus::Abandoned));
    if !all_terminal {
        return;
    }
    let outcomes: Vec<PhaseOutcome> = mine
        .iter()
        .map(|p| {
            let outcome = match p.status {
                PhaseStatus::Complete => PhaseOutcomeKind::Complete,
                _ => PhaseOutcomeKind::Abandoned,
            };
            PhaseOutcome { phase_id: p.id.clone(), outcome, reason: None }
        })
        .collect();
    let all_complete = outcomes.iter().all(|o| o.outcome == PhaseOutcomeKind::Complete);
    let status = if all_complete {
        MissionOutcomeStatus::Clean
    } else {
        // Not `MissionOutcomeStatus::decide`: it would read all-abandoned as `Error`, a verdict change.
        MissionOutcomeStatus::Degraded
    };
    let mut envelope = MissionEnvelope::new(mission_id, status, &[]);
    envelope.phases = outcomes;
    if only_a_phase_abort_ended_it(&envelope) {
        let stop = crew::step_stop::PHASE_ABORT;
        envelope.status = MissionOutcomeStatus::Error;
        envelope.reason = Some(format!("the operator aborted the phase (`{stop}`)"));
        envelope.stop_reason = Some(stop.to_string());
    }
    crew::envelope::finalize_mission(&envelope);
}

/// No phase went on, an abort cut a step, and no step failed by itself. Why: #4039.
fn only_a_phase_abort_ended_it(envelope: &crew::envelope::MissionEnvelope) -> bool {
    use crew::types::NodeStatus;
    let steps: Vec<crew::types::Step> = envelope
        .phases
        .iter()
        .flat_map(|p| crew::lifecycle::load_steps_for_phase(&envelope.mission_id, &p.phase_id).unwrap_or_default())
        .collect();
    envelope.phases.iter().all(|p| p.outcome == crew::envelope::PhaseOutcomeKind::Abandoned)
        && steps.iter().any(|s| s.stop_reason.as_deref() == Some(crew::step_stop::PHASE_ABORT))
        && steps.iter().all(|s| s.status != NodeStatus::Error)
}

/// A launch that still runs closes its own mission, and its envelope says how. Why: #3763.
fn close_without_its_launch(mission_id: &str) {
    if crew::lifecycle::launch_state(mission_id) != crew::lifecycle::LaunchState::Running {
        finalize_mission_if_complete(mission_id);
    }
}

/// Both tear down whatever exists, then close the mission; they differ only in the terminal. Why: #1463.
#[derive(Clone, Copy, PartialEq)]
enum MissionTerminal {
    Finalize,
    Abort,
}

impl MissionTerminal {
    fn verb(self) -> &'static str {
        match self {
            MissionTerminal::Finalize => "finalize",
            MissionTerminal::Abort => "abort",
        }
    }
    fn phase_status_label(self) -> &'static str {
        match self {
            MissionTerminal::Finalize => "Complete",
            MissionTerminal::Abort => "Abandoned",
        }
    }
}

/// What the phase's step records say about its worktree. Why: #3743.
#[derive(Debug, Clone, Copy, PartialEq)]
enum WorktreeRecord {
    /// The seconds the step ran, when both ends are recorded.
    Made(Option<(u64, u64)>),
    /// The launch was killed in the step that began then.
    StoppedMaking(u64),
    NotMade,
    /// A phase from before steps were recorded.
    NoStep,
}

/// Step files that cannot be read count as not made.
fn worktree_record(mission_id: &str, phase_id: &str) -> WorktreeRecord {
    use crew::types::NodeStatus::{Complete, Error};
    let Ok(steps) = crew::lifecycle::load_steps_for_phase(mission_id, phase_id) else {
        return WorktreeRecord::NotMade;
    };
    let made: Vec<_> = steps.iter().filter(|s| s.kind == "mission.worktree").collect();
    let complete = made.iter().find(|s| s.status == Complete);
    let stopped = made.iter().filter(|s| s.status != Error).find_map(|s| s.started_ts);
    match (complete, stopped) {
        (Some(s), _) => WorktreeRecord::Made(s.started_ts.zip(s.completed_ts)),
        (None, Some(started)) => WorktreeRecord::StoppedMaking(started),
        (None, None) if made.is_empty() => WorktreeRecord::NoStep,
        (None, None) => WorktreeRecord::NotMade,
    }
}

/// Whether git added the worktree `admin` records in these unix seconds: it writes `commondir` once, then. Why: #3743.
fn added_in(admin: &Path, (from, to): (u64, u64)) -> bool {
    let written = std::fs::metadata(admin.join("commondir")).and_then(|m| m.modified()).ok();
    let added = written.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
    added.is_some_and(|at| from <= at && at <= to)
}

/// How long an abort waits for the launch it stopped to exit before it leaves the worktree. A running dispatch looks
/// for an abort every few seconds. Why: #3763.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// One `finalize` or `abort`: which phases end, and what of theirs is deleted.
struct Teardown<'a> {
    /// Used only when a phase's records name no main repo; `None` outside any git repo. Why: #3457.
    root: Option<&'a Path>,
    mission: &'a crew::types::Mission,
    conv: Option<&'a crate::conventions::Conventions>,
    kind: MissionTerminal,
    /// This command put the abort on the mission, so its phases were read while they were open. Why: #4045.
    recorded_abort: bool,
    stop_wait: std::time::Duration,
}

impl Teardown<'_> {
    /// Deletes only once the launch has stopped writing in the worktrees. A launch whose mission already reads aborted
    /// is waited for first, so the records it ends itself are not written from here too. Why: #3743, #3763.
    fn run(&self, phases: &[crew::types::Phase], close: impl FnOnce()) {
        let open = |p: &crew::types::Phase| !matches!(p.status, crew::types::PhaseStatus::Complete | crew::types::PhaseStatus::Abandoned);
        let left = self.left_by_a_dead_launch(phases);
        let aborts = self.kind == MissionTerminal::Abort;
        let told_to_stop = crew::step_stop::aborted(Some(&self.mission.id), None).is_some();
        self.wait_for_the_launch(aborts && told_to_stop);
        let ended: Vec<bool> = phases.iter().map(|p| open(p) && self.end_phase(p)).collect();
        close();
        self.wait_for_the_launch(aborts && !told_to_stop && ended.contains(&true));
        let writing = left.or_else(|| self.still_writing());
        let mut any = false;
        for (phase, ended) in phases.iter().zip(ended) {
            let found = self.tear_down(phase, ended, writing);
            any |= !matches!(found, Found::Nothing);
            if ended {
                self.record_end(phase, found);
            }
        }
        if !any && !phases.is_empty() {
            println!("{}", style::dim("no worktree or branch of this mission is left to tear down"));
        }
    }

    /// A step reads as running, so a launch that was killed may have left its sandbox running, and one from before the
    /// lock may still run. Read before the phases end; answers why the worktrees must stay, if they must.
    fn left_by_a_dead_launch(&self, phases: &[crew::types::Phase]) -> Option<&'static str> {
        use crew::lifecycle::{launch_state, LaunchState};
        let running = |p: &crew::types::Phase| {
            let steps = crew::lifecycle::load_steps_for_phase(&self.mission.id, &p.id).unwrap_or_default();
            steps.iter().any(|s| s.status == crew::types::NodeStatus::Running)
        };
        if !phases.iter().any(running) {
            return None;
        }
        if !stop_orphaned_sandboxes(&self.mission.id) {
            return Some("its coder is still running, and could not be stopped");
        }
        (launch_state(&self.mission.id) == LaunchState::Unknown)
            .then_some("darkmux cannot tell whether its launch still runs. If it does not, run this again")
    }

    fn wait_for_the_launch(&self, waits: bool) {
        use crew::lifecycle::{launch_state, LaunchState::Running};
        let id = &self.mission.id;
        if waits && launch_state(id) == Running {
            println!("{}", style::dim(&format!("waiting up to {}s for the launch to stop", self.stop_wait.as_secs())));
            let until = std::time::Instant::now() + self.stop_wait;
            while launch_state(id) == Running && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }

    /// Why the launch may still be writing in the mission's worktrees.
    fn still_writing(&self) -> Option<&'static str> {
        use crew::lifecycle::{launch_state, LaunchState::Running};
        (launch_state(&self.mission.id) == Running).then_some("its launch is still running. Run this again once it has stopped")
    }

    fn flip_phase(&self, phase: &crew::types::Phase) -> Result<crew::types::Phase> {
        use crew::types::PhaseStatus;
        // `phase_start_for_reconcile`: it must succeed on an already-terminal mission. Why: #1507.
        let flip = match self.kind {
            MissionTerminal::Abort => crew::lifecycle::phase_abort(&phase.id),
            MissionTerminal::Finalize => match phase.status {
                PhaseStatus::Planned => crew::lifecycle::phase_start_for_reconcile(&phase.id)
                    .and_then(|_| crew::lifecycle::phase_complete(&phase.id)),
                _ => crew::lifecycle::phase_complete(&phase.id),
            },
        };
        flip.or_else(|e| self.already_abandoned(phase).filter(|_| self.an_abort_ended_it()).ok_or(e))
    }

    /// The phase, when it is already as an abort would leave it.
    fn already_abandoned(&self, phase: &crew::types::Phase) -> Option<crew::types::Phase> {
        let now = load_phase_record(&phase.mission_id, &phase.id).ok()?;
        (self.kind == MissionTerminal::Abort && now.status == crew::types::PhaseStatus::Abandoned).then_some(now)
    }

    /// A launch that stops because its mission was aborted may end the phase first, which is the end the abort asked
    /// for. A signal, or the phase's own failure, may have ended it too, and that deletes nothing. Why: #3763, #4045.
    fn an_abort_ended_it(&self) -> bool {
        self.recorded_abort || stopped_by_an_abort(&self.mission.id)
    }

    /// Whether this command, or the launch it stopped, ended the phase: only then may its unsaved work go. Why: #3763.
    fn end_phase(&self, phase: &crew::types::Phase) -> bool {
        let to = self.kind.phase_status_label();
        let flipped = self.flip_phase(phase);
        match &flipped {
            Ok(_) => println!("{}", style::success(&format!("✓ phase {} → {to}", phase.id))),
            Err(_) if self.already_abandoned(phase).is_some() => {
                println!("{}", style::dim(&format!("phase {} was already {to}, not by this command", phase.id)));
            }
            Err(e) => eprintln!(
                "{}",
                style::warn(&format!(
                    "phase {} → {to} failed: {e:#}: reconcile with `mission {}` / `mission status`.",
                    phase.id,
                    self.kind.verb()
                ))
            ),
        }
        flipped.is_ok()
    }

    fn record_end(&self, phase: &crew::types::Phase, found: Found) {
        let Ok(run) = RunId::mission(&self.mission.id) else { return };
        let terminal = match found {
            Found::Ours { branch, worktree } => MissionRunTerminalPayload { branch: Some(branch), worktree: Some(worktree) },
            Found::Nothing | Found::LeftAlone => MissionRunTerminalPayload { branch: None, worktree: None },
        };
        emit_run_record(
            flow::Level::Info,
            &SessionId::phase(run, &phase.id),
            &phase.id,
            match self.kind {
                MissionTerminal::Finalize => darkmux_flow::Payload::MissionRunFinalize(terminal),
                MissionTerminal::Abort => darkmux_flow::Payload::MissionRunAbort(terminal),
            },
        );
    }

    fn tear_down(&self, phase: &crew::types::Phase, ended_here: bool, writing: Option<&str>) -> Found {
        let Some((root, wt)) = teardown_target(&self.mission.id, &phase.id, self.root) else { return Found::LeftAlone };
        let git = PhaseGit {
            record: worktree_record(&self.mission.id, &phase.id),
            branch: resolve_run_branch(&self.mission.id, &phase.id),
            by_request: ended_here && self.kind == MissionTerminal::Abort,
            ended_here,
            root,
            wt,
        };
        let at = what_is_at(&git.root, &git.wt);
        if let Some(why) = git.why_left(&at, writing) {
            return git.leave_alone(&why);
        }
        let branch = match at {
            AtPath::Nothing if git.record == WorktreeRecord::NotMade || git.branch.is_none() => return Found::Nothing,
            AtPath::Nothing => git.tear_down_branch(writing),
            AtPath::NotOurs(why) => return git.leave_alone(&why),
            AtPath::Ours { admin, git_replaced } => git.tear_down_worktree(&admin, git_replaced),
        };
        let branch = branch.unwrap_or_else(|| conventions_branch(phase, self.mission, self.conv));
        Found::Ours { branch, worktree: git.wt.display().to_string() }
    }
}

/// The mission's launch ended because of an abort, by the stop its envelope records. Why: #4045.
fn stopped_by_an_abort(mission_id: &str) -> bool {
    let envelope = crew::lifecycle::load_envelope(mission_id).ok().flatten();
    envelope.and_then(|e| e.stop_reason).as_deref() == Some(darkmux_types::interrupt::MISSION_ABORT)
}

enum Found {
    Nothing,
    LeftAlone,
    /// This phase's own, whether or not it was deleted.
    Ours { branch: String, worktree: String },
}

/// A phase's worktree and branch as its records name them.
struct PhaseGit {
    root: PathBuf,
    wt: PathBuf,
    record: WorktreeRecord,
    branch: Option<String>,
    ended_here: bool,
    /// An abort that ended the phase deletes unsaved work too; every other teardown keeps it. Why: #44, #3743.
    by_request: bool,
}

impl PhaseGit {
    /// Why what is at the path must stay. A launch that still runs comes first: only once it is gone do git and the
    /// records say what it left. Why: #3763.
    fn why_left(&self, at: &AtPath, writing: Option<&str>) -> Option<String> {
        let writing = writing.map(String::from);
        match at {
            AtPath::Nothing => None,
            AtPath::NotOurs(why) => writing.or_else(|| Some(why.clone())),
            AtPath::Ours { admin, git_replaced } => writing.or_else(|| self.not_proven(admin, *git_replaced)),
        }
    }

    /// Why the records do not prove the worktree at `admin` is this phase's; `None` when they do. A phase still open
    /// with no step record is an older run's, taken at its task record's word. Why: #3743.
    fn not_proven(&self, admin: &Path, git_replaced: bool) -> Option<String> {
        let made_in = match self.record {
            WorktreeRecord::Made(Some(ran)) => ran,
            WorktreeRecord::StoppedMaking(started) => (started, u64::MAX),
            WorktreeRecord::Made(None) | WorktreeRecord::NoStep if self.ended_here => return None,
            _ => return Some("this phase has no record of making it".to_string()),
        };
        if !added_in(admin, made_in) {
            return Some("it was not made when this phase made its own".to_string());
        }
        matches!(self.record, WorktreeRecord::StoppedMaking(_)).then(|| {
            let delete = delete_command(&self.root, &self.wt, self.branch.as_deref(), git_replaced);
            format!("its launch was killed while git was making it. If nothing else uses it: `{delete}`")
        })
    }

    fn leave_alone(&self, why: &str) -> Found {
        let branch = self.branch.as_ref().map_or(String::new(), |b| format!(" and the branch {b}"));
        eprintln!("{}", style::warn(&format!("left {}{branch} alone: {why}.", self.wt.display())));
        Found::LeftAlone
    }

    /// The worktree is gone; its branch may not be.
    fn tear_down_branch(&self, writing: Option<&str>) -> Option<String> {
        println!("{}", style::dim(&format!("worktree {} is already gone", self.wt.display())));
        if let Some(why) = writing {
            self.leave_alone(why);
        } else if let Some(b) = &self.branch {
            settle_branch(&self.root, b, mission_made_branch(&self.root, b, None, self.made()), self.by_request);
        }
        self.branch.clone()
    }

    fn made(&self) -> Option<(u64, u64)> {
        match self.record {
            WorktreeRecord::Made(ran) => ran,
            _ => None,
        }
    }

    /// The branch that goes with the worktree, when one is known.
    fn tear_down_worktree(&self, admin: &Path, git_replaced: bool) -> Option<String> {
        let branch = self.branch.clone().or_else(|| checked_out_branch(&self.root, admin));
        let worktree = HostGit::run_written(admin, &self.wt);
        let ours = branch.as_deref().is_some_and(|b| mission_made_branch(&self.root, b, Some(admin), self.made()));
        let holds = what_it_holds(&worktree, branch.as_deref(), git_replaced);
        let skipped = files_git_skips(&worktree);
        if let Err(why) = self.remove(&worktree, admin, git_replaced, branch.as_deref()) {
            self.keep(&why, &holds, branch.as_deref(), git_replaced);
            return branch;
        }
        let lost = if self.by_request && !holds.is_empty() { format!(", and with it {}", holds.join(" and ")) } else { String::new() };
        println!("{}", style::success(&format!("✓ removed worktree {}{lost}", self.wt.display())));
        if let Some(skipped) = skipped {
            println!("{}", style::dim(&format!("  it also held files git does not report: {skipped}")));
        }
        match &branch {
            Some(b) => settle_branch(&self.root, b, ours, self.by_request),
            None => eprintln!(
                "{}",
                style::warn(&format!(
                    "no branch deleted: darkmux did not record the one of {}, which had none checked out",
                    self.wt.display()
                ))
            ),
        }
        branch
    }

    /// By request whatever it holds; else git decides, and commits only its HEAD reaches keep it. `Err` says why not.
    fn remove(&self, worktree: &HostGit, admin: &Path, git_replaced: bool, branch: Option<&str>) -> Result<(), String> {
        if self.by_request && git_replaced {
            restore_worktree_pointer(&self.wt, admin).map_err(|e| format!("could not restore its .git: {e}"))?;
        }
        if !self.by_request && commits_only_here(worktree, "HEAD", branch).is_some() {
            return Err("deleting it could lose commits".to_string());
        }
        remove_worktree(&self.root, &self.wt, self.by_request).map_err(|e| format!("git says: {e}"))
    }

    fn keep(&self, why: &str, holds: &[String], branch: Option<&str>, git_replaced: bool) {
        let delete = delete_command(&self.root, &self.wt, branch, git_replaced);
        let named = branch.map_or(String::new(), |b| format!(", branch {b}"));
        let holds = if holds.is_empty() { String::new() } else { format!(". It holds {}", holds.join(" and ")) };
        eprintln!(
            "{}",
            style::warn(&format!("kept worktree {}{named}: {why}{holds}. To delete it all the same: `{delete}`", self.wt.display()))
        );
    }
}

/// Stops this mission's sandboxes whose launch is gone, by the reaper's own proof. `false`: one could not be stopped.
fn stop_orphaned_sandboxes(mission_id: &str) -> bool {
    use crew::orphan_reaper::{host_liveness, reap_tick_named, LocalHost, ReapTick, DISPATCH_CONTAINER_PREFIX};
    let own = format!("{DISPATCH_CONTAINER_PREFIX}{mission_id}.");
    match reap_tick_named(&own, LocalHost::this_host().as_ref(), host_liveness) {
        ReapTick::Listed { reaped } => reaped.iter().all(|(_, stopped)| *stopped),
        ReapTick::ListingUnavailable => true,
    }
}

/// Pure, so the line printed beside the stored terminal is tested. Why: #1660, #1627.
fn terminal_echo_line(m: &crew::types::Mission, terminal: crew::types::MissionStatus) -> String {
    let verb = match terminal {
        crew::types::MissionStatus::Aborted => "Aborted",
        _ => "Finalized",
    };
    let finalized = m.finalized_ts.unwrap_or(0);
    // A mission that never started has no duration: "n/a", never the epoch.
    match m.started_ts {
        Some(started) => format!(
            "✓ mission {} → {verb}  duration={}s  finalized_ts={finalized}",
            m.id,
            finalized.saturating_sub(started)
        ),
        None => format!(
            "✓ mission {} → {verb}  duration=n/a (never started)  finalized_ts={finalized}",
            m.id
        ),
    }
}

/// A bare repository holds no conventions file, so the checkout around the cwd is read, not [`repo_root`]. Why: #3800.
fn repo_conventions() -> Option<crate::conventions::Conventions> {
    let here = std::env::current_dir().ok()?;
    crate::conventions::load(&darkmux_types::checkout::repo_checkout(&here)?)
}

fn terminate_mission(mission_id: &str, kind: MissionTerminal, reasoning: Option<&str>) -> Result<i32> {
    let (mission, phases) = load_mission_and_phases(mission_id)?;
    println!(
        "{}",
        style::header(&format!("▶ mission {}: {}", kind.verb(), mission_id))
    );
    terminate(&mission, phases, kind, reasoning);
    // Only a finalize cues the debrief; an abort is a kill. Why: #1000.
    if kind == MissionTerminal::Finalize {
        nudge_mission_debrief(mission_id);
    }
    Ok(0)
}

/// `phases` as they were read before the abort was recorded: a launch may have ended one since. Why: #3763.
fn terminate(mission: &crew::types::Mission, phases: Vec<crew::types::Phase>, kind: MissionTerminal, reasoning: Option<&str>) {
    let mission_id = &mission.id;

    // A pure-planning mission can be closed from a non-git dir: phases still flip. Why: #1463.
    let root = repo_root().ok();
    let conv = repo_conventions();
    let ending = Ending::begin(mission_id, kind);
    let recorded_abort = ending.recorded_abort();
    let teardown = Teardown { root: root.as_deref(), mission, conv: conv.as_ref(), kind, recorded_abort, stop_wait: STOP_WAIT };
    teardown.run(&ending.phases_as_found(phases), || {
        ending.close(mission_id, reasoning);
        // Reconcile the steps whatever the close did: `mission status`'s step drift rules suggest this command. Why: #2310.
        echo_reconciled_steps(mission_id);
    });
}

fn load_mission_and_phases(mission_id: &str) -> Result<(crew::types::Mission, Vec<crew::types::Phase>)> {
    fleet::validate_identifier("mission_id", mission_id)?;
    let mission = crew::loader::load_missions()?
        .into_iter()
        .find(|m| m.id == mission_id)
        .ok_or_else(|| anyhow::anyhow!("mission `{mission_id}` not found"))?;
    let phases = phases_in_mission_order(&mission, crew::loader::load_phases()?);
    Ok((mission, phases))
}

/// In `phase_ids` order, for a readable teardown log.
fn phases_in_mission_order(mission: &crew::types::Mission, phases: Vec<crew::types::Phase>) -> Vec<crew::types::Phase> {
    let mut mine: Vec<crew::types::Phase> = phases.into_iter().filter(|p| p.mission_id == mission.id).collect();
    mine.sort_by_key(|p| mission.phase_ids.iter().position(|id| id == &p.id).unwrap_or(usize::MAX));
    mine
}

/// How the mission itself ends. The terminal names which verb ran. Why: #1627.
enum Ending {
    Finalize,
    /// Recorded before its phases end, so its launch stops instead of going on to the next phase. Why: #3763.
    Abort(Box<Result<crew::lifecycle::AbortedMission>>),
}

impl Ending {
    fn begin(mission_id: &str, kind: MissionTerminal) -> Self {
        match kind {
            MissionTerminal::Finalize => Self::Finalize,
            MissionTerminal::Abort => Self::Abort(Box::new(crew::lifecycle::mission_abort_begin(mission_id))),
        }
    }

    fn recorded_abort(&self) -> bool {
        matches!(self, Self::Abort(begun) if begun.is_ok())
    }

    /// `phases`, with what each was when the abort was recorded: one that ended before it ended by itself. Why: #3763.
    fn phases_as_found(&self, phases: Vec<crew::types::Phase>) -> Vec<crew::types::Phase> {
        match self {
            Self::Abort(begun) => match begun.as_ref() {
                Ok(aborted) => aborted.phases_as_found(phases),
                Err(_) => phases,
            },
            Self::Finalize => phases,
        }
    }

    fn close(self, mission_id: &str, reasoning: Option<&str>) {
        report_close(mission_id, match self {
            Self::Finalize => crew::lifecycle::mission_close_with_reasoning(mission_id, reasoning),
            Self::Abort(begun) => (*begun).map(crew::lifecycle::AbortedMission::finish),
        });
    }
}

fn report_close(mission_id: &str, closed: Result<crew::types::Mission>) {
    match closed {
        Ok(m) => {
            // Echo the terminal actually written: `mission status` and this line must agree. Why: #1660.
            println!("{}", style::success(&terminal_echo_line(&m, m.status)));
        }
        Err(e) => eprintln!(
            "{}",
            style::warn(&format!("mission `{mission_id}` not closed: {e:#}"))
        ),
    }
}

fn echo_reconciled_steps(mission_id: &str) {
    let rolled = crew::lifecycle::reconcile_terminal_steps(mission_id);
    if !rolled.is_empty() {
        println!(
            "{}",
            style::dim(&format!(
                "reconciled {} step(s) left non-terminal under a terminal phase/mission: {}",
                rolled.len(),
                rolled.join(", ")
            ))
        );
    }
}

/// The SUCCESS terminal: the orchestrator has already done the git work by hand. Why: #1463.
pub fn finalize(mission_id: &str, reasoning: Option<&str>) -> Result<i32> {
    terminate_mission(mission_id, MissionTerminal::Finalize, reasoning)
}

/// The KILL terminal: the whole mission by default, one gate-held run with `--phase`. Why: #1463.
pub fn abort(mission_id: &str, phase_id: Option<&str>) -> Result<i32> {
    use crew::loader::{load_missions, load_phases};

    fleet::validate_identifier("mission_id", mission_id)?;

    let Some(phase_id) = phase_id else {
        return terminate_mission(mission_id, MissionTerminal::Abort, None);
    };

    fleet::validate_identifier("--phase", phase_id)?;
    let missions = load_missions()?;
    let mission = missions
        .iter()
        .find(|m| m.id == mission_id)
        .ok_or_else(|| anyhow::anyhow!("mission `{mission_id}` not found"))?;
    let phases = load_phases()?;
    let phase = resolve_phase(&phases, &mission.phase_ids, mission_id, Some(phase_id))?;

    let root = repo_root()?;
    let conv = repo_conventions();

    println!(
        "{}",
        style::header(&format!("▶ mission abort: {} · phase {}", mission_id, phase.id))
    );
    let kind = MissionTerminal::Abort;
    let teardown = Teardown { root: Some(&root), mission, conv: conv.as_ref(), kind, recorded_abort: false, stop_wait: STOP_WAIT };
    teardown.run(&[phase], || {});
    // Abandoning this phase may have left every phase terminal. Why: #1433.
    close_without_its_launch(mission_id);
    Ok(0)
}

/// An explicit `--phase` resolves by id with no status filter: a Running phase is the common case.
fn resolve_phase(
    phases: &[crew::types::Phase],
    mission_phase_ids: &[String],
    mission_id: &str,
    explicit: Option<&str>,
) -> Result<crew::types::Phase> {
    match explicit {
        Some(id) => phases
            .iter()
            .find(|s| s.id == id && s.mission_id == mission_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("phase `{id}` not found in mission `{mission_id}`")),
        None => select_phase(phases, mission_phase_ids, mission_id, None),
    }
}

/// The verbatim `source_input` rides beside the description: the compiler compressed exact constraints out of it. Why: #815.
pub(crate) fn coder_brief(
    phase: &crew::types::Phase,
    mission: &crew::types::Mission,
    lessons: &[String],
    prior_corrections: &[String],
    cautions: &[String],
) -> String {
    let base = match mission.source_input.as_deref().map(str::trim) {
        Some(src) if !src.is_empty() => format!(
            "{desc}\n\n<operator-source-input>\nThe user's original, unabridged request that \
             produced this phase. The summary above is derived from it; where this text \
             adds constraints, exact strings, or scope limits beyond the summary, THIS \
             text is authoritative.\n\n{src}\n</operator-source-input>",
            desc = phase.description,
            // A literal closing tag stays readable, but cannot end the block. Why: #4007.
            src = src.replace("</operator-source-input>", "<\\/operator-source-input>"),
        ),
        _ => phase.description.clone(),
    };
    append_injected_blocks(base, lessons, prior_corrections, cautions)
}

/// Shared with the loop-lab A/B, so the bench measures the blocks a real dispatch gets. Why: #1004.
fn append_injected_blocks(
    mut out: String,
    lessons: &[String],
    prior_corrections: &[String],
    cautions: &[String],
) -> String {
    // FOLLOW framing, placed first after the task. Why: #994.
    if !lessons.is_empty() {
        let listed = lessons
            .iter()
            // A lesson body can carry operator text: a literal closing tag is neutralized.
            .map(|c| c.replace("</lessons>", ""))
            .collect::<Vec<_>>()
            .join("\n");
        out = format!(
            "{out}\n\n<lessons>\nThe user recorded these conventions and decisions for this \
             codebase: the rules the team actually follows and the reasoning behind them. Treat \
             them as authoritative: follow them, and prefer them over a generic default when they \
             conflict. If one is clearly stale against the current code, say so in your final \
             message rather than silently ignoring it:\n\n\
             {listed}\n</lessons>"
        );
    }

    if !prior_corrections.is_empty() {
        // Injected as context with provenance, framed as findings to verify, never directives. Why: #849, #453.
        let corrections = prior_corrections
            .iter()
            // Defense-in-depth: a note must not break the XML fence around the block.
            .map(|c| {
                format!(
                    "- {}",
                    c.trim().replace("</prior-adjudication-corrections>", "")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        out = format!(
            "{out}\n\n<prior-adjudication-corrections>\nThe user's reviewer recorded these \
             corrections while reviewing earlier dispatches in this mission. Treat each as a \
             finding from an earlier context, not a fact about your current workspace. If a \
             correction names a concrete change (a renamed field, a config key, a command, an \
             exact string), check it against the code or by running the command it names, and \
             apply it if it holds. If it names a diagnosis (a race condition, a broken \
             invariant, a failing test), reproduce the specific claim before changing anything: \
             run the test or trace the code path it names. If a correction does not hold against \
             your current workspace, say so in your final message and re-diagnose; if \
             re-diagnosis does not converge quickly, surface the blocker and stop rather than \
             looping:\n\n\
             {corrections}\n</prior-adjudication-corrections>"
        );
    }

    // Framed as findings to verify: a caution from an earlier context may be irrelevant now. Why: #994, #453.
    if !cautions.is_empty() {
        let listed = cautions
            .iter()
            // `detail` is container-written: a literal closing tag is neutralized.
            .map(|c| c.replace("</detected-cautions>", ""))
            .collect::<Vec<_>>()
            .join("\n");
        out = format!(
            "{out}\n\n<detected-cautions>\ndarkmux's loop detectors flagged these patterns in \
             earlier dispatches in this mission: repeated tool calls, looping reasoning, \
             tool-failure cascades. They are signals from earlier contexts, not facts about \
             your current workspace: a pattern that fired earlier may be irrelevant now. Use \
             them to avoid walking back into a known dead end: if you notice yourself about to \
             repeat one, stop and change your approach. None of these is a required action:\n\n\
             {listed}\n</detected-cautions>"
        );
    }

    out
}

fn load_mission_record(mission_id: &str) -> Result<crew::types::Mission> {
    let text = std::fs::read_to_string(crew::lifecycle::mission_path(mission_id))
        .with_context(|| format!("reading mission.json for `{mission_id}`"))?;
    serde_json::from_str(&text).context("parsing mission.json")
}

fn load_phase_record(mission_id: &str, phase_id: &str) -> Result<crew::types::Phase> {
    let text = std::fs::read_to_string(crew::lifecycle::phase_path(mission_id, phase_id))
        .with_context(|| format!("reading phase JSON for `{phase_id}`"))?;
    serde_json::from_str(&text).context("parsing phase JSON")
}

/// Prints what is carried into the brief, and why. Loads its records at call time; only the budget is stamped at build time. Why: #1426, #1546.
pub(crate) fn coder_brief_with_injected_context(
    mission_id: &str,
    phase_id: &str,
    wt_path: &Path,
    budget: usize,
) -> Result<String> {
    let mission = load_mission_record(mission_id)?;
    let phase = load_phase_record(mission_id, phase_id)?;

    // An exact phase match, never a prefix that would bleed a sibling mission whose id extends this one.
    let mission_sessions = crew::corrections::PhaseSessions::new(mission_id, mission.phase_ids.iter().cloned());
    // Ranks file-in-play cautions and lessons first, and staleness-checks cautions. Why: #1002.
    let intent = intent_files(&phase.description);

    // Fully ranked, uncapped: the budget decides how much lands. Authority: corrections, lessons, cautions. Why: #994, #1011.
    let corrections = mission_adjudication_notes(&mission_sessions);
    let cautions = mission_cautions(&mission_sessions, &intent, wt_path);
    let authored = engagement_lessons(&intent);

    let (prior_corrections, detected_cautions, lessons) =
        allocate_injected_context(corrections, cautions, authored, budget);

    // Provenance, never a silent rule; counts are after the budget. Why: #44.
    if !prior_corrections.is_empty() {
        println!(
            "{}",
            style::dim(&format!(
                "  carrying {} prior adjudication correction(s) into the brief \
                 (recorded by the reviewer on earlier dispatches in this mission):",
                prior_corrections.len()
            ))
        );
        for c in &prior_corrections {
            let first = c.lines().next().unwrap_or("").trim();
            println!("{}", style::dim(&format!("    • {first}")));
        }
    }
    if !detected_cautions.is_empty() {
        println!(
            "{}",
            style::dim(&format!(
                "  carrying {} detected loop caution(s) into the brief \
                 (darkmux's detectors flagged these on earlier dispatches in this mission):",
                detected_cautions.len()
            ))
        );
        for c in &detected_cautions {
            let first = c.lines().next().unwrap_or("").trim();
            println!("{}", style::dim(&format!("    • {first}")));
        }
    }
    if !lessons.is_empty() {
        println!(
            "{}",
            style::dim(&format!(
                "  carrying {} engagement lesson(s) into the brief:",
                lessons.len()
            ))
        );
        for c in &lessons {
            let first = c.lines().next().unwrap_or("").trim();
            println!("{}", style::dim(&format!("    • {first}")));
        }
    }

    Ok(coder_brief(
        &phase,
        &mission,
        &lessons,
        &prior_corrections,
        &detected_cautions,
    ))
}

/// The same blocks and budget a real coder dispatch gets, so the bench measures the real thing. Why: #1004.
pub(crate) fn injected_context_for_lab(
    mission_id: Option<&str>,
    workspace_root: &Path,
    role: Option<&str>,
    profile: Option<&str>,
    profiles_file: Option<&str>,
) -> String {
    use crew::loader::load_phases;
    let intent = std::collections::HashSet::new();
    let (corrections, cautions) = match mission_id {
        Some(mid) => {
            let phases = load_phases().unwrap_or_default();
            let ids = crew::corrections::PhaseSessions::new(
                mid,
                phases.iter().filter(|s| s.mission_id.as_str() == mid).map(|s| s.id.clone()),
            );
            (
                mission_adjudication_notes(&ids),
                mission_cautions(&ids, &intent, workspace_root),
            )
        }
        None => (Vec::new(), Vec::new()),
    };
    let lessons = engagement_lessons(&intent);
    let budget = injected_budget_chars(lab_context_window(role, profile, profiles_file));
    let (c, ca, l) = allocate_injected_context(corrections, cautions, lessons, budget);
    append_injected_blocks(String::new(), &l, &c, &ca)
        .trim_start()
        .to_string()
}

/// The selected model's window with a role, else the profile default's; a quarantined profile degrades loudly. Why: #2902, #1282.
pub(crate) fn lab_context_window(role: Option<&str>, profile: Option<&str>, profiles_file: Option<&str>) -> Option<u32> {
    crew::dispatch_internal::resolve_context_window_internal(role, profile, profiles_file).unwrap_or_else(|e| {
        eprintln!("{e:#}");
        None
    })
}

/// An exact phase match, never a prefix; newest-first, not count-capped: the budget keeps the freshest. Why: #849, #1011.
/// The scan lives in `crew::corrections`, shared with `memory correction list`. Why: #1426.
fn mission_adjudication_notes(mission_sessions: &crew::corrections::PhaseSessions) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    for c in crew::corrections::scan(
        crew::corrections::ADJUDICATION_LOOKBACK_DAYS,
        crew::corrections::Scope::Phases(mission_sessions),
    ) {
        if !notes.iter().any(|n| n == &c.text) {
            notes.push(c.text);
        }
    }
    // Dedup keeps the first occurrence: a restated correction keeps its original position.
    notes.reverse();
    notes
}

/// Applied to stored keys and intent files alike, so `./src/x` and `src/../src/x` compare equal. Why: #1002.
fn normalize_path_lexical(p: &str) -> String {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in Path::new(p).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::Normal(seg) => out.push(seg),
        }
    }
    out.to_string_lossy().into_owned()
}

/// From the phase description: the git diff is still empty at brief time. Why: #1002.
fn intent_files(description: &str) -> std::collections::HashSet<String> {
    const CODE_EXTS: &[&str] = &[
        ".rs", ".toml", ".json", ".md", ".ts", ".js", ".py", ".html", ".css", ".sh", ".yaml",
        ".yml", ".sql", ".txt",
    ];
    let path_safe = |s: &str| {
        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
    };
    description
        .split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':' | '<' | '>'))
        .map(|t| t.trim_matches(|c: char| matches!(c, '.' | '/' | '-')))
        .filter(|t| {
            path_safe(t)
                && (t.contains('/') || CODE_EXTS.iter().any(|e| t.to_ascii_lowercase().ends_with(e)))
        })
        .map(normalize_path_lexical)
        .filter(|t| !t.is_empty())
        .collect()
}

/// Same algorithm and framing as the runtime's capture; missing or unreadable is unknown freshness, never stale. Why: #1002.
/// No-follow, regular files only: the workspace is model-writable. Why: #2869.
fn current_file_blake3(workspace_root: &Path, file: &str) -> Option<String> {
    let bytes = darkmux_crew::contained_file::read_contained(
        workspace_root,
        Path::new(file),
        darkmux_crew::contained_file::DEFAULT_MAX_BYTES,
    )
    .ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

/// A fraction of the model's window, so it scales across profiles; floored for tiny windows. Why: #1011.
pub(crate) fn injected_budget_chars(n_ctx: Option<u32>) -> usize {
    budget_chars_for(n_ctx, darkmux_types::config_access::injected_context_fraction())
}

fn budget_chars_for(n_ctx: Option<u32>, frac: f64) -> usize {
    const DEFAULT_N_CTX: u32 = 32_768; // only when the profile can't resolve
    const CHARS_PER_TOKEN: usize = 4;
    const MIN_BUDGET_CHARS: usize = 2_000;
    let window = n_ctx.unwrap_or(DEFAULT_N_CTX) as f64;
    ((window * frac) as usize * CHARS_PER_TOKEN).max(MIN_BUDGET_CHARS)
}

/// Per-category floors, then the remainder by authority, cautions capped. The fractions are empirical starting points. Why: #1011, #994.
fn allocate_injected_context(
    corrections: Vec<String>,
    cautions: Vec<String>,
    lessons: Vec<String>,
    budget: usize,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    const FLOOR_CORR: f64 = 0.40; // highest authority — strongest floor
    const FLOOR_LESS: f64 = 0.30;
    const FLOOR_CAUT: f64 = 0.15;
    const CAP_CAUT: f64 = 0.35; // ceiling on the high-volume auto-source

    let demand = |v: &[String]| -> usize {
        if v.is_empty() {
            0
        } else {
            v.iter().map(String::len).sum::<usize>() + v.len() - 1
        }
    };
    let frac = |f: f64| ((budget as f64) * f) as usize;
    let (dc, dl, dca) = (demand(&corrections), demand(&lessons), demand(&cautions));

    let fc = if dc == 0 { 0 } else { dc.min(frac(FLOOR_CORR)) };
    let fl = if dl == 0 { 0 } else { dl.min(frac(FLOOR_LESS)) };
    let fca = if dca == 0 { 0 } else { dca.min(frac(FLOOR_CAUT)) };

    let mut pool = budget.saturating_sub(fc + fl + fca);
    let ec = (dc - fc).min(pool);
    pool -= ec;
    let el = (dl - fl).min(pool);
    pool -= el;
    let caut_ceiling = frac(CAP_CAUT).saturating_sub(fca);
    let eca = (dca - fca).min(pool).min(caut_ceiling);

    // Stop at the first that does not fit: rank is preserved.
    let take = |v: Vec<String>, allow: usize| -> Vec<String> {
        let mut used = 0usize;
        let mut out = Vec::new();
        for item in v {
            let add = if out.is_empty() { item.len() } else { item.len() + 1 };
            if used + add > allow {
                break;
            }
            used += add;
            out.push(item);
        }
        out
    };
    (
        take(corrections, fc + ec),
        take(cautions, fca + eca),
        take(lessons, fl + el),
    )
}

/// Reads the flow stream directly, always fresh. Ranked file-in-play, fresh, severity, then recency. Why: #994, #1002.
/// Keep its predicate in sync with `darkmux_crew::index`'s `is_detector_caution`.
fn mission_cautions(
    mission_sessions: &crew::corrections::PhaseSessions,
    intent: &std::collections::HashSet<String>,
    workspace_root: &Path,
) -> Vec<String> {
    const CAUTION_LOOKBACK_DAYS: usize = 7;
    if mission_sessions.is_empty() {
        return Vec::new();
    }
    let flows_dir = darkmux_types::config_access::flows_dir();
    let recent = flow::reader::recent_day_files(&flows_dir, CAUTION_LOOKBACK_DAYS);

    let mut found: Vec<(u8, u8, u8, String, String)> = Vec::new();
    for day in &recent {
        for r in flow::reader::day_file_records(day) {
            if r.get("category").and_then(|v| v.as_str()) != Some("telemetry") {
                continue;
            }
            if darkmux_flow::reader::source_of(&r) != Some(darkmux_flow::FlowSource::Detector) {
                continue;
            }
            let in_mission = r
                .get("session_id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| mission_sessions.admits(s));
            if !in_mission {
                continue;
            }
            let Some(darkmux_flow::Payload::TelemetryDetector(finding)) = darkmux_flow::reader::payload_of(&r) else {
                continue;
            };
            let detail = finding.detail.as_str();
            if detail.is_empty() {
                continue;
            }
            let kind = finding.kind.as_str();
            // The darkmux-internal detector kinds say nothing about the code: noise in a brief. Why: #2887, #2799.
            if darkmux_flow::payload::DARKMUX_INTERNAL_DETECTOR_KINDS.contains(&kind) {
                continue;
            }
            let severity = finding.severity.as_str();
            let file = finding.area.as_ref().and_then(|a| a.files.first()).map(String::as_str);
            let code_hash = finding.area.as_ref().and_then(|a| a.code_hash.as_deref());
            let ts = r.get("ts").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let bullet = match file {
                Some(f) => format!("- [{kind}] {detail} (in `{f}`)"),
                None => format!("- [{kind}] {detail}"),
            };
            let norm = file.map(normalize_path_lexical);
            let is_match = norm.as_deref().is_some_and(|f| intent.contains(f)) as u8;
            // Unknown freshness stays fresh: never bury what we can't verify. Why: #1002.
            let fresh = match (code_hash, norm.as_deref()) {
                (Some(h), Some(f)) => match current_file_blake3(workspace_root, f) {
                    Some(cur) => (cur == h) as u8,
                    None => 1,
                },
                _ => 1,
            };
            // Any severity but `warn` floors to 0: revisit if a higher one is introduced. Why: #3923.
            let rank = if severity == "warn" { 1u8 } else { 0u8 };
            found.push((is_match, fresh, rank, ts, bullet));
        }
    }
    // ts is RFC3339: lexicographic order is chronological.
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
    });
    // Not count-capped: the budget governs how many land. Why: #1011.
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for (_, _, _, _, bullet) in found {
        if seen.insert(bullet.clone()) {
            out.push(bullet);
        }
    }
    out
}

/// Both tiers read straight from SQLite; a missing or locked store reads as no lessons, never an error. Why: #994.
fn engagement_lessons(intent: &std::collections::HashSet<String>) -> Vec<String> {
    use crew::lessons;
    let store = lessons::RepoStore::here().ok();
    if let Some(left_out) = store.as_ref().and_then(crew::lessons_stranded::launch_notice) {
        eprintln!("{}", style::warn(&left_out));
    }
    let repo_path = store.map(|s| s.path);
    let global_path = lessons::global_db_path();
    let mut entries = repo_path.as_deref().map(lessons::load_entries_best_effort).unwrap_or_default();
    // `$DARKMUX_HOME` collapses both tiers to one path: don't inject twice.
    if repo_path.as_ref() != Some(&global_path) {
        entries.extend(lessons::load_entries_best_effort(&global_path));
    }
    // File-in-play first; the stable sort keeps the store's order within each group. Why: #1002.
    entries.sort_by_key(|e| {
        let in_play = e
            .file
            .as_deref()
            .map(normalize_path_lexical)
            .is_some_and(|f| intent.contains(&f));
        !in_play
    });
    entries
        .into_iter()
        .map(|e| {
            let scope = e
                .file
                .as_deref()
                .map(|f| format!(" (in `{f}`)"))
                .unwrap_or_default();
            format!("- {}: {}{}", e.title, e.body, scope)
        })
        .collect()
}

/// A degraded phase persists as `Complete`: only the envelope tells, and it only refines a `Complete`. Why: #2406.
fn phase_label_with_outcome(
    s: crew::types::PhaseStatus,
    outcome: Option<crew::envelope::PhaseOutcomeKind>,
) -> DebriefPhaseStatus {
    use crew::types::PhaseStatus as P;
    match s {
        P::Complete if outcome == Some(crew::envelope::PhaseOutcomeKind::Degraded) => {
            DebriefPhaseStatus::Degraded
        }
        P::Planned => DebriefPhaseStatus::Planned,
        P::Running => DebriefPhaseStatus::Running,
        P::Complete => DebriefPhaseStatus::Complete,
        P::Abandoned => DebriefPhaseStatus::Abandoned,
        P::Unknown => DebriefPhaseStatus::Unknown,
    }
}

/// How a phase reads in a debrief: the persisted status, with `Complete`
/// refined to `Degraded` when the envelope says the phase shipped only part
/// of its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DebriefPhaseStatus {
    Planned,
    Running,
    Complete,
    Degraded,
    Abandoned,
    /// (#3035) A status a newer darkmux wrote that this build does not know.
    Unknown,
}

impl DebriefPhaseStatus {
    fn word(self) -> &'static str {
        match self {
            DebriefPhaseStatus::Planned => "planned",
            DebriefPhaseStatus::Running => "running",
            DebriefPhaseStatus::Complete => "complete",
            DebriefPhaseStatus::Degraded => "degraded",
            DebriefPhaseStatus::Abandoned => "abandoned",
            DebriefPhaseStatus::Unknown => "unknown",
        }
    }
}

/// (#2406) One phase's debrief row.
///
/// `reason` is `PhaseOutcome::reason` — e.g. `"2 of 4 task(s) completed, 0
/// errored, 2 abandoned"`. The launcher has been WRITING that string for
/// some time and, until now, nothing ever read it back: a `grep` for
/// `.reason` across `src` and `crates` returned writers only. So naming the
/// mix here is mostly wiring up something already recorded, not computing
/// anything new.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub(crate) struct DebriefPhase {
    id: String,
    /// First line of the phase description.
    description: String,
    /// See [`phase_label_with_outcome`].
    status: DebriefPhaseStatus,
    /// The envelope's own provenance line for this phase's outcome, when it
    /// recorded one.
    reason: Option<String>,
    /// `aborted` when an operator's stop ended a step under this abandoned
    /// phase, as the mission graph's phase node and the run's row say it
    /// (`mission_graph::abandoned_reason_of`, the one roll-up). Absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    abandoned_reason: Option<darkmux_serve::AbandonReason>,
}

impl DebriefPhase {
    fn word(&self) -> &'static str {
        match (self.status, self.abandoned_reason) {
            (DebriefPhaseStatus::Abandoned, Some(darkmux_serve::AbandonReason::Aborted)) => "aborted",
            (status, _) => status.word(),
        }
    }
}

/// A description can come from a ticket or a routed request: escaped.
fn debrief_description_line(description: &str) -> Option<String> {
    let desc = description.lines().next().unwrap_or("").trim();
    (!desc.is_empty()).then(|| format!("  {}", darkmux_types::user_files::escape_text(desc)))
}

fn print_bullets_or_none(items: &[String]) {
    if items.is_empty() {
        println!("  {}", style::dim("(none)"));
        return;
    }
    for line in bullet_lines(items) {
        println!("{line}");
    }
}

/// A correction is the reviewer's own words: escaped, never acted on.
fn bullet_lines(items: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for it in items {
        for (i, line) in it.lines().enumerate() {
            let indent = if i == 0 { "  " } else { "    " };
            out.push(format!("{indent}{}", darkmux_types::user_files::escape_text(line)));
        }
    }
    out
}

/// The mission a debrief is about.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct DebriefMission {
    id: String,
    description: String,
    status: crew::types::MissionStatus,
}

/// (#1000) The debrief ceremony's gathered raw material for one mission. Owned
/// (not borrowed from the loaded mission/phase Vecs) so the gather + render are
/// cleanly separable and the gather is unit-testable without stdout capture.
/// `mission debrief --json`.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct DebriefReport {
    mission: DebriefMission,
    /// Per-phase debrief rows. See [`DebriefPhase`].
    phases: Vec<DebriefPhase>,
    /// Already bullet-formatted by [`mission_cautions`].
    cautions: Vec<String>,
    /// The reviewer's adjudication notes (#849), as recorded.
    corrections: Vec<String>,
    /// (#2421) This mission's own stream-cost summary, read from
    /// `envelope.json`'s `records_emitted` block. `None` when the mission
    /// never finalized (no envelope yet) or finalized under a binary that
    /// predates this field (schema < 1.3) — the debrief renders an honest
    /// "not available" line rather than fabricating zeros in that case
    /// (distinct from a MISS, which `finalize` itself already records as an
    /// all-zero block PLUS an envelope warning naming why).
    records_emitted: Option<crew::records_emitted::RecordsEmitted>,
}

/// Read-only, scoped to the mission's phases' coder runs; no git diffs are reconstructed. Why: #1000.
fn gather_debrief(mission_id: &str) -> Result<DebriefReport> {
    use crew::loader::{load_missions, load_phases};
    // The collectors are uncapped; the debrief truncates for readability. Why: #1011.
    const DEBRIEF_DISPLAY: usize = 10;
    fleet::validate_identifier("mission_id", mission_id)?;

    let missions = load_missions()?;
    let mission = missions
        .iter()
        .find(|m| m.id == mission_id)
        .ok_or_else(|| {
            anyhow::anyhow!("mission `{mission_id}` not found (check `darkmux mission status`)")
        })?;

    let phases = load_phases()?;
    let mission_phases: Vec<&crew::types::Phase> = phases
        .iter()
        .filter(|s| s.mission_id.as_str() == mission_id)
        .collect();

    // Best-effort and read once: the envelope is the only place a `Degraded` phase shows. Why: #2421, #2406.
    let envelope = crew::lifecycle::load_envelope(mission_id).ok().flatten();
    let phase_outcomes: std::collections::BTreeMap<&str, &crew::envelope::PhaseOutcome> = envelope
        .as_ref()
        .map(|env| env.phases.iter().map(|p| (p.phase_id.as_str(), p)).collect())
        .unwrap_or_default();
    let records_emitted = envelope.as_ref().and_then(|env| env.records_emitted.clone());

    let mission_sessions =
        crew::corrections::PhaseSessions::new(mission_id, mission_phases.iter().map(|s| s.id.clone()));

    Ok(DebriefReport {
        mission: DebriefMission {
            id: mission.id.clone(),
            description: mission.description.clone(),
            status: mission.status,
        },
        phases: mission_phases
            .iter()
            .map(|s| {
                let outcome = phase_outcomes.get(s.id.as_str());
                let status = phase_label_with_outcome(s.status, outcome.map(|o| o.outcome));
                let steps = crew::lifecycle::load_steps_for_phase(mission_id, &s.id).unwrap_or_default();
                DebriefPhase {
                    id: s.id.clone(),
                    description: s.description.lines().next().unwrap_or("").trim().to_string(),
                    status,
                    reason: outcome.and_then(|o| o.reason.clone()),
                    abandoned_reason: darkmux_serve::mission_graph::abandoned_reason_of(
                        status == DebriefPhaseStatus::Abandoned,
                        &steps,
                    ),
                }
            })
            .collect(),
        // Retrospective: no files in play, and the operator's cwd is the staleness root. Why: #1002.
        cautions: mission_cautions(
            &mission_sessions,
            &std::collections::HashSet::new(),
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        )
        .into_iter()
        .take(DEBRIEF_DISPLAY)
        .collect(),
        corrections: mission_adjudication_notes(&mission_sessions)
            .into_iter()
            .take(DEBRIEF_DISPLAY)
            .collect(),
        records_emitted,
    })
}

const RECORDS_EMITTED_TOP_ACTIONS: usize = 8;

/// Its `--json` feeds the `darkmux-mission-debrief` skill. Why: #1000.
pub fn debrief(mission_id: &str, json: bool) -> Result<i32> {
    let report = gather_debrief(mission_id)?;

    if json {
        crate::cli_json::emit(&report)?;
        return Ok(0);
    }

    println!(
        "{}",
        style::header(&format!("debrief: mission `{}`", report.mission.id))
    );
    if let Some(line) = debrief_description_line(&report.mission.description) {
        println!("{line}");
    }
    println!();

    println!("{}", style::header("phases"));
    if report.phases.is_empty() {
        println!("  {}", style::dim("(none)"));
    } else {
        for p in &report.phases {
            println!(
                "  {} [{}] {}",
                style::accent(&p.id),
                p.word(),
                style::dim(&p.description)
            );
            // Names the mix: `[degraded]` alone reads the same for 11 of 12 shipped and 1 of 12. Why: #2406.
            if let Some(reason) = &p.reason {
                println!("      {}", style::dim(reason));
            }
        }
    }
    println!();

    println!(
        "{}",
        style::header("detected cautions: the loop pathologies the runs got flagged doing")
    );
    print_bullets_or_none(&report.cautions);
    println!();

    println!(
        "{}",
        style::header("adjudication corrections: what the reviewer recorded")
    );
    print_bullets_or_none(&report.corrections);
    println!();

    println!(
        "{}",
        style::header("records emitted: this mission's own flow-stream cost")
    );
    print_records_emitted(&report.records_emitted);
    println!();

    println!(
        "{}",
        style::dim(
            "distill these into durable lessons (with the why) for the next crew:\n  \
             run the `darkmux-mission-debrief` skill, or:  darkmux memory lesson add --title <t> --body <b>"
        )
    );
    Ok(0)
}

/// `None` prints "not available", distinct from a recorded all-zero miss. Why: #2421.
fn print_records_emitted(records_emitted: &Option<crew::records_emitted::RecordsEmitted>) {
    for line in format_records_emitted_lines(records_emitted) {
        println!("  {line}");
    }
}

/// No `style::` here, so tests assert plain text.
fn format_records_emitted_lines(records_emitted: &Option<crew::records_emitted::RecordsEmitted>) -> Vec<String> {
    let Some(re) = records_emitted else {
        return vec!["(not available: no envelope.json yet, or it predates #2421)".to_string()];
    };
    if re.total_records == 0 {
        return vec!["(no flow records found for this mission: see the envelope's warnings)".to_string()];
    }
    let mut top_actions: Vec<(&String, &u64)> = re.by_action.iter().collect();
    top_actions.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let mut lines: Vec<String> = top_actions
        .into_iter()
        .take(RECORDS_EMITTED_TOP_ACTIONS)
        .map(|(action, count)| format!("{count:>6}  {action}"))
        .collect();
    lines.push(format!(
        "{} total records, {} bytes, {:.0}s dispatch time ({} pair(s), {} open), {:.0}s wall clock",
        re.total_records, re.total_bytes, re.dispatch_seconds, re.dispatch_pairs, re.open_dispatches, re.wall_seconds
    ));
    lines.push(match &re.machine_uid {
        Some(mu) => format!("{} host samples in window (machine `{mu}`)", re.host_samples_in_window),
        None => "no machine_uid on this mission's records: host samples not joined".to_string(),
    });
    lines
}

/// A nudge, never a gate. Why: #1000, #44.
pub fn nudge_mission_debrief(mission_id: &str) {
    // Under the mission's run session, so it lands in the same viewer bucket as the close record.
    if let Ok(run) = RunId::mission(mission_id) {
        let _ = flow::record(flow::FlowRecord {
            tier: flow::Tier::Operator,
            source: Some(darkmux_flow::FlowSource::MissionDebrief),
            ..flow::FlowRecord::for_session(
                &SessionId::run(run),
                flow::Level::Info,
                flow::Category::Review,
                flow::Stage::Debrief,
                darkmux_flow::FlowAction::MissionDebriefPrompt,
                mission_id,
            )
        });
    }
    println!(
        "{}",
        style::dim(&format!(
            "  mission closed: bank its lessons before the next crew:  \
             darkmux mission debrief {mission_id}"
        ))
    );
}

/// A verifier that failed to run: a soft signal for the adjudicator, never an auto-fail. Why: #799.
use crew::step_kinds::parse_failed_verifiers;
use darkmux_trajectory::FailedExec;

/// The only surviving surface of the failed-to-run backstop; it blocks nothing. Why: #799, #44.
pub(crate) fn print_unverified_banner(failed: &[FailedExec]) {
    if failed.is_empty() {
        return;
    }
    println!(
        "\n{}",
        style::warn(&format!(
            "⚠ verification unproven: {} verifier command(s) FAILED TO RUN (never executed, so \
             they verified nothing). A SIGNOFF claiming these passed is contradicted by the \
             runtime's own record:",
            failed.len()
        ))
    );
    for f in failed {
        println!(
            "    {} {}",
            style::accent(&f.command),
            style::dim(&format!("— {}", f.reason))
        );
    }
    println!(
        "  {}",
        style::dim(
            "CONFIRM verification independently before you merge: re-run once the toolchain is \
             fixed, or verify by hand. Nothing downstream holds on this: `mission ship` retired \
             (#1463), and with it the automated verifier-fabrication hold (#799). The frontier \
             orchestrator now does the merge itself: this banner is the only remaining backstop, \
             so treat an unproven SIGNOFF as unverified until you have checked it yourself."
        )
    );
}

/// Read from the main repository's record, never the worktree's `.git`; `None` for anything not safe to force-delete. Why: #3457.
pub(crate) fn checked_out_branch(root: &Path, admin: &Path) -> Option<String> {
    let head = std::fs::read_to_string(admin.join("HEAD")).ok()?;
    let name = head.trim_end_matches(['\n', '\r']).strip_prefix("ref: refs/heads/")?;
    if name.is_empty() || name.starts_with('-') {
        return None;
    }
    let full = format!("refs/heads/{name}");
    let real = HostGit::trusted(root).output(&["rev-parse", "--verify", "--quiet", &full]).ok()?.status.success();
    real.then(|| name.to_string())
}

/// The step's recorded cause, and what the terminal says. Why: #4033.
fn coder_failure(result: &crew::dispatch::DispatchResult) -> String {
    let line = result.failure_line().map(|l| format!(": {}", escape_text(&l))).unwrap_or_default();
    format!("coder dispatch exited {}{line}", result.exit_code)
}

/// Never re-read from the out-dir, which the model can write to. Why: #3923.
fn coder_tokens(result: &crew::dispatch::DispatchResult) -> darkmux_trajectory::TokenSum {
    result.trajectory.as_ref().map(|fold| fold.tokens).unwrap_or_default()
}

/// Tokens only: no currency in product, by design. Why: #3923.
fn print_token_line(t: &darkmux_trajectory::TokenSum) {
    println!(
        "  {} {} {}",
        style::dim("tokens off-meter:"),
        style::accent(&format!("{}", t.total)),
        style::dim(&format!("({} prompt + {} completion)", t.prompt, t.completion))
    );
}

fn print_review_summary(review: &crate::phase_review::PhaseReviewOutput) {
    let verdict_styled = match review.verdict.as_str() {
        "clean" => style::success("clean"),
        "flags-only" => style::warn("flags-only"),
        "blockers" => style::error("blockers"),
        other => other.to_string(),
    };
    println!(
        "  {} {}  {} · {} findings (block {}, flag {}, nit {})",
        style::dim("verdict:"),
        verdict_styled,
        files_changed_text(review.diff_files_changed),
        review.total_findings,
        review.by_severity.block,
        review.by_severity.flag,
        review.by_severity.nit,
    );
    for f in &review.findings {
        println!("{}", review_finding_line(f));
    }
}

/// `None` is said as not measured, never printed as 0. Why: #3703.
fn files_changed_text(files_changed: Option<usize>) -> String {
    match files_changed {
        Some(n) => format!("{n} files changed"),
        None => "files changed: not measured".to_string(),
    }
}

/// Escaped: an escape sequence in the model's text is shown, never acted on.
fn review_finding_line(f: &crate::phase_review::ReviewFinding) -> String {
    let marker = match f.severity.as_str() {
        "BLOCK" | "block" => style::error("✗ BLOCK"),
        "FLAG" | "flag" => style::warn("⚠ FLAG"),
        _ => style::dim("· nit"),
    };
    format!("    {} {}", marker, darkmux_types::user_files::escape_text(&f.text))
}

#[cfg(test)]
#[path = "coder_phase_tests.rs"]
mod tests;
