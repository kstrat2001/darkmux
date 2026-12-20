//! Coder-phase execution — the launch-owned worktree → coder → QA loop.
//!
//! (#1426, ship-4) The `mission run` verb retired: the coder pipeline now
//! runs EXCLUSIVELY through `mission launch coder-phase`, which materializes
//! the same three-Task/three-Step graph as data (`mission-configs/
//! coder-phase.json`) and executes it through the generic scheduler. This
//! module is what the launch path OWNS for that pipeline — per #1352's
//! physical StepKind tiering, the bespoke Tier 3 kinds live with the mission
//! module that drives them:
//!
//!   * [`MissionWorktreeStepKind`] — create an isolated git worktree,
//!   * [`MissionCoderStepKind`] — dispatch the coder role into it,
//!   * [`MissionVerifyStepKind`] — run local `code-reviewer` QA on the diff,
//!
//! plus the injected-context brief-building the coder step feeds on
//! ([`coder_brief`] + the cautions/lessons/corrections allocation), and the
//! two operator-facing whole-mission terminals (#1463): [`finalize`] (the
//! SUCCESS terminal — non-terminal phases → Complete, worktrees torn down,
//! mission Finalized) and [`abort`] (the KILL terminal — the same teardown, phases
//! → Abandoned; whole-mission by default, `--phase` for a single run). [`debrief`]
//! reports on how a mission's phases ended.
//!
//! Why the pipeline stops at a gate: adjudicating the QA findings and
//! deciding to merge are judgment steps that belong to the frontier
//! orchestrator + operator, never to a CLI verb (operator sovereignty, #44;
//! never-auto-merge). `mission launch coder-phase` tees everything up so
//! sign-off is one follow-on step — the frontier orchestrator does the git/gh
//! work by hand (commit → push → PR → merge, its native job — the re-implemented
//! `ship` verb retired in #1463), then `darkmux mission finalize <id>` closes
//! out the darkmux-side state.

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use darkmux_types::host_git::HostGit;
use std::path::{Path, PathBuf};

use crate::crew;
use crate::fleet;
use crate::flow;
use darkmux_types::session_id::{RunId, SessionId};
use darkmux_flow::payload::{MissionRunTerminalPayload, StepResultPayload};
use darkmux_types::style;

/// Emit a mission-run lifecycle flow record for the mission-level events
/// OUTSIDE the worktree→coder→verify Task/Step graph — the `mission finalize` /
/// `mission abort` whole-mission teardown (#1463) (#1230 Packet 4:
/// the graph's own three steps retired their bespoke `mission.run.*`
/// vocabulary in favor of the scheduler's generic step-lifecycle bookends
/// plus [`emit_step_result`]'s companion payload — see that function's doc).
/// Best-effort (observability, never loop-failing).
fn emit_run_record(
    level: flow::Level,
    session: &SessionId,
    phase_id: &str,
    payload: darkmux_flow::Payload,
) {
    let _ = flow::record(crew::dispatch::build_session_record(level, "mission-run", session, Some(phase_id), payload));
}

/// (#1230 Packet 4) Emit a `"step result"` flow record — the rich,
/// kind-specific companion to the scheduler's generic step-lifecycle
/// bookends (`"step start"`/`"step complete"`/`"step error"`, emitted for
/// free by `run_step_graph` itself). Retires the bespoke per-purpose
/// `mission.run.start`/`mission.run.error`/`mission.run.verification`/
/// `mission.run.qa-unavailable`/`mission.run.blocked`/`mission.run.gate`
/// vocabulary those three step kinds and `run()`'s own post-graph gate
/// logic used to emit directly — ONE generic action name now, with `kind`
/// (`"mission.worktree"` | `"mission.coder"` | `"mission.verify"`) plus a
/// free-form `payload` object distinguishing WHICH step and WHAT happened,
/// mirroring the review module's own `step result` (kind-tagged)
/// generic-action-plus-payload convention. Consumers: the viewer's
/// `cycleStage()` and `darkmux-serve`'s `resolve_session` (the `/diff`
/// endpoint) filter on `kind` rather than a per-purpose action string now.
/// (#1463 — the former `session_failed_verifiers` consumer retired with the
/// `ship`-verb verifier-fabrication hold.)
// (#1284 Packet 4a) `pub(crate)` — `mission_launch.rs` reuses this exact
// helper for the SAME `"step result"` flow-record shape when it runs the
// coder-phase graph through the config-launched path, rather than
// reinventing a second vocabulary for the same event.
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

/// The MAIN working tree of the current repository, resolved identically
/// whether invoked from the main checkout or from inside a linked worktree.
///
/// `mission launch coder-phase` creates the phase worktree off this repo and
/// `mission finalize`/`mission abort` recompute that worktree's path from
/// `(repo-name, phase)` to tear it down — both must agree on the repo name.
/// `git rev-parse --show-toplevel` returns the *current* working tree, which
/// inside a mission's linked worktree is the phase dir (basename = phase id,
/// NOT the repo name); using it made teardown from inside a worktree recompute
/// a different (wrong) path than launch created (#846). The first `worktree`
/// entry of `git worktree list --porcelain` is always the main working tree, so
/// it yields the stable repo name AND a valid dir to run worktree teardown from
/// (git refuses to remove the worktree you are standing in).
// (#1284 Packet 4a) `pub(crate)` — `mission_launch.rs`'s coder-phase
// execution path resolves the SAME repo root the teardown verbs do.
pub(crate) fn repo_root() -> Result<PathBuf> {
    let here = std::env::current_dir().context("reading the current directory")?;
    let out = HostGit::trusted(here)
        .output(&["worktree", "list", "--porcelain"])
        .context("running `git worktree list --porcelain`")?;
    if !out.status.success() {
        bail!(
            "`darkmux mission` must be invoked from inside a git repository \
             (git worktree list failed). cd into the engagement's repo first."
        );
    }
    parse_main_worktree(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| anyhow::anyhow!("git worktree list reported no main working tree"))
}

/// Parse the main working tree path from `git worktree list --porcelain`
/// output: the first `worktree <path>` line. Pure, for testability (#846).
fn parse_main_worktree(porcelain: &str) -> Option<PathBuf> {
    porcelain
        .lines()
        .find_map(|l| l.strip_prefix("worktree "))
        // `.lines()` already strips the trailing `\r\n`; deliberately NOT
        // `.trim()` — for an UNQUOTED path git emits it raw, so a worktree dir
        // whose name legitimately ends in whitespace must round-trip intact.
        .filter(|p| !p.is_empty())
        .map(decode_git_path)
}

/// Decode git's C-quoted porcelain path form (#907). When a path contains
/// bytes git considers "unusual" (control chars, high/non-ASCII bytes, `"`,
/// `\`) and `core.quotePath` is on (the default), git wraps the path in
/// double-quotes with C-style escapes (`\t`, `\n`, `\r`, `\"`, `\\`, and octal
/// `\NNN` for raw bytes). An unquoted path is returned verbatim, preserving
/// any legitimate trailing whitespace. Without this, `mission launch`/
/// `finalize`/`abort` would point at the literal quoted string for repos at
/// non-ASCII or special-char paths (fails loudly, no corruption — but breaks
/// the verb).
fn decode_git_path(raw: &str) -> PathBuf {
    if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return PathBuf::from(raw);
    }
    let bytes = &raw.as_bytes()[1..raw.len() - 1];
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' => { out.push(b'\n'); i += 2; }
                b't' => { out.push(b'\t'); i += 2; }
                b'r' => { out.push(b'\r'); i += 2; }
                b'"' => { out.push(b'"'); i += 2; }
                b'\\' => { out.push(b'\\'); i += 2; }
                b'0'..=b'7' => {
                    // Up to 3 octal digits → one raw byte.
                    let mut val: u32 = 0;
                    let mut n = 0;
                    let mut j = i + 1;
                    while n < 3 && j < bytes.len() && bytes[j].is_ascii_digit() && bytes[j] < b'8' {
                        val = val * 8 + u32::from(bytes[j] - b'0');
                        j += 1;
                        n += 1;
                    }
                    out.push(val as u8);
                    i = j;
                }
                // Unknown escape — keep the backslash literally.
                _ => { out.push(bytes[i]); i += 1; }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    // git octal-escapes raw UTF-8 bytes, so the reassembled bytes are UTF-8 in
    // the common case; fall back to the OS-native byte path on unix otherwise.
    match String::from_utf8(out) {
        Ok(s) => PathBuf::from(s),
        Err(e) => {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                PathBuf::from(std::ffi::OsString::from_vec(e.into_bytes()))
            }
            #[cfg(not(unix))]
            {
                PathBuf::from(String::from_utf8_lossy(&e.into_bytes()).into_owned())
            }
        }
    }
}

/// Deterministic worktree path for a phase: `<base>/<repo-name>/<phase-id>`.
/// Recomputable by `mission finalize`/`mission abort` from the same (repo,
/// phase) inputs. The base (`darkmux_types::workdir::worktrees_base_dir`) is
/// outside the main working tree by design — git refuses a worktree nested
/// inside another, and a stable, discoverable location lets the teardown verbs
/// recompute the path without recording it in mission state.
fn worktree_path(repo_root: &Path, phase_id: &str) -> PathBuf {
    let repo_name = repo_root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".to_string());
    darkmux_types::workdir::worktrees_base_dir()
        .join(repo_name)
        .join(phase_id)
}

/// Branch name for a phase's worktree. The phase id is already charset-
/// validated (`fleet::validate_identifier`) before this is called, so it's a
/// safe git ref component; we prefix `darkmux/` to namespace the branch and
/// keep it recognizable as a darkmux-managed worktree branch.
fn branch_name(phase_id: &str) -> String {
    format!("darkmux/{phase_id}")
}

/// (#816) Conventions-aware branch name: the repo's `branch_template`
/// (expanded + validated as a safe git ref) when present, else the
/// darkmux default. Both the coder-phase launch and the finalize/abort
/// teardown must resolve the branch through this one fn so they always agree
/// on the name. A template that can't expand (ticketless mission) or expands
/// to an invalid ref falls back loudly-but-softly to the default.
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

/// Choose which phase to run. Explicit `--phase` wins (validated to belong
/// to the mission and not be terminal). Otherwise auto-select the mission's
/// single next-runnable phase. (#1341) Phases are strictly linear — ordered
/// purely by position in `Mission.phase_ids`, no `depends_on` of their own
/// — so "runnable" is a linear scan: the FIRST phase in that order whose
/// status is `Planned` AND every phase before it is `Complete` (replaces
/// the historical `crew::scheduler::is_ready`/`PhaseNode` graph check,
/// itself a replacement for the even older flat `depends_on.is_empty()`
/// filter). A strictly-linear list has at most ONE next-runnable phase, so
/// the "0 or >1 ready is ambiguous" bail below only ever fires on the
/// EMPTY case now (kept as a real branch for defensiveness — a
/// hand-edited mission JSON could still produce an unexpected shape).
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

/// Create the git worktree for this phase, branching off `base`. If the
/// worktree path already exists (a prior coder-phase launch for the same phase
/// that wasn't finalized or torn down), bail with a pointer rather than
/// clobbering — the operator decides whether to resume, finalize, or
/// `git worktree remove`. (#1463 — `mission ship` retired; the launch-owned
/// finalize path tears the worktree down.)
fn add_worktree(repo_root: &Path, wt_path: &Path, branch: &str, base: &str) -> Result<()> {
    if wt_path.exists() {
        bail!(
            "worktree already exists at {}: a previous `mission launch coder-phase` for this \
             phase hasn't been finalized or torn down. Inspect it, run \
             `darkmux mission finalize <mission>` once its work is merged (tears the worktree \
             down), `darkmux mission abort <mission>` to discard the mission, or \
             `git worktree remove {}` to discard just this worktree.",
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

// ─── (#1230 Packet 3) Task/Step graph — `run()`'s old hand-written
// worktree → coder-dispatch → mechanical-verify sequence, now expressed as
// data (a 3-Task/3-Step graph) and executed through Packet 2's
// `scheduler::run_step_graph` instead of a hand-written function body. The
// GATE (blocker check, sign-off printing) and `ship()` (commit → PR →
// merge) stay outside the graph — genuinely Phase-level land/gate steps
// in #1240's vocabulary, not Steps.
//
// Each step kind below does its OWN printing + `emit_run_record` calls
// (rather than routing through the scheduler's generic `emit` hook) so the
// operator's live console narration keeps its pre-migration ordering: the
// graph is a strict linear chain (worktree → coder → verify, each
// `depends_on` the last), so no step ever runs concurrently with another
// in this specific graph shape, and interleaving each kind's own prints
// inside `run` reproduces `run()`'s old inline ordering exactly.
//
// Rich per-step results (the full `DispatchResult`, the full
// `PhaseReviewOutput`) don't fit the generic `StepOutcome.output: String`
// contract, so each kind stashes its structured result on the run-scoped
// `ArtifactBus` (#1530 Packet 2 — migrated off a bespoke constructor-field
// `Arc<Mutex<Option<T>>>` slot, the same collapse `darkmux-lab`'s review
// pipeline proved out in #1530 Packet 1; see the artifact-name consts below)
// that `register_coder_phase_kinds` (`mission_launch.rs`) reads back after
// `run_step_graph` returns — `Step.output` still carries a plain-text
// summary for consistency with every other step kind's convention.

use crew::step_config::{load, ConfigKind, MissionCoderConfig};
use crew::step_kinds::{resolve_local_seat, CwdPolicy, Port, SeatClaim, StepKind, StepOutcome, StepRunCtx};
use std::any::Any;
use std::sync::{Arc, Mutex};

// ─── #1530 Packet 2: run-scoped ArtifactBus artifact names ────────────────
//
// `MissionCoderStepKind`/`MissionVerifyStepKind`'s structured results —
// historically bespoke `Arc<Mutex<Option<T>>>` constructor fields threaded by
// hand (built in `register_coder_phase_kinds`, read back after
// `run_step_graph` returns in `coder_phase_gate_outcome`) — now ride the
// generic run-scoped `ArtifactBus` (#1530 Packet 0) instead, mirroring
// `darkmux-lab`'s review pipeline migration (#1530 Packet 1 — see that
// module's `REVIEW_ENVELOPE_ARTIFACT` doc for the shared reasoning). Each
// kind's own `provides()` declares the ONE artifact it writes — the
// scheduler's `provides()` pre-scan (see `scheduler::run_step_graph`'s own
// doc) materializes both names from the const-fn defaults below regardless
// of wave order, since coder-phase's graph is a strict linear chain and
// every kind that provides an artifact here is ALSO the kind that runs
// first among the graph's steps that could reference it — no kind in this
// graph merely `requires()`s an artifact without another kind in the SAME
// graph `provides()`-ing it (`coder_phase_gate_outcome`, the one artifact
// *reader* besides the writing kind itself, sits OUTSIDE the graph
// entirely — see the note below).
//
// `register_coder_phase_kinds` mints its OWN `Arc` clone of each slot
// (`CoderPhaseHandles::coder_slot`/`verify_slot`, unchanged in shape) and
// seeds it onto the bus via `run_step_graph`'s caller-seed path BEFORE the
// graph runs — the const factories below only matter as a safety-net
// default (a hand-built `StepRunCtx` in a unit test, or a future caller
// that forgets to seed). Because the caller keeps its own `Arc` clone, it
// reads the SAME instance the kind wrote into directly after
// `run_step_graph` returns — `run_step_graph` itself exposes no post-run
// bus handle (see `ArtifactBus`'s doc: "build-then-freeze", scoped to the
// scheduler's own call), so this is the only way a caller reads a bus
// artifact back out. Exactly the shape `run_review_graph`'s `shared_env`
// already proves out.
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

// ─── #1530 Packet 3b-1: run-scoped ArtifactBus context artifact ───────────
//
// `MissionWorktreeStepKind`/`MissionCoderStepKind`/`MissionVerifyStepKind`
// USED to hold the run's identity (repo_root/wt_path/branch/base/mission_id/
// phase_id/session_id/role) as plain constructor fields, minted fresh by
// `register_coder_phase_kinds` on every `mission launch coder-phase` call —
// the ONLY reason those kinds couldn't yet register into a single global,
// process-lifetime registry (`darkmux-lab`'s review pipeline had the exact
// same shape before #1530 Packet 3a; see that packet's `ReviewStepContext`
// doc for the identical reasoning). Packet 3b-1 closes the same gap here:
// the run's identity now lives on the run-scoped `ArtifactBus` under
// [`CODER_CONTEXT_ARTIFACT`], and all three kinds are stateless (unit)
// structs that read it via `StepRunCtx::artifact` inside `run_streaming`
// (and `seat()`, which gained a `&StepRunCtx` parameter in Packet 3a
// for exactly this kind of read).
//
// Data used by only ONE of the three kinds does NOT move onto this shared
// context — it moves to THAT kind's own `Step.config` instead, stamped once
// by `register_coder_phase_kinds` at build time and read back in
// `run_streaming`, mirroring how #1530 Packet 3a stamped the review judge
// seat's model/passes/max_tokens onto `review-judge-step`'s own config
// rather than widening `ReviewStepContext`. The coder step's `DispatchOpts`
// is the one genuine wrinkle here (see `MissionCoderStepKind::run_streaming`'s
// own doc): `message`/`timeout_seconds`/`image` are stamped onto the coder
// step's config instead of surviving as a `Mutex<Option<DispatchOpts>>`
// take-once constructor field — `DispatchOpts` itself isn't `Clone`, so
// `run_streaming` rebuilds it fresh from context + config on every call
// (only ever once per step in production) rather than caching a pre-built
// instance.
pub(crate) const CODER_CONTEXT_ARTIFACT: &str = "coder.context";

/// (#1530 Packet 3b-1) Context-free default for [`CODER_CONTEXT_ARTIFACT`] —
/// ALWAYS overwritten by `register_coder_phase_kinds`'s caller-seed (via
/// `launch`'s `seed_artifacts` call) before any step reads it — see this
/// constant's module-doc note above. `Clone`/`Default` are new derives added
/// FOR this purpose (every field is itself `Default`); nothing about the
/// per-field semantics changes from the constructor fields they replace.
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

/// Wraps the worktree-creation half of the old hand-written sequence
/// (moved here verbatim from the pre-migration `add_worktree` free
/// function, deleted below — this was its only caller). Printing + the
/// `"step result"` flow record (`kind: "mission.worktree"`) happen HERE, at
/// the same point in the sequence `run()` always emitted them (right after
/// worktree creation succeeds). `darkmux-serve`'s `resolve_session` (the
/// `/diff` endpoint) reads this exact record for its worktree/base/branch
/// payload — see [`emit_step_result`]'s doc.
///
/// **Tier 3 audit (#1352).** `add_worktree` is a `git worktree` shell-out,
/// which on its face looks like it could collapse into Tier 1's
/// `procedural.shell`. Audited: NO — `darkmux-serve`'s `/diff` endpoint
/// depends on the EXACT `kind: "mission.worktree"` flow-record payload
/// shape emitted here (worktree/base/branch/role fields), which
/// `procedural.shell`'s generic stdout-only output doesn't produce, and the
/// CLI success styling (`style::success`) is mission-run-specific
/// presentation. Collapsing would change a downstream consumer's contract
/// — stays Tier 3, physically co-located with the mission module that owns
/// it (see `darkmux-crew`'s `step_kinds::patterns` module doc for the
/// three-tier picture).
// (#1284 Packet 4a) `pub(crate)` (struct + every field) — `mission_launch.rs`
// registers this SAME Tier 3 kind (#1352) when it runs the `coder-phase`
// config through the config-launched path, the proving case for the
// instance-model collapse. Reusing the type directly (rather than a second
// near-identical struct) keeps the `mission.worktree` flow-record shape and
// `darkmux-serve`'s `/diff` contract (see this struct's own doc above)
// byte-identical across both launchers.
/// (#1530 Packet 3b-1) A stateless singleton — no per-run constructor
/// fields. It reads the run's identity off the run-scoped `ArtifactBus`
/// instead (see [`CODER_CONTEXT_ARTIFACT`]'s module-doc note).
pub(crate) struct MissionWorktreeStepKind;

impl StepKind for MissionWorktreeStepKind {
    /// (#2394) [`SeatClaim::NoModel`] — this kind runs `git worktree add`
    /// and stamps the run's context artifact. It has always needed no model
    /// residency (the test harness's host factory panics if it is ever
    /// consulted); now it SAYS so, so it also stops queueing behind the
    /// an endpoint's concurrency limit.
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

    /// (#1530 Packets 2/3b-1) Declares the `Data` port the downstream
    /// `mission.coder`/`mission.verify` steps conceptually depend on — the
    /// worktree this kind creates — plus [`CODER_CONTEXT_ARTIFACT`]: this is
    /// the pipeline's EARLIEST consumer of the run-scoped context (the
    /// graph's first step), so declaring `provides()` here is sufficient
    /// regardless of which wave the other two consumers land in (mirrors
    /// `darkmux-lab`'s `ReviewBundleStepKind::provides()`'s own reasoning).
    /// `register_coder_phase_kinds`'s caller-seed always overwrites this
    /// factory's context-free default with the real, run-stamped value
    /// before any step reads it. `Port::data("worktree")` is annotation
    /// only (`Port::data`'s doc): the REAL dependency is `Task::depends_on`
    /// (the graph's linear chain).
    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 2] =
            [Port::data("worktree"), Port::artifact(CODER_CONTEXT_ARTIFACT, make_coder_context_artifact)];
        &PORTS
    }

    /// (#2577 audit) `CwdPolicy::NoAmbientDependency` (the trait default,
    /// stated explicitly here) — `add_worktree`'s `git worktree add` always
    /// runs against `ctx.repo_root`, resolved once at launch setup (before
    /// the graph runs at all — `mission_launch.rs`'s `coder_phase::
    /// repo_root()`), never re-read from the process's ambient directory
    /// inside this kind's own `run_streaming`. Not a `StepKindRegistry::
    /// with_builtins()` member, so the registry conformance test cannot
    /// see this kind — audited by hand for #2577.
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
        // The phase's coder-run session, in this step's run.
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

/// The coder-dispatch step's rich result — stashed onto the run-scoped
/// `ArtifactBus` under [`CODER_RESULT_ARTIFACT`] (#1530 Packet 2) since it
/// doesn't fit the generic `StepOutcome.output: String` contract.
/// `register_coder_phase_kinds` reads it back (via its own `coder_slot` `Arc`
/// clone, seeded onto the same bus entry) after `run_step_graph` returns to
/// reconstruct the exact detail the pre-migration inline code had at hand.
// (#1284 Packet 4a) `pub(crate)` — read back by `mission_launch.rs` after
// `run_step_graph` returns, same as `run()` does below, to build its own
// `MissionEnvelope` summary.
pub(crate) struct CoderStepResult {
    pub(crate) failed_verifiers: Vec<darkmux_trajectory::FailedExec>,
    pub(crate) tokens_total: u64,
}

/// Wraps the coder-dispatch half of the old hand-written sequence
/// (`fleet::dispatch_routed` → token tally → exit-code branch → verifier
/// parsing). `opts.machine` is always `None` on the coder-phase launch path
/// (no `--machine` flag), and `fleet::dispatch_routed` with
/// `machine: None` falls straight through to `crew::dispatch::dispatch` —
/// so calling `dispatch::dispatch` directly here is behavior-identical and
/// avoids a `darkmux-crew` → `darkmux-fleet` dependency cycle (fleet
/// depends on crew, not the reverse — see `crates/darkmux-fleet/src/
/// routing.rs`'s module doc).
///
/// **A non-zero exit code is a Step-level `Err`, not a `Complete`.**
/// `dispatch::dispatch` itself returns `Ok(DispatchResult)` even when the
/// dispatched coder exited non-cleanly (the container ran; the coder's OWN
/// run didn't finish cleanly) — treating that as `NodeStatus::Complete`
/// would let the scheduler mark `verify` ready even though `run()` never
/// wanted QA to run against a failed coder dispatch. Returning `Err` here
/// maps that onto `NodeStatus::Error`, which correctly makes `verify`
/// unreachable (see `scheduler::reachable`) — the same "coder failed, skip
/// QA entirely" behavior the pre-migration early-`return Ok(1)` had.
///
/// **Tier 3 audit finding (#1352).** This kind wraps THE SAME
/// `crew::dispatch::dispatch` primitive Tier 1's `dispatch.internal` wraps
/// — a genuine follow-up candidate for collapsing into `dispatch.internal`
/// config someday. Not done in this packet: the CLI printing
/// (`style::success`/`style::error` with mission-specific remediation
/// text), the `mission.coder` flow-record vocabulary + `mission_id`/
/// `phase_id`/`session_id` fields (a DIFFERENT shape from
/// `dispatch.internal`'s own `"step result"`/`kind: "dispatch.internal"`
/// record), and the `ArtifactBus` result mechanism (#1530 Packet 2) it reads
/// rich detail back through are all real behavior/envelope differences a
/// collapse would have to change or drop — outside this packet's
/// pure-refactor scope. Left documented, not forced.
///
/// (#1530 Packet 3b-1) A stateless singleton — no `Mutex<Option<DispatchOpts>>`
/// take-once constructor field, no `wt_path`/`mission_id`/`phase_id`/
/// `session_id`/`role_id`. The run's identity comes off the `ArtifactBus`
/// ([`CODER_CONTEXT_ARTIFACT`]); `DispatchOpts`'s `timeout_seconds`/`image`
/// fields come off this step's own `Step.config`, stamped once by
/// `register_coder_phase_kinds`. `run_streaming` below rebuilds `DispatchOpts`
/// fresh from context + config on every call — `DispatchOpts` itself isn't
/// `Clone`, so there's no instance to cache; this kind's `run_streaming` only
/// ever runs once per step in production anyway, so a take-once `Mutex` slot
/// bought nothing here that a plain rebuild doesn't already give for free.
///
/// (#1546) `message` is no longer among those stamped config fields —
/// composing the coder brief (the mission/phase disk load, the prior-
/// adjudication-corrections/detected-cautions/engagement-lessons walk, the
/// rank + budget allocation (#1011), the operator-facing provenance
/// printing (#1426 ship-4), and the final [`coder_brief`] assembly) is now
/// this `run_streaming`'s OWN first step, not something
/// `register_coder_phase_kinds` hands it pre-composed. What IS still
/// stamped at build time is `injected_budget_chars` — the one genuinely
/// build-time-knowable input (the default profile's context window +
/// operator fraction, no dependency on anything the graph produces) — plus
/// `mission_id`/`phase_id`/`wt_path`, which already ride
/// `CoderPhaseContext`. `run_streaming` is this composition's ONE call
/// site (`register_coder_phase_kinds` never calls it), so the
/// "recomputing it would double-print the provenance lines and re-walk
/// disk" hazard the pre-#1546 design worried about can't arise structurally
/// — there's nowhere else it could be called from. Mirrors #1545's
/// `ReviewBundleStepKind::run_streaming`, which made the SAME move (bundle
/// resolution out of the launcher's pre-graph prelude, into the bundle
/// step's own `run_streaming`) for the review pipeline.
// (#1284 Packet 4a) `pub(crate)` — see `MissionWorktreeStepKind`'s doc.
pub(crate) struct MissionCoderStepKind;

impl StepKind for MissionCoderStepKind {
    fn id(&self) -> &'static str {
        ConfigKind::MissionCoder.id()
    }

    fn display_name(&self) -> &'static str {
        "Coder"
    }

    /// (#1530 Packets 2/3b-1) Consumes the worktree the `mission.worktree`
    /// step creates (annotation only — see `MissionWorktreeStepKind::
    /// provides`'s doc) and reads `CODER_CONTEXT_ARTIFACT` which that same
    /// step's `provides()` declares — so it does not need to declare it
    /// again here (`Port::artifact`'s factory is never invoked for a
    /// `requires()` port — see `ReviewJudgeStepKind::requires()`'s doc in
    /// `darkmux-lab` for the identical reasoning).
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

    /// (#2577 audit) `CwdPolicy::NoAmbientDependency` (the trait default,
    /// stated explicitly here) — this kind spawns no subprocess of its
    /// own; it dispatches a model turn via `crew::dispatch::dispatch`,
    /// passing `workdir: Some(ctx.wt_path.clone())` explicitly (the same
    /// worktree path `MissionWorktreeStepKind` resolves). Was previously
    /// covered only by the trait default (silently, with no row naming
    /// this a checked audit) — a #2577-review finding. Not a
    /// `StepKindRegistry::with_builtins()` member, so the registry
    /// conformance test cannot see this kind — audited by hand.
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
        // The phase's coder-run session, in this step's run.
        let session = SessionId::phase(run_ctx.run_id().clone(), &ctx.phase_id);

        // (#1546) Compose the brief HERE — the pipeline's ONE call site for
        // it (see this struct's own doc for the full reasoning: no other
        // caller exists, so there's no double-print/double-disk-walk hazard
        // to guard against).
        //
        // TWO consequences of composing here rather than in the launcher,
        // both deliberate and both verified inert today:
        //
        // 1. CONSOLE ORDER. The provenance lines this prints now land AFTER
        //    "✓ worktree ready at …" instead of before it. The retired
        //    prelude's comment cited preserving the pre-#1530 ordering as a
        //    reason to stamp early; that reason is retired with it. The new
        //    position is the better one — provenance now sits immediately
        //    adjacent to the dispatch it describes — and nothing
        //    machine-parses this path's stdout (the `emit=-` contract
        //    belongs to the review launcher, a different function).
        // 2. CAUTION FRESHNESS. `mission_cautions` staleness-checks against
        //    `wt_path`, which now EXISTS (the worktree step ran first) where
        //    the prelude always saw a not-yet-created dir. Freshness feeds
        //    only the caution sort key — never filtering, never bullet text
        //    — so it can at most reorder cautions within the budget. Inert
        //    today because mission ids are freshly minted per run (#1503),
        //    so no pre-existing flow record carries this run's session ids
        //    and the caution set is empty at composition time. Named here
        //    because it stops being inert if mission-id reuse ever returns.
        //
        // `mission_id`/`phase_id`/`wt_path` are the SPEC
        // already on `ctx`; `injected_budget_chars` is the one
        // coder-step-specific SPEC value, stamped onto this step's own
        // config at build time (`register_coder_phase_kinds`) since it's
        // genuinely knowable then — everything else `coder_brief_with_injected_context`
        // needs (the mission/phase records, the corrections/cautions/lessons
        // walk) is data this composition itself has to produce, so it stays
        // run-time work rather than something a build-time stamp could carry.
        let cfg: MissionCoderConfig = load(step, ConfigKind::MissionCoder)?;
        let stamped = |key: &str| {
            anyhow!("register_coder_phase_kinds always stamps `{key}` onto the coder step's config; step `{}` has none", step.id)
        };
        let injected_budget_chars = cfg.injected_budget_chars.ok_or_else(|| stamped("injected_budget_chars"))?.0 as usize;
        // (#1546) Composition failure must stay AUDIBLE. Before this move it
        // was a registration `Err` returned out of `launch`, which
        // `fn main() -> Result<()>` printed as a full anyhow chain. Inside
        // the graph, a step `Err`'s text reaches no console — the scheduler
        // prints nothing — so without this the operator would see
        // "✓ worktree ready at …", then silence, then exit 1, while the
        // persisted envelope reason says "coder dispatch failed before a
        // reviewable gate", MISATTRIBUTING a brief-composition failure to
        // the dispatch. Print the real cause where the operator is looking;
        // the error still propagates unchanged for the terminal state.
        let message = coder_brief_with_injected_context(
            &ctx.mission_id,
            &ctx.phase_id,
            &ctx.wt_path,
            injected_budget_chars,
        )
        .inspect_err(|e| {
            eprintln!("{}", style::error(&format!("✗ composing the coder brief failed: {e:#}")));
        })?;

        // (#1530 Packet 3b-1) Rebuild `DispatchOpts` fresh from the run-scoped
        // context plus this step's own stamped config — see this struct's
        // own doc for why a rebuild replaces the former take-once `Mutex`
        // slot. `timeout_seconds`/`image` are the two remaining fields
        // `register_coder_phase_kinds` computed once at build time; everything
        // else is either a constant every coder-phase dispatch has always
        // used, or comes straight off the context.
        let timeout_seconds = cfg.timeout_seconds.ok_or_else(|| stamped("timeout_seconds"))?.saturating_u32();
        let image = cfg.image;

        let opts = crew::dispatch::DispatchOpts {
            declared_runtimes: Default::default(),
            workdir_git_writable: false,
            finding_sites: None,
            // (#2914) Work never runs on the utility model.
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
            // (#1483) Stamp the graph step id so the live trajectory tailer
            // can attribute this AGENTIC seat's per-turn / per-tool /
            // per-token flow records to the coder seat card. The coder
            // dispatch runs under its phase's session, not the step's own,
            // so without the step id its live turn+tool climb was
            // unattributable and the seat never ticked.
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
            eprintln!(
                "{}",
                style::error(&format!(
                    "✗ coder dispatch exited {exit_code}: see stderr above. The phase stays \
                     Running and the worktree is left at {} for inspection. Re-launching \
                     `darkmux mission launch coder-phase` will refuse until you tear it down: \
                     `darkmux mission abort {} --phase {}`.",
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
            anyhow::bail!("coder dispatch exited {exit_code}");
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

    /// (#2394) A local coder dispatch. The run's identity comes off the
    /// `ArtifactBus`; without it there is no role to resolve, so the claim
    /// names that rather than falling through as if this step ran no model.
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

/// Wraps the mechanical-verify half of the old hand-written sequence
/// (`phase_review::phase_review_output_at` against the worktree diff). Its
/// `run()` role is ALWAYS `"code-reviewer"` — that's hardcoded inside
/// `phase_review_output_at` itself (the coder-phase QA gate), not something
/// the caller overrides.
///
/// **Tier 3 (#1352), on purpose.** Wraps the whole `phase_review`
/// mechanical-review pipeline (a multi-step process of its own, not a
/// single dispatch), with a hardcoded role and coder-phase-specific
/// CLI/`ArtifactBus`-result plumbing (#1530 Packet 2). No second consumer
/// visible today — stays physically co-located with the mission module
/// that owns it.
///
/// (#1530 Packet 3b-1) A stateless singleton — no `wt_path`/`base`/
/// `phase_id` constructor fields. The run's identity comes off the
/// `ArtifactBus` (`CODER_CONTEXT_ARTIFACT`, readable from BOTH
/// `run_streaming` and `seat()` — see `StepKind::seat`'s own doc,
/// #1530 Packet 3a).
// (#1284 Packet 4a) `pub(crate)` — see `MissionWorktreeStepKind`'s doc.
pub(crate) struct MissionVerifyStepKind;

impl StepKind for MissionVerifyStepKind {
    fn id(&self) -> &'static str {
        ConfigKind::MissionVerify.id()
    }

    fn display_name(&self) -> &'static str {
        "Verify (QA)"
    }

    /// (#1530 Packets 2/3b-1) Consumes the `mission.coder` step's output
    /// (annotation only — see `MissionWorktreeStepKind::provides`'s doc), and
    /// reads `CODER_CONTEXT_ARTIFACT` which `mission.worktree`'s `provides()`
    /// declares — so it does not need to declare it again here. It declares
    /// no `worktree` DATA port (#2312): the worktree reaches it through that
    /// artifact, and the task wired directly upstream is the coder's, so a
    /// `worktree` requirement could never be met by `depends_on`.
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

    /// (#1530 Packet 2) THE sign-off gate of the coder-phase pipeline — see
    /// `StepKind::is_gate`'s own doc for the full mechanism.
    /// `coder_phase_gate_outcome` (`mission_launch.rs`) discovers this step
    /// via this declaration rather than a hardcoded `"<phase>-verify-step"`
    /// id convention.
    fn is_gate(&self) -> bool {
        true
    }

    /// (#2577 audit) `CwdPolicy::NoAmbientDependency` (the trait default,
    /// stated explicitly here) — `phase_review_output_at`'s `git diff`/
    /// `git branch --show-current` calls always run against `ctx.wt_path`,
    /// the phase's own worktree, never the process's ambient directory.
    /// Not a `StepKindRegistry::with_builtins()` member — audited by hand
    /// for #2577.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(
        &self,
        _step: &crew::types::Step,
        // (#1550 cluster item 5) `_task.role_id` is never read — the
        // reviewer role is hardcoded to `code-reviewer` below (via
        // `phase_review_output_at`) regardless of what `coder-phase.json`'s
        // `build-verify` task declares. See that task's own `notes` entry
        // for why this is documented-decorative rather than wired: the
        // reviewer prompt's TEXT also self-identifies as "the darkmux
        // `code-reviewer` role" (src/phase_review.rs), so making this
        // role-configurable is a real feature (a role-agnostic prompt), not
        // a one-field wire.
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

        // (#3457) The coder's run had the worktree mounted read-write, so git
        // reads it only through the git dir the main repository holds.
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

    /// (#2394) A local `code-reviewer` dispatch — see
    /// `MissionCoderStepKind::seat` for the missing-artifact case.
    fn seat(
        &self,
        _step: &crew::types::Step,
        // (#1550 cluster item 5) Same decorative `role_id` as `run_streaming`
        // above — the seat below is computed for `code-reviewer`
        // unconditionally, never `_task.role_id`.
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

/// (#1426 ship-4 / #1463) Resolve the on-disk worktree of a gate-held
/// coder-phase run for `mission finalize`/`mission abort`. `mission launch
/// coder-phase` sets the worktree from its operator-supplied `workdir` input
/// and persists it on the phase's tasks (`Task.workdir`); read it back so
/// finalize/abort target the ACTUAL worktree even when the operator launched
/// into a non-default location. Falls back to the derived
/// `worktree_path(root, phase_id)` (the retired `mission run`'s own convention)
/// when no task records a workdir — an old on-disk run, or a phase whose task
/// records predate the workdir plumbing.
fn resolve_run_workdir(mission_id: &str, phase_id: &str, root: &Path) -> PathBuf {
    crew::lifecycle::load_tasks_for_phase(mission_id, phase_id)
        .ok()
        .into_iter()
        .flatten()
        .find_map(|t| t.workdir)
        .unwrap_or_else(|| worktree_path(root, phase_id))
}

/// (#1463/#3457) finalize's data-loss guard for one worktree: whether it holds
/// work the operator has not saved, read through the git dir the main
/// repository holds (`admin`). When the repository has no record of the
/// worktree, darkmux cannot check it without reading what the run left
/// there, so it counts as unsaved and is left in place.
fn holds_unsaved_work(admin: &Result<PathBuf>, wt_path: &Path) -> bool {
    match admin {
        Ok(admin) => worktree_has_unsaved_work(&HostGit::run_written(admin, wt_path)),
        Err(e) => {
            eprintln!("{}", style::warn(&format!("cannot check {} for unsaved work: {e:#}", wt_path.display())));
            true
        }
    }
}

/// Force-remove a phase's worktree (a gate-held run has uncommitted work by
/// design; on `abort` that's intentional, and on `finalize` the unsaved-work
/// guard already spared any UNSAVED tree). Best-effort: a failure is
/// reported, never fatal. (#3457) `worktree remove` validates the `.git`
/// pointer file, which a run may have replaced, so it is put back first
/// when the main repository names the worktree's git dir (`admin`).
fn remove_phase_worktree(root: &Path, wt_path: &Path, admin: Option<&PathBuf>) {
    if let Some(Err(e)) = admin.map(|a| restore_worktree_pointer(wt_path, a)) {
        eprintln!("{}", style::warn(&format!("could not restore {}/.git: {e}", wt_path.display())));
    }
    match HostGit::trusted(root).output(&["worktree", "remove", "--force", &wt_path.to_string_lossy()]) {
        Ok(o) if o.status.success() => {
            println!("{}", style::success(&format!("✓ removed worktree {}", wt_path.display())));
        }
        Ok(o) => eprintln!(
            "{}",
            style::warn(&format!(
                "git worktree remove failed: {}: you may need `git worktree prune`.",
                String::from_utf8_lossy(&o.stderr).trim()
            ))
        ),
        Err(e) => eprintln!("{}", style::warn(&format!("git worktree remove errored: {e:#}"))),
    }
}

/// (#3457) Refuse `root` as the MAIN repository of the coder worktree at
/// `wt_path` when it lies inside that worktree, or under darkmux's worktrees
/// base (where every coder worktree lives by default). Either means the root
/// was resolved from a cwd inside a worktree a run had mounted read-write,
/// whose `.git` is whatever the run left there: git would read the run's
/// config and HEAD as the main repository's.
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

/// (#3457) The cwd's repository as the main repo a coder phase creates its
/// worktree at `wt_path` from, refused when [`refuse_as_main_repo`] refuses
/// it: a cwd inside a coder worktree answers with whatever a run left in its
/// `.git`, so nothing is created from it.
pub(crate) fn launch_repo_root(wt_path: &Path) -> Result<PathBuf> {
    let root = repo_root()?;
    refuse_as_main_repo(&root, wt_path)?;
    Ok(root)
}

/// (#3457) The main repository and worktree a phase's teardown works on: the
/// repo darkmux recorded at launch (`Task.repo_root`), else `ambient` (the
/// cwd's, for records written before the field existed), refused when it is
/// the worktree or under the worktrees base ([`refuse_as_main_repo`]).
/// `None` skips the git teardown: no repository, or a refused one.
fn teardown_target(mission_id: &str, phase_id: &str, ambient: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
    let recorded = crew::lifecycle::load_tasks_for_phase(mission_id, phase_id)
        .ok()
        .into_iter()
        .flatten()
        .find_map(|t| t.repo_root);
    let root = recorded.or_else(|| ambient.map(Path::to_path_buf))?;
    let wt_path = resolve_run_workdir(mission_id, phase_id, &root);
    match refuse_as_main_repo(&root, &wt_path) {
        Ok(()) => Some((root, wt_path)),
        Err(e) => {
            eprintln!("{}", style::warn(&format!("skipping the git teardown of phase {phase_id}: {e:#}")));
            None
        }
    }
}

/// (#3457) The branch `mission launch coder-phase` created the phase's
/// worktree on, as persisted on its worktree task (`Task.branch`). `None`
/// for task records written before the field existed.
fn resolve_run_branch(mission_id: &str, phase_id: &str) -> Option<String> {
    crew::lifecycle::load_tasks_for_phase(mission_id, phase_id)
        .ok()
        .into_iter()
        .flatten()
        .find_map(|t| t.branch)
}

/// (#3457) The git directory of the linked worktree at `wt_path`, found from
/// the MAIN repository: the `<common dir>/worktrees/<name>` entry whose
/// `gitdir` back-link names `<wt_path>/.git`. Never read from the worktree's
/// own `.git`: a dispatch had the worktree mounted read-write, and a run can
/// replace that pointer file with a directory whose config runs commands or
/// whose HEAD names another branch. A `repo_root` that
/// [`refuse_as_main_repo`] refuses is an error, never a git dir.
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

/// The `<admin>/gitdir` back-link of a worktree admin dir, as an absolute
/// path with its directory part resolved and its last component (`.git`)
/// NOT followed: a run may have replaced `.git` with a symlink.
fn back_link(admin: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(admin.join("gitdir")).ok()?;
    let link = PathBuf::from(text.trim_end_matches(['\n', '\r']));
    // git 2.48's `worktree.useRelativePaths` writes it relative to `admin`.
    let link = if link.is_relative() { admin.join(link) } else { link };
    Some(link.parent()?.canonicalize().ok()?.join(link.file_name()?))
}

/// (#3457) The coder phase's worktree, for host git: the git dir the main
/// repository holds for it plus the work tree, so git discovers nothing from
/// what the run wrote. See [`worktree_admin_dir`].
pub(crate) fn worktree_host_git(repo_root: &Path, wt_path: &Path) -> Result<HostGit> {
    Ok(HostGit::run_written(worktree_admin_dir(repo_root, wt_path)?, wt_path))
}

/// (#3457) Rewrite `<wt_path>/.git` as the pointer file to `admin` that
/// `git worktree add` wrote, replacing whatever a run left there (a
/// directory, a symlink, a pointer elsewhere), so `git worktree remove`
/// validates and tears the worktree down. Only called right before that
/// removal, so an intact pointer is simply rewritten. `remove_dir_all` does
/// not follow symlinks.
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

/// (#1426 ship-4 / #1433) After the narrow single-phase `abort --phase` drives
/// a phase to a terminal status, bring the MISSION to an honest terminal state
/// too — but only when EVERY phase is terminal (Complete/Abandoned). A mission
/// with a still-open phase elsewhere stays Active so the operator finishes the
/// remaining phases. The envelope's per-phase outcomes come from each phase's
/// ACTUAL on-disk status (#1433's honest-finalize discipline — never a uniform
/// status stamped across phases): a Complete phase reads `Complete`, an
/// abandoned one reads `Abandoned`. Best-effort — a load hiccup leaves the
/// mission as-is (reconcilable via `darkmux mission finalize`), never fails the
/// abort.
///
/// (#1877 item 4 — deliberately deferred, NOT this PR) This function's only
/// non-test caller is the narrow single-phase `mission abort --phase`
/// reconcile below — the whole-mission `mission finalize`/`mission abort`
/// (`terminate_mission`, this file) don't build a `MissionEnvelope` at all,
/// and a coder-phase `mission launch` that reaches the operator gate stops
/// there with no finalize (see `mission_launch.rs::launch`'s own doc).
/// coder-phase's real MissionEnvelope-touching sites — this function on the
/// narrow abort path, `reconcile_and_finalize_on_error` on `launch`'s
/// pre-gate failure path (both hand-construct `status` directly, never a
/// `RunOutcome`) — are the SECOND consumer #1877's own tracking issue names
/// for `RunOutcome`/`MissionEnvelope::outcome` (a coder's own docket —
/// files touched, QA findings addressed — is exactly the kind of
/// partitioned work review's flags already are). Wiring it up is its own
/// acceptance test, deferred — but the actual blocker on ALL these sites is
/// the same one documented next to `mission_launch.rs`'s `build_envelope`:
/// `MissionOutcomeStatus::from_outcome` (`crates/darkmux-crew/src/
/// envelope.rs`) has no route to `Error`, so this function's all-abandoned
/// case (today `Degraded`, honestly `RunOutcome::Empty` then `Degenerate`
/// once adopted) would be a status change, not a pure refactor. This
/// function keeps constructing `status` directly via `MissionEnvelope::new`,
/// same as before.
fn finalize_mission_if_complete(mission_id: &str) {
    use crew::envelope::{MissionEnvelope, MissionOutcomeStatus, PhaseOutcome, PhaseOutcomeKind};
    use crew::types::PhaseStatus;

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
        // A mix (or all abandoned) — real work happened but not every phase
        // completed cleanly; Degraded reads honestly on the board. Not routed
        // through `MissionOutcomeStatus::decide`: over phase counts it would
        // read an all-abandoned mission as `Error`, a verdict change here.
        MissionOutcomeStatus::Degraded
    };
    let mut envelope = MissionEnvelope::new(mission_id, status, &[]);
    envelope.phases = outcomes;
    // `finalize_mission` re-applies each (already-terminal) phase outcome as a
    // benign idempotent no-op, closes the mission, and persists envelope.json.
    crew::envelope::finalize_mission(&envelope);
}

/// The recorded truth a whole-mission cleanup drives each surviving phase to
/// (#1463). `mission finalize` records SUCCESS (`Complete`); `mission abort`
/// records a KILL (`Abandoned`). Both tear down whatever worktrees + branches
/// exist and then close the mission — they differ only in this terminal.
#[derive(Clone, Copy, PartialEq)]
enum MissionTerminal {
    Finalize,
    Abort,
}

impl MissionTerminal {
    /// The CLI verb (also the `mission.run.<verb>` flow-record action stem).
    fn verb(self) -> &'static str {
        match self {
            MissionTerminal::Finalize => "finalize",
            MissionTerminal::Abort => "abort",
        }
    }
    /// The terminal phase status this drives each phase to.
    fn phase_status_label(self) -> &'static str {
        match self {
            MissionTerminal::Finalize => "Complete",
            MissionTerminal::Abort => "Abandoned",
        }
    }
}

/// Tear down one phase's worktree + branch (best-effort — a missing one is
/// reported, never fatal) and drive the phase to `kind`'s terminal status.
/// Shared by `mission finalize`, `mission abort` (whole-mission), and the
/// narrow single-phase `--phase` abort (#1463). Emits a `mission.run.<verb>`
/// flow record for the phase. `root` is the repo the cwd resolves to, used
/// only when the phase's records name no main repo (#3457: they do since the
/// launch records `Task.repo_root`; see [`teardown_target`]); `None` when
/// finalize/abort runs outside any git repo (a pure-planning mission that never
/// created a worktree) — the phase flip + close still happen, only the
/// worktree/branch git teardown is skipped (there's nothing to remove).
fn teardown_and_terminate_phase(
    root: Option<&Path>,
    mission: &crew::types::Mission,
    phase: &crew::types::Phase,
    conv: Option<&crate::conventions::Conventions>,
    kind: MissionTerminal,
) {
    use crew::types::PhaseStatus;
    let mission_id = &mission.id;

    // Worktree/branch teardown only runs inside a git repo. A pure-planning
    // mission (no worktrees) finalized from a non-git dir skips it entirely.
    let mut branch: Option<String> = None;
    let mut wt_display: Option<String> = None;
    // (#1426 ship-4) Target the ACTUAL launch worktree (Task.workdir), and
    // delete the branch the worktree is actually on — a launch may have used
    // a non-default workdir/branch. Fall back to the derived path/name when
    // the worktree is already gone or a task didn't record one. (#3457) The
    // main repo is the recorded one, never a cwd inside the worktree.
    if let Some((root, wt_path)) = teardown_target(mission_id, &phase.id, root) {
        let root = root.as_path();
        let wt_exists = wt_path.exists();
        // (#3457) `Some` here means the branch is the one darkmux recorded
        // when it created the worktree — a REAL ref. Never read from the
        // worktree's HEAD: the run had the worktree mounted read-write and
        // could point its `.git` at a HEAD naming any branch in the repo.
        // The conventions fallback is only a DERIVED guess, for a phase
        // whose task records predate the field or that never launched.
        // The worktree's git dir, from the main repository (never from the
        // worktree's own `.git`).
        let admin = wt_exists.then(|| worktree_admin_dir(root, &wt_path));
        // A task an older darkmux wrote has no recorded branch: the branch is
        // then the one the main repository's record of the worktree has
        // checked out, read before the worktree (and that record) is removed.
        // A name only derived from conventions is never confirmed: it may be
        // an unrelated branch of the operator's.
        let recorded_branch = resolve_run_branch(mission_id, &phase.id);
        let confirmed = recorded_branch
            .or_else(|| admin.as_ref().and_then(|a| a.as_ref().ok()).and_then(|a| checked_out_branch(root, a)));
        let b = confirmed.clone().unwrap_or_else(|| conventions_branch(phase, mission, conv));

        // (#1463) SUCCESS-path data-loss guard. `mission finalize` runs AFTER
        // the frontier orchestrator has committed + pushed the work by hand —
        // the retired `ship` did the git itself; finalize does not. If the
        // worktree still holds uncommitted changes or unpushed commits, the
        // operator has NOT saved it, so destroying it here would lose the
        // coder's implementation. Skip THIS phase's git teardown, warn loudly
        // naming the path, and still flip the phase Complete + close the mission
        // (surface-don't-block, #44). Only finalize (the SUCCESS terminal) is
        // guarded; `abort` is destroy-by-intent and tears down regardless.
        let unsaved = kind == MissionTerminal::Finalize && admin.as_ref().is_some_and(|a| holds_unsaved_work(a, &wt_path));

        if unsaved {
            eprintln!(
                "{}",
                style::warn(&format!(
                    "worktree {} has uncommitted or unpushed work: SKIPPING its git teardown so \
                     nothing is lost. Push/merge it, then remove it by hand: `git worktree remove \
                     {}` + `git branch -D {}`. The phase still completes and the mission still \
                     closes.",
                    wt_path.display(),
                    wt_path.display(),
                    confirmed.as_deref().unwrap_or("<its branch, from `git worktree list`>")
                ))
            );
        } else {
            // Remove the worktree (force — a gate-held run has uncommitted work
            // by design; on `abort` that's intentional, and on `finalize` the
            // guard above already spared any UNSAVED tree). Best-effort: a
            // missing worktree is reported, never fatal.
            match &admin {
                Some(admin) => remove_phase_worktree(root, &wt_path, admin.as_ref().ok()),
                None => println!("{}", style::dim(&format!("worktree {} already gone", wt_path.display()))),
            }

            delete_phase_branch(root, &wt_path, wt_exists, confirmed.as_deref(), &b);
        }
        wt_display = Some(wt_path.display().to_string());
        branch = Some(b);
    }

    // Drive the phase to the recorded terminal. `abort` → Abandoned (legal
    // restart later); `finalize` → Complete. `phase_complete` only transitions
    // from Running, so a never-started Planned phase is started first (#1463).
    //
    // (#1507 MUST-FIX 1) `phase_start_for_reconcile`, NOT `phase_start` —
    // this call has to succeed even when `mission` is ALREADY terminal (a
    // `mission finalize` re-run against a mission that closed with a stray
    // Planned phase still on it, exactly the case the reconcile-steps
    // comment below anticipates). `phase_start`'s re-liven guard would
    // refuse that start and strand the phase Planned forever.
    let flip = match kind {
        MissionTerminal::Abort => crew::lifecycle::phase_abandon(&phase.id),
        MissionTerminal::Finalize => match phase.status {
            PhaseStatus::Planned => crew::lifecycle::phase_start_for_reconcile(&phase.id)
                .and_then(|_| crew::lifecycle::phase_complete(&phase.id)),
            _ => crew::lifecycle::phase_complete(&phase.id),
        },
    };
    match flip {
        Ok(_) => println!(
            "{}",
            style::success(&format!("✓ phase {} → {}", phase.id, kind.phase_status_label()))
        ),
        Err(e) => eprintln!(
            "{}",
            style::warn(&format!(
                "phase {} → {} failed: {e:#}: reconcile with `mission {}` / `mission status`.",
                phase.id,
                kind.phase_status_label(),
                kind.verb()
            ))
        ),
    }

    let Ok(run) = RunId::mission(mission_id) else { return };
    let terminal = MissionRunTerminalPayload { branch: branch.clone(), worktree: wt_display.clone() };
    emit_run_record(
        flow::Level::Info,
        &SessionId::phase(run, &phase.id),
        &phase.id,
        match kind {
            MissionTerminal::Finalize => darkmux_flow::Payload::MissionRunFinalize(terminal),
            MissionTerminal::Abort => darkmux_flow::Payload::MissionRunAbort(terminal),
        },
    );
}

/// Whole-mission terminal (#1463): tear down every NON-terminal phase's
/// worktree + branch, drive each to `kind`'s terminal status, then close the
/// mission (stamping `finalized_ts`). Shared engine behind `mission finalize` (the
/// success terminal — phases → Complete) and the default whole-mission `mission
/// abort` (the kill terminal — phases → Abandoned). Both clean up whatever
/// exists; only the recorded truth differs. Already-terminal phases are left
/// untouched (their recorded outcome — a prior Complete or Abandoned — stays
/// honest). Cues the debrief ceremony after finalize.
/// (#1660) The one-line terminal echo, as a PURE function so the rendered
/// string is testable.
///
/// It wasn't, and that is exactly how the bug shipped: #1627 changed the
/// stored terminal so a teardown stops reading as a success, three tests
/// pinned the new value ON DISK, and nothing read the line printed beside
/// it — so `mission abort` kept announcing `✓ … → Finalized` while writing
/// `Aborted`. One action, two stories.
///
/// It misleads more than a human reader: a frontier session parsing this
/// stdout sees a green check and the success terminal and concludes the
/// mission completed cleanly.
fn terminal_echo_line(m: &crew::types::Mission, terminal: crew::types::MissionStatus) -> String {
    let verb = match terminal {
        crew::types::MissionStatus::Aborted => "Aborted",
        _ => "Finalized",
    };
    let finalized = m.finalized_ts.unwrap_or(0);
    // A mission that never started has no meaningful duration.
    // `started_ts.unwrap_or(0)` rendered the epoch as elapsed time —
    // `duration=1785…s`, about 56 years. Say "n/a" rather than print a
    // number that cannot be true.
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

fn terminate_mission(mission_id: &str, kind: MissionTerminal, reasoning: Option<&str>) -> Result<i32> {
    use crew::loader::{load_missions, load_phases};
    use crew::types::PhaseStatus;

    fleet::validate_identifier("mission_id", mission_id)?;

    let missions = load_missions()?;
    let mission = missions
        .iter()
        .find(|m| m.id == mission_id)
        .ok_or_else(|| anyhow::anyhow!("mission `{mission_id}` not found"))?
        .clone();
    let phases = load_phases()?;
    let mut mine: Vec<crew::types::Phase> = phases
        .into_iter()
        .filter(|p| p.mission_id == mission_id)
        .collect();
    // Terminal in mission (phase_ids) order for a readable teardown log.
    mine.sort_by_key(|p| {
        mission
            .phase_ids
            .iter()
            .position(|id| id == &p.id)
            .unwrap_or(usize::MAX)
    });

    println!(
        "{}",
        style::header(&format!("▶ mission {}: {}", kind.verb(), mission_id))
    );

    // A pure-planning mission (no worktrees) can be finalized/aborted from a
    // non-git dir — the old `mission close` worked anywhere. Degrade the
    // worktree teardown gracefully when there's no repo (#1463): phases still
    // flip, the mission still closes.
    let root = repo_root().ok();
    let conv = root.as_deref().and_then(crate::conventions::load);

    let mut cleaned = 0usize;
    for phase in &mine {
        if matches!(phase.status, PhaseStatus::Complete | PhaseStatus::Abandoned) {
            continue; // already terminal — its recorded outcome stays honest
        }
        teardown_and_terminate_phase(root.as_deref(), &mission, phase, conv.as_ref(), kind);
        cleaned += 1;
    }
    if cleaned == 0 && !mine.is_empty() {
        println!("{}", style::dim("all phases already terminal: nothing to tear down"));
    }

    // Close the mission. Best-effort against an already-terminal mission (a
    // graph/review run may have auto-closed it) — surface, don't fail.
    //
    // (#1627) The terminal reflects WHICH verb ran. `abort` used to write
    // `Finalized` — the success terminal — so a torn-down mission and a
    // completed one were the same value on disk and the board could not tell
    // them apart. `kind` has always known the difference; it just wasn't
    // reaching the status.
    let terminal = match kind {
        MissionTerminal::Abort => crew::types::MissionStatus::Aborted,
        _ => crew::types::MissionStatus::Finalized,
    };
    match crew::lifecycle::mission_terminal_with_reasoning(mission_id, terminal, reasoning) {
        Ok(m) => {
            // (#1660) Echo the terminal that was actually WRITTEN. #1627 made
            // `abort` store `Aborted` precisely so a teardown and a success
            // are distinguishable — and this line kept printing "Finalized"
            // for both. The board then filed the same mission under ABORTED,
            // so one action told two stories.
            //
            // It misleads more than a human reader: a frontier session
            // parsing this stdout sees a green check and the success
            // terminal, and concludes the mission completed. `mission
            // status` is the durable truth; this is the immediate one, and
            // they have to agree.
            println!("{}", style::success(&terminal_echo_line(&m, terminal)));
        }
        Err(e) => eprintln!(
            "{}",
            style::warn(&format!("mission `{mission_id}` not closed: {e:#}"))
        ),
    }

    // (#2310 fix-loop C2 / C2-2) Whatever the close above did or refused to
    // do, reconcile the STEPS. Two paths reach here holding live steps the
    // phase/mission machinery structurally cannot touch: an ALREADY-terminal
    // mission (the close bails before its own #1504 reconcile ever runs),
    // and an already-Complete phase (`phase_abandon` refuses one, so the
    // reconcile it carries never reaches the steps under it). Both are what
    // `mission status`'s two step-level drift rules fire on — and both rules
    // suggest THIS command, so it has to actually be the remedy.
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

    // (#1000) A finalized mission is DONE — cue the debrief ceremony so its
    // transient signal (cautions + corrections) becomes durable lessons for
    // the next crew. An abort is a kill, not a success — no debrief cue.
    if kind == MissionTerminal::Finalize {
        nudge_mission_debrief(mission_id);
    }
    Ok(0)
}

/// `darkmux mission finalize` — the SUCCESS terminal (#1463). The frontier
/// orchestrator does the git/gh work by hand (commit/push/PR/merge — its native
/// job), then calls this to close out the darkmux-side state: every non-terminal
/// phase → Complete, worktrees + branches torn down, mission → Finalized. Absorbs
/// the darkmux-half of the retired `ship` verb; the clear opposite of `abort`.
pub fn finalize(mission_id: &str, reasoning: Option<&str>) -> Result<i32> {
    terminate_mission(mission_id, MissionTerminal::Finalize, reasoning)
}

/// `darkmux mission abort` — the KILL terminal (#1463). Default: the WHOLE
/// mission — every non-terminal phase torn down + Abandoned, mission Finalized
/// (ends a stuck mission in one command). Pass `--phase <id>` to scope the
/// teardown to a SINGLE gate-held coder-phase run instead, flipping just that
/// phase Abandoned and finalizing the mission only if that left every phase
/// terminal (#1426 ship-4 behavior, preserved for the narrow case).
pub fn abort(mission_id: &str, phase_id: Option<&str>) -> Result<i32> {
    use crew::loader::{load_missions, load_phases};

    fleet::validate_identifier("mission_id", mission_id)?;

    // Whole-mission abort (no `--phase`) — the #1463 default.
    let Some(phase_id) = phase_id else {
        return terminate_mission(mission_id, MissionTerminal::Abort, None);
    };

    // Narrow single-phase teardown (`--phase <id>`).
    fleet::validate_identifier("--phase", phase_id)?;
    let missions = load_missions()?;
    let mission = missions
        .iter()
        .find(|m| m.id == mission_id)
        .ok_or_else(|| anyhow::anyhow!("mission `{mission_id}` not found"))?;
    let phases = load_phases()?;
    // Explicit `--phase` resolves by id (any status — a Running phase, the
    // common abort case after a `run`, resolves).
    let phase = resolve_phase(&phases, &mission.phase_ids, mission_id, Some(phase_id))?;

    let root = repo_root()?;
    let conv = crate::conventions::load(&root);

    println!(
        "{}",
        style::header(&format!("▶ mission abort: {} · phase {}", mission_id, phase.id))
    );
    teardown_and_terminate_phase(Some(&root), mission, &phase, conv.as_ref(), MissionTerminal::Abort);

    // (#1426 ship-4 / #1433) Honest finalize: abandoning this phase may have
    // left every phase terminal — if so, close the mission with an honest
    // envelope instead of stranding it Active with all-terminal phases.
    finalize_mission_if_complete(mission_id);
    Ok(0)
}

/// Resolve the phase the narrow single-phase `mission abort --phase` targets.
/// An explicit `--phase` is looked up by id directly (no status filter — so a
/// Running phase, the common post-launch case, resolves); otherwise fall back
/// to `select_phase`'s ready-Planned auto-pick.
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

/// Commit subject for a shipped phase: the phase description's first line,
/// trimmed to a conventional ~72-char subject.
/// (#815) The coder's dispatch brief: the phase's compiled description
/// (the STRUCTURE) plus, when the mission carries it, the operator's
/// verbatim `source_input` (the WORDS) under a provenance-tagged
/// block. The 2026-06-12 dogfood showed the compiler compressing exact
/// strings + constraints out of the description — and since the description
/// IS the brief, the constraints never reached the coder. The tagged block
/// follows the model-facing prompt doctrine: AI-convention framing, with
/// the tag itself carrying the provenance a clean-context model needs.
// (#1284 Packet 4a) `pub(crate)` — `mission_launch.rs`'s coder-phase
// execution path builds its dispatch brief through the SAME function
// (called with empty lessons/corrections/cautions slices — a freshly
// launched instance has no prior-dispatch history to carry forward).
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
        ),
        _ => phase.description.clone(),
    };
    append_injected_blocks(base, lessons, prior_corrections, cautions)
}

/// (#994 / #1004) Append the three injected-context blocks — authored lessons
/// (FOLLOW), prior adjudication corrections (verify-then-apply), and detected
/// cautions (avoid-the-dead-end) — to `out`, each independent (any/all/none
/// appear). Extracted from [`coder_brief`] so the loop-lab A/B (#1004) can build
/// the SAME blocks, with the SAME wrapper framing, that a real dispatch injects
/// — one source of truth, so the bench measures the real thing.
fn append_injected_blocks(
    mut out: String,
    lessons: &[String],
    prior_corrections: &[String],
    cautions: &[String],
) -> String {
    // (#994) Operator-AUTHORED engagement lessons — the lessons store's read
    // side, the authored sibling of the auto-detected cautions below. FOLLOW
    // framing, not verify: these are the rules the team actually follows + the
    // why, authoritative unless clearly stale. Placed first after the task so
    // they're salient. Independent of the other blocks (any / all / none appear).
    if !lessons.is_empty() {
        let listed = lessons
            .iter()
            // Same XML-fence defense as the other blocks — a lesson body can
            // carry operator-written text; neutralize a literal closing tag.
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
        // (#849 half 1) Persist adjudication corrections into the brief — the
        // doom-loop fix: a correction the reviewer made once should never have to
        // be re-derived by the next dispatch. Injected as CONTEXT with provenance,
        // never a silent rule (operator sovereignty #44); the operator sees the
        // count logged at dispatch time and the block itself here.
        //
        // (#453) Framed as findings-to-verify, not directives. The wrong-diagnosis-
        // stuck failure mode (Beat 51) was a coder anchoring on a confident-but-wrong
        // verdict and looping to a watchdog timeout; "Honor them — do not re-make
        // these mistakes" was the anchoring framing. The reframe splits concrete
        // FACTS (safe to apply after a quick check) from DIAGNOSES (reproduce before
        // applying), so a wrong correction is re-checked against the live workspace
        // rather than entrenched. The #849 carry-forward is unchanged — corrections
        // are still injected, the count still logged; only the framing shifts.
        let corrections = prior_corrections
            .iter()
            // Defense-in-depth: a note must not break the XML fence around the
            // block. The adjudication channel is operator-only (no role/runtime
            // path emits `--source adjudication`), so this is a self-inflicted-only
            // vector — but neutralizing a literal closing tag is cheap.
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

    // (#994 retrieve+inject) The auto-derived sibling of the corrections block:
    // loop pathologies darkmux's detectors flagged in earlier dispatches of this
    // mission (cycles, reasoning loops, tool-failure cascades), keyed where known
    // to the file they happened in (the #994 capture slice). Framed as findings-
    // to-verify (#453), not directives — a caution from an earlier context may be
    // irrelevant now; the value is "don't walk back into a known dead end," never
    // a required action. Independent of the corrections block (either, both, or
    // neither may be present).
    if !cautions.is_empty() {
        let listed = cautions
            .iter()
            // Same XML-fence defense-in-depth as the corrections block — `detail`
            // is container-written (a tool name flows into the cycle detail), so
            // neutralize a literal closing tag.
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

/// (#1546) Load a mission record by id — the same read
/// `mission_launch.rs::load_mission_for_brief` does, kept as this module's
/// OWN small copy rather than reaching back into the launcher: composition
/// now lives here, and `mission_launch.rs` keeps its own copy for its own
/// unrelated uses (e.g. `lazy_start_phase_for_step`'s status check).
fn load_mission_record(mission_id: &str) -> Result<crew::types::Mission> {
    let text = std::fs::read_to_string(crew::lifecycle::mission_path(mission_id))
        .with_context(|| format!("reading mission.json for `{mission_id}`"))?;
    serde_json::from_str(&text).context("parsing mission.json")
}

/// (#1546) Load a phase record by (mission id, phase id) — see
/// [`load_mission_record`]'s doc.
fn load_phase_record(mission_id: &str, phase_id: &str) -> Result<crew::types::Phase> {
    let text = std::fs::read_to_string(crew::lifecycle::phase_path(mission_id, phase_id))
        .with_context(|| format!("reading phase JSON for `{phase_id}`"))?;
    serde_json::from_str(&text).context("parsing phase JSON")
}

/// (#1426 ship-4) Build the coder brief for `phase` WITH the injected context
/// the retired `mission run` gathered before every coder dispatch: prior
/// adjudication corrections (#849), detector cautions (#994), and engagement
/// lessons, ranked and budgeted against the dispatch model's context window
/// (#1011). Prints the SAME operator-facing provenance lines `mission run`
/// printed — what's carried into the brief, and why — then returns the
/// assembled brief.
///
/// (#1546) This function IS the composition — the graph's ONE call site is
/// `MissionCoderStepKind::run_streaming`, which calls it with the coder
/// step's SPEC (`mission_id`/`phase_id`/`wt_path`, already on
/// `CoderPhaseContext`, plus `budget`, the one value genuinely knowable at
/// build time — see that struct's own doc). Everything this function itself
/// needs beyond the spec — the mission/phase records, the flow-record walk
/// for corrections + cautions, the lessons-store read — is loaded HERE, at
/// call time, mirroring #1545's `ReviewBundleStepKind::run_streaming`
/// reconstructing a `FileSource` from a build-time-stamped spec rather than
/// receiving pre-resolved bundles. Before #1546 this function took pre-loaded
/// `&Mission`/`&Phase` and resolved its OWN budget by calling
/// `resolve_context_window_internal` — both moved out (the mission/phase
/// load became this function's own job instead of the caller's; the budget
/// resolution moved the OTHER way, to `register_coder_phase_kinds`, since
/// it's pure config data with no dependency on anything this function's own
/// disk walk produces) so the caller stamps only genuinely build-time-known
/// data, never the composed payload itself.
pub(crate) fn coder_brief_with_injected_context(
    mission_id: &str,
    phase_id: &str,
    wt_path: &Path,
    budget: usize,
) -> Result<String> {
    let mission = load_mission_record(mission_id)?;
    let phase = load_phase_record(mission_id, phase_id)?;

    // The mission's phases' coder runs, so the collectors scope to THIS
    // mission's sessions (an exact phase match, never a prefix that would
    // bleed a sibling mission whose id is a hyphen-extension).
    let mission_sessions = crew::corrections::PhaseSessions::new(mission_id, mission.phase_ids.iter().cloned());
    // (#1002) Files this dispatch is about to work on (from the phase
    // description) — used to rank file-in-play cautions + lessons above
    // engagement-level ones, and to staleness-check cautions against the
    // worktree's current content.
    let intent = intent_files(&phase.description);

    // (#994) The three injected-context sources, each fully ranked but UNCAPPED
    // here — the proportional budget (#1011) decides how much of each lands.
    // Authority order: corrections > lessons > cautions.
    let corrections = mission_adjudication_notes(&mission_sessions);
    let cautions = mission_cautions(&mission_sessions, &intent, wt_path);
    let authored = engagement_lessons(&intent);

    // (#1011) Distribute the caller-resolved budget — a fraction of the
    // dispatch model's context window (see this function's own doc for why
    // that resolution now happens at the caller, before the graph runs, not
    // here) — across the blocks with per-authority floors.
    let (prior_corrections, detected_cautions, lessons) =
        allocate_injected_context(corrections, cautions, authored, budget);

    // Surface what's injected — provenance, not a silent rule (#44). Counts
    // reflect the post-budget selection.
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

/// (#1004) Build the engagement-context blocks the loop-lab A/B injects — the
/// SAME `<lessons>` / `<prior-adjudication-corrections>` / `<detected-cautions>`
/// blocks a real coder dispatch gets, run through the SAME #1011 budget, so the
/// bench measures the real thing. With a `mission_id`, corrections + cautions
/// scope to that mission's sessions; without one, only the repo's authored
/// lessons inject. `workspace_root` is the tree the staleness check reads.
/// Returns the blocks alone (no task), empty when nothing applies. `profile` +
/// `profiles_file` size the #1011 budget against the SAME profile window the
/// dispatch will use (so the A/B truncates context the way the shipped config
/// would), matching the lab's `--profile` / `--profiles-file`.
pub(crate) fn injected_context_for_lab(
    mission_id: Option<&str>,
    workspace_root: &Path,
    role: Option<&str>,
    profile: Option<&str>,
    profiles_file: Option<&str>,
) -> String {
    use crew::loader::load_phases;
    // No phase at lab time → no files-in-play; lessons/cautions still inject at
    // engagement scope.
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
    // append_injected_blocks prefixes each block with "\n\n"; drop the leading
    // blank lines so the result is a clean prepend for the lab prompt.
    append_injected_blocks(String::new(), &l, &c, &ca)
        .trim_start()
        .to_string()
}

/// The window the lab A/B brief is budgeted against. (#2902 re-review C4)
/// With the workload's dispatch `role` (the caller asks the provider), it
/// is the SELECTED model's window, the one that reads the brief; with none,
/// the profile default's. (#1282) `Err` = the named/default profile is
/// quarantined; the lab dispatch itself hard-fails with this same error, so
/// here it degrades loudly to the no-window budget default.
pub(crate) fn lab_context_window(role: Option<&str>, profile: Option<&str>, profiles_file: Option<&str>) -> Option<u32> {
    crew::dispatch_internal::resolve_context_window_internal(role, profile, profiles_file).unwrap_or_else(|e| {
        eprintln!("{e:#}");
        None
    })
}

/// (#849 half 1) The adjudication corrections recorded across this mission's
/// dispatches, for injection into the next coder brief. Scans the flow trail
/// for `action=note` + `source=adjudication` whose `session_id` is one of the
/// mission's phases' coder runs (`crew::corrections::PhaseSessions`). An exact
/// phase match, NOT a prefix — a prefix bleeds a sibling mission whose id is a
/// hyphen-extension (`auth` would swallow `auth-v2`'s notes). Mission-scoped,
/// not phase-scoped, by design — a correction like "don't rename that field"
/// applies mission-wide. Best-effort: any IO/parse problem reads as "no
/// corrections" (the loop just doesn't get the carry-forward, never errors).
/// Bounded: the most-recent `ADJUDICATION_LOOKBACK_DAYS` day-files. Returned
/// **newest-first** and NOT count-capped (#1011) — corrections are the highest-
/// authority block, so the proportional budget keeps the freshest from the front.
///
/// (#1426) The SCAN itself now lives in `crew::corrections` — the single
/// definition of "what a correction is", shared with `darkmux memory correction
/// list` so the verb can never show the operator a different set than the one
/// this brief injects. The dedup + newest-first ordering below stay HERE: they
/// are this path's budget policy (#1011), not part of what a correction is.
fn mission_adjudication_notes(mission_sessions: &crew::corrections::PhaseSessions) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    for c in crew::corrections::scan(
        crew::corrections::ADJUDICATION_LOOKBACK_DAYS,
        crew::corrections::Scope::Phases(mission_sessions),
    ) {
        // Skip exact duplicates (a correction re-recorded verbatim shouldn't
        // repeat in the brief). The reader already drops empties.
        if !notes.iter().any(|n| n == &c.text) {
            notes.push(c.text);
        }
    }
    // Newest-first so the budget's front-take keeps the freshest corrections
    // (notes were collected oldest→newest across the day-files). Dedup keeps the
    // FIRST occurrence, so "newest" here means newest-first-seen — a re-stated
    // correction keeps its original position, not the restatement's.
    notes.reverse();
    notes
}

/// (#1002, ported from `runtime/src/loop_runner.rs` #471 per the no-cross-
/// workspace-dep convention) Lexically clean a path — drop `.` components, fold
/// `..` against the preceding normal component, drop trailing separators —
/// without touching the filesystem. Applied to BOTH the stored caution/lesson
/// `file` keys AND the dispatch-intent files at match time, so `./src/x`,
/// `src/x/`, and `src/../src/x` all compare equal.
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

/// (#1002) The files a dispatch is about to work on, derived from the phase
/// description — the source knowable at brief-assembly time (a git diff is empty
/// here; precise files-in-play is the deferred #219-fed Half B). Conservative
/// tokenizer (no `regex` dep): a token is a candidate path when, after stripping
/// surrounding punctuation/backticks, it is made only of path-safe characters
/// AND either contains a `/` or ends in a known code extension — so `src/foo.rs`
/// and `Cargo.toml` match but prose like `e.g.` or `American.` does not. Returns
/// the NORMALIZED set for direct comparison against normalized stored keys.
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

/// (#1002) BLAKE3 hex of `file` under `workspace_root` right now, for the
/// staleness check against a caution's firing-time `code_hash` (#1001). Same
/// algorithm + raw-bytes framing as the runtime captured with, so an unchanged
/// file matches. Best-effort: a missing/unreadable file → `None` (treated as
/// "unknown freshness", never stale — we don't bury what we can't verify).
///
/// (#2869) The workspace is model-writable, so the read is no-follow and
/// regular-file-only (`contained_file`): a symlink or FIFO a model left at
/// `file` reads as "unknown freshness", never hashes a host file or hangs.
fn current_file_blake3(workspace_root: &Path, file: &str) -> Option<String> {
    let bytes = darkmux_crew::contained_file::read_contained(
        workspace_root,
        Path::new(file),
        darkmux_crew::contained_file::DEFAULT_MAX_BYTES,
    )
    .ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

/// (#1011) Char budget for the coder brief's injected-context blocks — a
/// fraction (operator-tunable, default 15%) of the dispatch model's context
/// window, in chars (≈ tokens × 4, so no tokenizer dependency). A fraction
/// auto-scales across profiles from one value: a large-window profile gets
/// proportionally more room than a small one, so the cap neither wastes a
/// `deep` profile's headroom nor over-feeds a `fast` one. Falls back to a
/// default window when the profile can't resolve, and floors at a minimum so a
/// pathologically small window still leaves the per-category floors meaningful.
// (#1546) `pub(crate)` — `mission_launch.rs`'s `register_coder_phase_kinds`
// calls this directly to resolve the injected-context budget at BUILD time
// (the one coder-step-specific value genuinely knowable before the graph
// runs — see that function's own doc), stamping the result onto the coder
// step's `Step.config` rather than letting `coder_brief_with_injected_context`
// resolve it itself at run time.
pub(crate) fn injected_budget_chars(n_ctx: Option<u32>) -> usize {
    budget_chars_for(n_ctx, darkmux_types::config_access::injected_context_fraction())
}

/// Pure budget math (split out from [`injected_budget_chars`] so it's testable
/// without touching the config/env tier).
fn budget_chars_for(n_ctx: Option<u32>, frac: f64) -> usize {
    const DEFAULT_N_CTX: u32 = 32_768; // only when the profile can't resolve
    const CHARS_PER_TOKEN: usize = 4;
    const MIN_BUDGET_CHARS: usize = 2_000;
    let window = n_ctx.unwrap_or(DEFAULT_N_CTX) as f64;
    ((window * frac) as usize * CHARS_PER_TOKEN).max(MIN_BUDGET_CHARS)
}

/// (#1011, #994 decision #5) Distribute `budget` chars across the three
/// already-ranked injected-context blocks — replacing the old per-block hard
/// counts (the real constraint is the small model's window, not a flat number).
/// Three rules, each closing one failure mode. (1) Per-category floor: a
/// non-empty category is guaranteed a minimum slice before anything else fills,
/// so none starves (the doom-loop's named failure is a correction evaporating);
/// an empty category's floor returns to the pool. (2) Priority-ordered
/// remainder: leftover fills by authority (corrections, then lessons, then
/// cautions) — bulk to the highest authority, but only after every floor is
/// honored. (3) Cautions cap: the cheap, high-volume auto-source gets a ceiling
/// so a flood of firings can't dominate even the remainder.
/// Each list is returned truncated in rank order to its allowance. The
/// fractions are empirical starting points (tuned from real dispatches via the
/// loop lab #1004) — the mechanism is what ships; the exact numbers will move.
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

    // A block's char cost = its bullets joined by newlines.
    let demand = |v: &[String]| -> usize {
        if v.is_empty() {
            0
        } else {
            v.iter().map(String::len).sum::<usize>() + v.len() - 1
        }
    };
    let frac = |f: f64| ((budget as f64) * f) as usize;
    let (dc, dl, dca) = (demand(&corrections), demand(&lessons), demand(&cautions));

    // Floor only for a non-empty category (an empty one's slice returns to the
    // pool), and never reserve more than the category can actually use.
    let fc = if dc == 0 { 0 } else { dc.min(frac(FLOOR_CORR)) };
    let fl = if dl == 0 { 0 } else { dl.min(frac(FLOOR_LESS)) };
    let fca = if dca == 0 { 0 } else { dca.min(frac(FLOOR_CAUT)) };

    // Remainder by authority: corrections, then lessons, then cautions (capped).
    let mut pool = budget.saturating_sub(fc + fl + fca);
    let ec = (dc - fc).min(pool);
    pool -= ec;
    let el = (dl - fl).min(pool);
    pool -= el;
    let caut_ceiling = frac(CAP_CAUT).saturating_sub(fca);
    let eca = (dca - fca).min(pool).min(caut_ceiling);

    // Take bullets in rank order while they fit the allowance (stop at the first
    // that doesn't — preserve rank, don't skip ahead to a smaller later one).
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

/// (#994 retrieve+inject) The loop pathologies darkmux's detectors flagged
/// across this mission's earlier dispatches, for injection into the next coder
/// brief — the doom-loop fix's AUTO-DERIVED half (sibling to the operator-
/// authored corrections from [`mission_adjudication_notes`]). A *caution* is a
/// detector telemetry flow record (`category=telemetry`, `source=detector`,
/// emitted by `crew::dispatch_internal`'s detector tailer): a repeated-tool-
/// call cycle, a reasoning loop, a tool-failure cascade. Each carries a human-
/// readable `detail` and, when the firing targeted a file (#994 capture slice),
/// a `payload.area.files[0]` the bullet names as the "where".
///
/// Reads the flow stream DIRECTLY — always fresh, no dependency on the SQLite
/// index's derive-on-rebuild freshness (the index serves the query/recall +
/// status surface; this hot per-dispatch path mirrors the corrections
/// collector). Scoped to the mission's phases' coder runs (an exact phase
/// match, not a prefix — same sibling-bleed guard as #849), deduped,
/// over the most-recent `CAUTION_LOOKBACK_DAYS` day-files. Fully ranked but NOT
/// count-capped (#1011 — the proportional budget governs how many land).
/// (#1002) Ranked **file-in-play first** (a caution about a file this
/// dispatch will touch — per `intent` — outranks an engagement-level one), then
/// **fresh over stale** (a caution whose firing-time `code_hash` (#1001) no
/// longer matches the file's current content under `workspace_root` is
/// de-prioritized — the pathology may not survive the change), then
/// **severity** (a high-severity older cycle outranks a low-severity recent
/// stall — deliberate divergence from the recency-only corrections sibling),
/// then **recency**. Best-effort: any IO/parse problem reads as "no cautions"
/// (the loop just doesn't get the carry-forward, never errors).
///
/// (#994 QA / #1002) The `category=telemetry` + `source=detector` predicate
/// below is the Value-based twin of the typed `is_detector_caution` in
/// `darkmux_crew::index` — they classify the same records from different
/// representations. Keep them in sync: a change to `source`/`category` semantics
/// must update BOTH.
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

    // (match, fresh, severity_rank, ts, bullet) — sorted file-in-play-first,
    // then fresh-over-stale, then severity, then recency below; deduped (a
    // pathology that recurred verbatim shouldn't repeat) and capped.
    let mut found: Vec<(u8, u8, u8, String, String)> = Vec::new();
    for day in &recent {
        for r in flow::reader::day_file_records(day) {
            // A caution = a detector telemetry record scoped to this mission.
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
            // (#2887 F5) `repetition` (the degeneracy gate + reasoning
            // checkpoint) is darkmux-internal vocabulary an operator reads
            // on the run page, not a finding about the CODE the next
            // dispatch should be cautioned about — unlike `cycle`/
            // `tool-failure`/`reasoning-loop`, it says nothing about a file
            // or a pattern in the diff. Forwarding it here would add up to
            // one bullet per flagged turn (observation + abort + checkpoint,
            // before the #2887 F4 turn-grouping this brief-inject path does
            // not do) to every future dispatch's brief on a mission that
            // merely ran under a gate that fired — noise, not a caution.
            // (#2799) `compaction_skipped` is the same class: the runtime's
            // own housekeeping (a compaction its guards refused), nothing
            // about the code.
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
            // (#1002) File-in-play boost: a caution about a file this dispatch
            // will touch (normalized-path match against `intent`) outranks an
            // engagement-level one.
            let norm = file.map(normalize_path_lexical);
            let is_match = norm.as_deref().is_some_and(|f| intent.contains(f)) as u8;
            // (#1002 + #1001) Freshness: stale only when the firing-time hash is
            // present AND the file is readable now AND the content differs.
            // "Unknown freshness" (no hash / unreadable) stays fresh — never
            // bury what we can't verify (exact-string compare, see #1002 note).
            let fresh = match (code_hash, norm.as_deref()) {
                (Some(h), Some(f)) => match current_file_blake3(workspace_root, f) {
                    Some(cur) => (cur == h) as u8,
                    None => 1,
                },
                _ => 1,
            };
            // `warn` outranks `info`; any other value (incl. a future severity
            // above `warn`) floors to 0 — today only `warn`/`info` are emitted,
            // so revisit this line if a higher severity is ever introduced.
            let rank = if severity == "warn" { 1u8 } else { 0u8 };
            found.push((is_match, fresh, rank, ts, bullet));
        }
    }
    // File-in-play first, then fresh-over-stale, then severity, then most recent
    // (ts is RFC3339 — lexicographic == chronological).
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
    });
    // (#1011) Deduped + fully ranked, but NOT count-capped here — the
    // proportional budget (`allocate_injected_context`) governs how many land,
    // so a large-window dispatch can carry more than the old flat 10.
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for (_, _, _, _, bullet) in found {
        if seen.insert(bullet.clone()) {
            out.push(bullet);
        }
    }
    out
}

/// (#994) The operator-authored lessons for this engagement, for the coder
/// brief — the lessons store's READ side (the authored sibling of the
/// auto-derived [`mission_cautions`]). Reads BOTH lessons tiers directly from
/// their SQLite stores (always fresh — the db IS the source, no rebuild): the
/// repo's `<repo>/.darkmux/lessons.db` + the user-global `~/.darkmux/lessons.db`.
/// A dispatch in repo X sees only X's lessons + global; repo Y's never.
///
/// The store is detection-driven (the distiller turns recurring detections into
/// durable lessons), so reads must tolerate concurrent writes — SQLite +
/// best-effort does: a missing/locked/unreadable store reads as "no
/// lessons" and never errors the dispatch (mirrors the cautions +
/// corrections collectors). Fully ranked (file-in-play first), NOT count-capped
/// — the proportional budget (#1011) governs how many land; formatted as bullets
/// (the "why" rides in the body).
fn engagement_lessons(intent: &std::collections::HashSet<String>) -> Vec<String> {
    use crew::lessons;
    let repo_path = lessons::repo_db_path();
    let global_path = lessons::global_db_path();
    let mut entries = lessons::load_entries_best_effort(&repo_path);
    // `$DARKMUX_HOME` collapses both tiers to one path — don't inject twice.
    if global_path != repo_path {
        entries.extend(lessons::load_entries_best_effort(&global_path));
    }
    // (#1002) File-in-play boost: a lesson scoped to a file this dispatch will
    // touch (normalized-path match against `intent`) sorts ahead of
    // engagement-level ones, so the budget keeps the most relevant. Stable sort
    // preserves the store's updated_ts-DESC order within each group. Lessons
    // carry no firing-time hash, so there's no staleness dimension here.
    entries.sort_by_key(|e| {
        let in_play = e
            .file
            .as_deref()
            .map(normalize_path_lexical)
            .is_some_and(|f| intent.contains(&f));
        // `false` < `true`, so negate to put matches first under ascending sort.
        !in_play
    });
    // (#1011) Fully ranked, NOT count-capped — the proportional budget governs
    // how many land.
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

/// (#2406) The word the debrief prints for one phase, given what DISK says
/// and what the mission's `envelope.json` recorded for it.
///
/// `crew::types::PhaseStatus` has no `Degraded` and is not gaining one: a
/// degraded phase IS terminal-and-produced-output, so `Degraded`
/// deliberately drives `lifecycle::phase_complete` and persists as
/// `Complete`. The distinction survives only in the envelope, so the
/// debrief — the surface whose whole job is saying how each phase ended —
/// has to read it from there or it reports a mixed phase as plainly
/// `complete`.
///
/// The overlay is deliberately one-way and narrow: an envelope `Degraded`
/// refines a persisted `Complete` and NOTHING ELSE. That is the same
/// monotone-authority shape the graph lens applies
/// (`mission_graph.rs::phase_display_status`), and it keeps a stale or
/// hand-edited envelope from contradicting a persisted terminal.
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
    /// The word this phase reads: `aborted` for an abandoned phase an
    /// operator's stop ended, otherwise its status word.
    fn word(&self) -> &'static str {
        match (self.status, self.abandoned_reason) {
            (DebriefPhaseStatus::Abandoned, Some(darkmux_serve::AbandonReason::Aborted)) => "aborted",
            (status, _) => status.word(),
        }
    }
}

/// The debrief's description line: the mission description's first line,
/// escaped (`escape_text`), or nothing when it is blank. A description can
/// come from a ticket or a routed request, not only the operator.
fn debrief_description_line(description: &str) -> Option<String> {
    let desc = description.lines().next().unwrap_or("").trim();
    (!desc.is_empty()).then(|| format!("  {}", darkmux_types::user_files::escape_text(desc)))
}

/// Print a bullet list, or a dim "(none)" when empty — the debrief's
/// section renderer. The collected strings are already bullet-formatted
/// (`- …`) by the caution / correction collectors.
fn print_bullets_or_none(items: &[String]) {
    if items.is_empty() {
        println!("  {}", style::dim("(none)"));
        return;
    }
    for line in bullet_lines(items) {
        println!("{line}");
    }
}

/// The lines [`print_bullets_or_none`] prints for `items`. A correction is
/// the reviewer's own words, so each line is escaped (`escape_text`): an
/// escape sequence in it is shown, never acted on.
fn bullet_lines(items: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for it in items {
        for (i, line) in it.lines().enumerate() {
            // First line carries the collector's own `- ` bullet; indent it
            // two spaces. Continuation lines indent under the bullet.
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

/// (#1000) Gather the debrief raw material for `mission_id`: the loop
/// pathologies darkmux's detectors flagged across the mission's runs (cautions),
/// the corrections the reviewer recorded (#849), and the mission's phases + how
/// each ended. READ-ONLY.
///
/// The flow stream IS the mission's durable history (the #557 single-stream
/// doctrine); this reads it scoped to the mission's phases' coder runs (the
/// same `PhaseSessions` scope as the run path, so a sibling mission whose id
/// is a hyphen-extension never bleeds in). It does NOT assume a
/// coding mission — no git diffs are reconstructed here: for a coding mission
/// the `darkmux-mission-debrief` skill pulls the actual patch with `git show`,
/// and a non-coding mission simply has no coding activity.
fn gather_debrief(mission_id: &str) -> Result<DebriefReport> {
    use crew::loader::{load_missions, load_phases};
    // (#1011) How many cautions/corrections the retrospective summary shows
    // (the collectors are uncapped now; the dispatch path budgets, the debrief
    // just truncates for readability).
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

    // (#2421) Best-effort, same discipline as everything else in this
    // gatherer — a missing/unreadable envelope degrades to `None`
    // (rendered as "not available"), never a debrief-wide failure.
    //
    // (#2406) Read ONCE and kept, rather than loaded again below: the same
    // envelope carries the per-phase outcomes, which is the only place a
    // `Degraded` phase is distinguishable from a clean one (disk says
    // `Complete` for both — see `phase_label_with_outcome`).
    let envelope = crew::lifecycle::load_envelope(mission_id).ok().flatten();
    let phase_outcomes: std::collections::BTreeMap<&str, &crew::envelope::PhaseOutcome> = envelope
        .as_ref()
        .map(|env| env.phases.iter().map(|p| (p.phase_id.as_str(), p)).collect())
        .unwrap_or_default();
    let records_emitted = envelope.as_ref().and_then(|env| env.records_emitted.clone());

    // The mission's phases' coder runs, so the collectors scope to THIS
    // mission's sessions (no sibling bleed).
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
        // (#1002) A debrief is retrospective — no active dispatch, so no
        // files-in-play (empty `intent`); the operator's cwd is the natural
        // "current content" root for the staleness check (a caution whose file
        // has since changed sorts down, which reads fine in a summary too).
        // (#1011) The collectors are no longer self-capped (the dispatch path's
        // budget governs there); a debrief is a readable summary, so cap the
        // display here at the most-relevant `DEBRIEF_DISPLAY` of each.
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

/// (#2421) How many `by_action` rows the human-readable debrief prints —
/// same "readable summary, not a raw dump" rationale `DEBRIEF_DISPLAY`
/// already applies to cautions/corrections above.
const RECORDS_EMITTED_TOP_ACTIONS: usize = 8;

/// (#1000) `darkmux mission debrief <id>` — surface a completed mission's
/// debrief material (cautions + corrections + phases) for the post-mission
/// review ceremony. `--json` feeds the `darkmux-mission-debrief` skill, which
/// distills durable `lessons` (with the why) for the next crew. The ceremony
/// that turns transient signal into durable lessons — NASA Lessons Learned,
/// applied locally.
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
            // (#2406) The mix, named. `[degraded]` alone is the same word
            // for "11 of 12 shipped" and "1 of 12 shipped"; the envelope
            // already recorded which, and nothing read it back until now.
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

/// (#2421) Human-readable rendering of a mission's `records_emitted` block —
/// top actions by count, totals, dispatch/wall seconds, host-sample
/// coverage. `None` (no envelope yet, or one that predates schema 1.3)
/// prints an honest "not available" line, distinct from an actual MISS
/// (which `finalize` already records as an all-zero block plus a named
/// envelope warning — that case still renders real numbers here, all zero).
fn print_records_emitted(records_emitted: &Option<crew::records_emitted::RecordsEmitted>) {
    for line in format_records_emitted_lines(records_emitted) {
        println!("  {line}");
    }
}

/// Pure formatter behind [`print_records_emitted`] — kept separate so the
/// actual rendered content (top actions, totals, dispatch/wall seconds) is
/// unit-testable without capturing stdout. Each returned line is printed
/// with a 2-space indent by the caller; nothing here calls `style::` (the
/// caller applies `style::dim` where it wants color) so plain-text
/// assertions in tests aren't fighting ANSI escapes.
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

/// (#1000) Soft nudge printed when a mission is closed — the natural reflection
/// point. Prompts the debrief ceremony so the mission's transient signal
/// (cautions + corrections, which evaporate once the work moves on) becomes
/// durable `lessons` for the next crew. Emits a `Stage::Debrief` flow record
/// marking the prompt in the mission's history. Prints, never blocks (a nudge,
/// not a gate — operator sovereignty #44). The within-mission learning already
/// happened live (corrections + cautions carried phase→phase at run time);
/// this is the cross-MISSION lesson-banking step.
pub fn nudge_mission_debrief(mission_id: &str) {
    // Under the mission's own run session, so the debrief prompt lands in
    // the SAME viewer session bucket as the close record just emitted.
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

/// (#799) A bash verifier command the runtime classified as FAILED TO RUN —
/// the binary was missing (exit 127), not executable (exit 126), or its
/// toolchain failed to load — so it never actually verified anything. A
/// non-empty list means a coder SIGNOFF claiming "tests pass" may rest on a
/// command that never ran. SOFT signal end to end: surfaced for the
/// adjudicator, never an auto-fail (operator sovereignty #44).
///
/// (#1230 Packet 4 DRY pass) `FailedExec`/`parse_failed_verifiers`
/// moved to `crew::step_kinds::builtins` so ANY `dispatch.internal`-shaped
/// step can opt into this parse (`config.parse_verifiers: true`), not just
/// `mission.coder` — re-exported here under their original names via `use`
/// so every call site below is unchanged.
use crew::step_kinds::parse_failed_verifiers;
use darkmux_trajectory::FailedExec;

/// (#799) Prominent gate banner naming the verifier commands that FAILED TO
/// RUN. No-op on an honest run (empty list). Soft — it informs the frontier
/// orchestrator at the coder-phase gate; it blocks nothing (operator
/// sovereignty #44), and with `mission ship` retired (#1463) there is no longer
/// any automated hold behind it — this banner is the only surviving surface of
/// the #799 backstop. The list is what lets the operator cross-check the
/// coder's SIGNOFF: a "tests pass" claim sitting next to "the test command
/// never ran" is the contradiction this exists to surface.
// (#1284 Packet 4a) `pub(crate)` — `mission_launch.rs`'s coder-phase gate
// prints the SAME banner at the same decision point.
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

/// (#1463) Force-delete the phase's branch when it is `confirmed` (recorded
/// at launch, or what the main repository says the worktree had checked
/// out); otherwise delete nothing. `b` is the name reported either way.
fn delete_phase_branch(root: &Path, wt_path: &Path, wt_exists: bool, confirmed: Option<&str>, b: &str) {
    // Only force-delete a branch we KNOW is the phase's. A DERIVED
    // conventions name could be an unrelated branch that merely matches the
    // template, so it is left untouched.
    if should_force_delete_branch(confirmed.is_some()) {
        match HostGit::trusted(root).output(&["branch", "-D", b]) {
            Ok(o) if o.status.success() => {
                println!("{}", style::success(&format!("✓ deleted branch {b}")));
            }
            _ => println!("{}", style::dim(&format!("branch {b} not deleted: likely already gone"))),
        }
    } else if wt_exists {
        eprintln!(
            "{}",
            style::warn(&format!(
                "no branch deleted: darkmux did not record the branch of worktree {} and \
                 its repository does not name one. Find it with `git -C {} worktree list`, \
                 then `git -C {} branch -D <branch>` once you know it is the phase's.",
                wt_path.display(),
                root.display(),
                root.display()
            ))
        );
    } else {
        println!("{}", style::dim(&format!("branch {b} not deleted: never had a worktree (derived name), left untouched")));
    }
}

/// (#1463) Whether a whole-mission teardown may force-delete a phase's branch.
/// YES only when the name is confirmed: the one darkmux recorded when it
/// created the worktree (#3457), or the one the main repository's record of
/// the worktree has checked out ([`checked_out_branch`]). A name derived from
/// conventions is never enough, even when the worktree still exists: it may
/// be an unrelated branch that merely matches the template. Pure, for testing.
fn should_force_delete_branch(confirmed_branch_present: bool) -> bool {
    confirmed_branch_present
}

/// The branch the linked worktree whose git dir is `admin` has checked out,
/// read from the main repository's record of it (`<admin>/HEAD`), never from
/// the worktree's own `.git`, which a run may have replaced. `None` for a
/// detached HEAD, a name git would take as an option, or a branch `root` does
/// not hold: nothing an unrecorded teardown may force-delete.
fn checked_out_branch(root: &Path, admin: &Path) -> Option<String> {
    let head = std::fs::read_to_string(admin.join("HEAD")).ok()?;
    let name = head.trim_end_matches(['\n', '\r']).strip_prefix("ref: refs/heads/")?;
    if name.is_empty() || name.starts_with('-') {
        return None;
    }
    let full = format!("refs/heads/{name}");
    let real = HostGit::trusted(root).output(&["rev-parse", "--verify", "--quiet", &full]).ok()?.status.success();
    real.then(|| name.to_string())
}

/// (#1463) True when a worktree holds work the operator has not saved yet:
/// uncommitted changes in the working tree, OR commits reachable from HEAD that
/// no remote-tracking ref contains (never pushed). The SUCCESS-path teardown
/// (`mission finalize`) uses this to spare an unsaved worktree from destruction
/// — the frontier orchestrator commits + pushes by hand before finalize, and a
/// finalize that raced ahead of that push would otherwise lose the work.
/// Best-effort: any git error falls through to `false` (proceed with teardown),
/// since the reliable signal (`status --porcelain`) rarely fails on a live
/// worktree; the guard errs toward acting only on a POSITIVE unsaved reading.
///
/// (#3457) `worktree` is [`worktree_host_git`]'s: the git dir the main repo
/// holds, never the worktree's own `.git`. Uncommitted work inside a
/// SUBMODULE of the worktree is not counted (`host_git::HARDENING_CONFIG`'s
/// `diff.ignoreSubmodules=dirty`: checking it would run a child git in a
/// directory the run wrote); a submodule whose recorded commit moved is.
fn worktree_has_unsaved_work(worktree: &HostGit) -> bool {
    let git = |args: &[&str]| worktree.stdout(args);
    // Uncommitted changes (staged, unstaged, or untracked).
    if let Some(out) = git(&["status", "--porcelain"]) {
        if !out.is_empty() {
            return true;
        }
    }
    // Any commit reachable from HEAD but on NO remote-tracking branch = never
    // pushed. Empty output = everything HEAD points at is already on a remote.
    if let Some(out) = git(&["rev-list", "--max-count=1", "HEAD", "--not", "--remotes"]) {
        if !out.is_empty() {
            return true;
        }
    }
    false
}

/// The coder's tokens: the dispatch's own fold of its trajectory, the one
/// reading every other surface quotes. Never re-read from the out-dir, which
/// the model can write to.
fn coder_tokens(result: &crew::dispatch::DispatchResult) -> darkmux_trajectory::TokenSum {
    result.trajectory.as_ref().map(|fold| fold.tokens).unwrap_or_default()
}

/// One-line tokens-off-meter readout. Tokens only — the operator multiplies
/// by their own per-token rate (no currency in product, by design).
fn print_token_line(t: &darkmux_trajectory::TokenSum) {
    println!(
        "  {} {} {}",
        style::dim("tokens off-meter:"),
        style::accent(&format!("{}", t.total)),
        style::dim(&format!("({} prompt + {} completion)", t.prompt, t.completion))
    );
}

/// Render the QA verdict + findings with severity coloring.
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

/// The QA summary's file count. `None` is a count git could not take
/// (#3703), said as such: never printed as 0.
fn files_changed_text(files_changed: Option<usize>) -> String {
    match files_changed {
        Some(n) => format!("{n} files changed"),
        None => "files changed: not measured".to_string(),
    }
}

/// One finding of the QA review: its severity marker and the reviewer
/// model's own text, escaped (`escape_text`) so an escape sequence in it is
/// shown and never acted on.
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
