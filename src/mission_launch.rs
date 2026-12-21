//! `darkmux mission launch <config-id>` — mints a mission INSTANCE from a
//! named mission CONFIG (#1284 Packet 4a, the instance-model collapse).
//!
//! Per the epic's locked arc design (#1284): "config-launched becomes the
//! only instance-creation path... instance = resolved-config snapshot +
//! runtime state." This module is that path. It:
//!
//!   1. Resolves `<config-id>` through `mission_config::load` (user →
//!      on-disk → embedded) and validates it loud (contract 7 — semantic
//!      validation is a separate, explicit CONSUMPTION-time pass, never
//!      folded into the lenient-on-read `load`).
//!   2. Collects the config's declared `inputs` from `--input <file.json>`
//!      / `--param key=value` (params win), bailing loud with a
//!      copy-pasteable example when a required input is missing.
//!   3. Mints a mission instance: `mission.json`, one `phases/<id>.json`
//!      per declared phase, AND a `config-snapshot.json` — the
//!      fully-resolved config frozen alongside the instance so a later
//!      edit/delete of the source config never orphans a running
//!      instance's own record of what it ran (mirrors the review
//!      pipeline's crew-staffing-snapshot precedent).
//!   4. Interprets the graph (`mission_config::interpret`) and, when the
//!      graph is one this packet's launcher knows how to EXECUTE, runs it
//!      through the real scheduler and finalizes via `MissionEnvelope`.
//!
//! **Scope boundary (read before extending).** This packet wires exactly
//! ONE mission type all the way through to real dispatch: `coder-phase`,
//! reusing `coder_phase.rs`'s own `MissionWorktreeStepKind` /
//! `MissionCoderStepKind` / `MissionVerifyStepKind` Tier 3 kinds verbatim
//! (elevated to `pub(crate)` for this module — see their doc comments) so
//! the `mission.worktree`/`mission.coder`/`mission.verify` flow-record
//! shape and `darkmux-serve`'s `/diff` contract stay byte-identical to what
//! the retired `mission run` produced. (#1426 ship-4) `darkmux mission run`
//! retired: `mission launch coder-phase` is now the ONE path that runs the
//! coder pipeline, absorbing what `mission run` did — the launch-owned
//! `coder_phase.rs` kinds it reuses are the same ones `mission run` drove.
//!
//! **Gate semantics (#1284 review round 1, must-fix 1).** The coder-phase
//! path deliberately does NOT finalize the mission. It stops at the "gate —
//! awaiting frontier/operator sign-off" banner with the phase left
//! `Running`, so the operator adjudicates and — after shipping the git work by
//! hand — `mission finalize` finishes the loop (`mission ship` retired in
//! #1463; the outcome map the retired `mission run` also produced — same gate
//! banners, same exit codes, same Running end state;
//! see [`coder_phase_gate_outcome`]). Auto-closing past that gate was an
//! operator-sovereignty violation (#44) at precisely the decision point the
//! gate reserves. Generic `finalize_mission` stays reserved for
//! graphs with NO gate semantics (a Tier-1-only graph); a freeform config
//! mints + starts and finalizes nothing.
//!
//! **`review` today (#2310 P4d — the funnel deletion).** The old 10-kind
//! PR-review funnel (bundle → probe → dedup → judge → verify → synthesis,
//! each a bespoke `StepKind`) and its dedicated launcher are GONE. `review`
//! is now an ordinary on-disk mission config (`templates/builtin/
//! mission-configs/review.json`) that runs through the SAME generic path
//! as any other config — steps 2-4 above: `mission_config::interpret` +
//! `crew::scheduler::run_step_graph`. There is no early branch, no
//! dedicated builder, and no special-cased stdout contract for it in this
//! module; `review` gets no more (and no less) special treatment than any
//! other named config. A config whose graph references a step kind the
//! generic path can't construct at all (step 4's `executable` check below)
//! gets a GUARDED punt: the instance is still minted (so its Task/Step
//! records show the intended graph shape for inspection), but nothing is
//! dispatched and `launch` returns exit code `4`.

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

/// The three Tier 3 step kinds `coder_phase.rs` defines for `coder-phase`'s
/// graph (#1352).
///
/// **Structural-routing use ONLY (#1530 — one global step-kind registry).**
/// Before this packet, this list did double duty: it also fed the
/// known-kind VALIDATION set and the EXECUTION registry — both of those
/// now resolve against [`all_step_kinds`]'s single shared registry instead
/// (`registry.ids()`), so a config naming a kind this launcher can actually
/// construct is never rejected just because two separate hand-maintained
/// lists drifted apart. What's left is [`config_uses_coder_phase_kinds`]'s
/// structural test — "does this graph declare any of these kinds" decides
/// which task-override / precheck / gate-outcome machinery applies, a
/// question `registry.ids()` alone can't answer (knowing a kind CAN be
/// constructed doesn't say whether coder-phase-specific wiring should run).
const CODER_PHASE_TIER3_KINDS: &[&str] = &["mission.worktree", "mission.coder", "mission.verify"];

/// (#2384) The input names THIS launcher consumes in Rust rather than
/// through `{{name}}` substitution into a step's config — the second of
/// darkmux's two consumption paths, and the one no document scan can see.
/// Passed to [`mission_config::unreferenced_inputs`] so an input the
/// launcher genuinely reads is not mistaken for an inert knob.
///
/// **Each entry is a real read in this file, not a guess.** `args`
/// (`launch`'s panel-args injection), `base`/`branch`/`workdir`
/// (`precheck_coder_phase_inputs` + the coder-phase context builder),
/// `dry_run` (`bool_param`), `image`/`role` (the coder-phase seat
/// overrides), `mission_id` (INJECTED by `launch` itself once the id is
/// minted), `mod_seat_profile`/`profiles` (the optional mod seat),
/// `rules` (`rule_selection`). Adding a name here without a matching read
/// re-opens exactly the hole #2384 closed, so a new entry belongs in the
/// same commit as the code that reads it.
///
/// The frozen `review` config's own inputs are deliberately ABSENT: that
/// document routed to `mission_launch_review::launch` above this check
/// before that dedicated launcher was retired — `review` now runs the same
/// generic path as every other config, so its inputs are accounted for the
/// same way any other config's are.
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

/// The ONE registry every step kind darkmux can construct resolves through:
/// Tier 1 builtins, `darkmux-lab`'s review Tier 3 kinds, and this crate's own
/// coder-phase Tier 3 kinds (#1530 — one global step-kind registry).
///
/// **Why assembly happens here, in the binary, and not in either library
/// crate.** `darkmux-lab` depends on `darkmux-crew` — never the reverse
/// (see `CLAUDE.md`'s crate layout) — so `StepKindRegistry` (which lives in
/// `darkmux-crew`) structurally cannot know about `review.*` kinds (defined
/// in `darkmux-lab`), and the coder-phase `mission.*` kinds are launch-owned
/// (defined right here in `src/coder_phase.rs`, per `CLAUDE.md`'s StepKind
/// tiering section — Tier 3 kinds live beside the mission module that owns
/// them, never in `darkmux-crew`). This binary is the only place all three
/// families are visible at once, so it's the only place a SINGLE registry
/// spanning all of them can be built. Every step kind here is a stateless
/// unit struct (#1536/#1537/#1553), so registering each once into a shared
/// registry — rather than per-graph-per-call — is safe.
///
/// [`launch`] uses this registry for BOTH the known-kind validation pass
/// (replacing the old hand-maintained per-family unions) and the real execution registry. The payoff: a
/// config whose graph names BOTH a `mission.coder` step and a crawl-family
/// planning step resolves every kind against this ONE registry — a capability that
/// was structurally impossible while `review`'s dedicated launcher and this
/// module's coder-phase path each built their own PARTIAL registry (see
/// `both_families_resolve_against_one_registry` in this module's tests).
/// (#1860) `pub(crate)` so `mission_config_cli::show` can build THE SAME
/// registry `mission launch` constructs its execution registry from — a
/// step's constructibility must be the identical check in both places, not
/// a re-derived approximation.
pub(crate) fn all_step_kinds() -> Result<crew::step_kinds::StepKindRegistry> {
    let registry = crew::step_kinds::StepKindRegistry::with_builtins();
    register_coder_phase_step_kinds(&registry).context("registering coder-phase step kinds")?;
    // (#2298) The crawl's planning as a step kind — one `crawl.plan` task per
    // rule in `crawl.json`. Registered here so `mission config show crawl`
    // validates its graph without an unknown-kind warning and so the graph
    // is constructible the day the literal launcher retires (#2301).
    darkmux_lab::crawl::plan_step::register_crawl_kinds(&registry).context("registering crawl step kinds")?;
    // (#2310 P4c-2b) `review.json`'s `deliver` phase — gather this run's
    // own finding/mod records, render a GitHub review payload. Neither is
    // wired into `StepKindRegistry::with_builtins()`'s always-on set (see
    // each kind's own module doc for why).
    crew::step_kinds::register_records_gather_kind(&registry).context("registering records.gather")?;
    crew::step_kinds::register_deliver_kind(&registry).context("registering deliver.github_review")?;
    // (#2310 P4c-2b) `review.json`'s `create-mod` task's `gate-step`.
    crew::step_kinds::register_mods_gate_kind(&registry).context("registering mods.gate")?;
    Ok(registry)
}

/// What every config-validating surface checks a document against: the ids and
/// declared ports of [`all_step_kinds`]. `mission launch`, `mission config show`,
/// `darkmux doctor` and the panel runner all build it here, so none can
/// validate against a narrower kind set than launch resolves (#2312).
pub(crate) fn kind_catalog() -> Result<darkmux_crew::mission_config::KindCatalog> {
    Ok(all_step_kinds()?.catalog())
}

/// `darkmux mission launch <config-id>` entry point. Returns the process
/// exit code — the coder-phase rows mirror `coder_phase::run`'s own exit
/// map exactly (#1284 review round 1, must-fix 1):
///   `0` — freeform mint; or coder ran and QA came back clean/flags-only
///         (gate banner printed, phase left Running for `mission finalize`);
///         or a gate-less generic graph finished Clean/Degraded.
///   `1` — coder dispatch error (phase stays Running, worktree kept for
///         inspection); or a gate-less generic graph ended Error. That
///         includes (#2310 fix-loop C5) a graph whose config declares
///         `outcome_from` and whose named DELIVERY task itself ended
///         `Error`/`Abandoned`: a run that delivered nothing is not a
///         success, however much upstream work completed. The exit code is
///         derived from the decided status alone; [`delivery_failed`] is an
///         input to `MissionOutcomeStatus::decide`, not a second owner.
///   `2` — QA found blocker(s) — resolve before shipping (phase Running).
///   `3` — QA could not run — manual review required (phase Running).
///   `4` — instance minted but NOT executed: the graph references step
///         kind(s) this launcher can't construct yet (Packet 4b).
///
/// `timeout_seconds` is the clap `--timeout` value, `None` when the
/// operator omitted it — resolved PER CONFIG (#1284 Packet 4b review gate,
/// must-fix 1): the generic/coder-phase path below resolves `None` -> 600
/// (`mission run`'s own default). Before the funnel deletion (#2310 P4d),
/// `review` had its own branch that passed the `Option` through so the
/// dedicated review launcher could resolve `None` -> 3600 (the retired
/// `pr-review run`'s per-call default, chosen so a 600s ceiling would not
/// silently degrade a review whose judge pass ran long) — `review` now
/// runs the same generic path as any other config and gets the same 600s
/// default.
/// (#1562) [`MissionConfigSource`] → the recorded [`MissionSpecOrigin`]:
/// only the user tier is operator-owned; `OnDisk` is a repo/templates-dir
/// copy of a SHIPPED config, so it classifies with `Embedded` as builtin.
fn spec_origin_for(source: crew::mission_config::MissionConfigSource) -> crew::types::MissionSpecOrigin {
    match source {
        crew::mission_config::MissionConfigSource::User => crew::types::MissionSpecOrigin::UserConfig,
        _ => crew::types::MissionSpecOrigin::Builtin,
    }
}

/// (#1684 Packet 2) `mission launch`'s operator sign-off gate handler — the
/// #1685 spec's "interactive CLI → prompt; non-interactive → blocks
/// pending sign-off". Picked ONCE per `launch` call by checking whether
/// BOTH STDIN and STDOUT are real terminals: `darkmux mission launch
/// pr-merge` typed by a human at a shell gets [`crew::gate::
/// tty_prompt_handler`] (a y/N prompt); anything else — CI, a
/// piped/redirected stdin OR stdout, an ACP-spawned `mission launch <id>`
/// subprocess (the `LaunchRoute::Launch` route in `src/acp_panel.rs` —
/// headless by construction) — gets [`crew::gate::refusal_handler`], which
/// fails CLOSED rather than hanging on input that will never arrive.
///
/// **Both streams, not just stdin (#1684 QA CONSIDER).** `darkmux mission
/// launch pr-merge > log.txt` keeps a real tty on stdin while stdout is
/// redirected — checking stdin alone would still pick the tty prompt, but
/// the prompt text itself (written to stdout by `tty_prompt_handler`)
/// would land silently in the redirected file, and the operator watching
/// the terminal would see nothing but an apparent hang. Requiring BOTH
/// streams to be terminals is the cheap fix: a redirected stdout falls
/// through to the non-interactive refusal instead, which is at least
/// LOUD about needing a real terminal.
///
/// Boxed because the two branches are different concrete closure types;
/// `'static` because neither captures anything beyond owned stdio
/// handles.
fn cli_gate_handler() -> Box<crew::gate::GateHandler<'static>> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        Box::new(crew::gate::tty_prompt_handler())
    } else {
        Box::new(crew::gate::refusal_handler())
    }
}

/// (#1685 QA MUST-FIX 2) Emit the SAME `gh.verb.executed` audit record
/// `acp_panel::run_ephemeral` emits, on THIS entry point too. Before this,
/// `check_cmd` (above, in `launch`) and the args-injection wiring
/// covered this path, but no audit record ever followed — a bare `darkmux
/// mission launch pr-merge` executed the merge, gated only by the tty
/// prompt, with zero trace in `/flow`. Both the docs page ("Every EXECUTED
/// gated command ... emits one flow record") and the feature's own PR
/// body promised the stronger claim; this closes the gap rather than
/// scoping the docs down to match the (narrower) implementation.
///
/// A thin wrapper around `acp_panel::emit_cmd_audit` — same record
/// shape, same `Category::Audit`/`gh.verb.executed` vocabulary, so the two
/// entry points can never drift into two different audit shapes for the
/// same fact. No-op when `config.cmd` is `None` (the ordinary case —
/// every config that isn't an operator-authored GitHub-CLI verb), mirroring
/// `run_ephemeral`'s own "no cmd declared, no audit record" rule.
///
/// `args` is this launcher's own view of the raw panel-argument text (the
/// `--param args=<value>` the operator supplied, or empty if omitted) —
/// the same `__panel_args__` value `inject_panel_args_task_if_referenced`
/// seeds into the graph, so the audited `pr` extraction matches what the
/// graph itself actually saw. `cwd` is the process's own current
/// directory: a direct CLI launch has no separate "session cwd" the way
/// the ACP ephemeral route does (see the docs page's "cwd invariant") — it
/// simply inherits the invoking terminal's cwd, so that's what's audited.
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

/// A record on the run's own session ([`SessionId::run`]) under the
/// launched config's id: the run bookends ([`run_bookend_record`]) and the
/// run's own lifecycle records (`mission.grow`). `pub(crate)` because
/// `acp_panel::run_ephemeral` brackets its panel runs with the same records.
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

/// (#1877, contract 8) The run's liveness bookend at `edge`: `run.start` as
/// the launch begins, `run.complete` or `run.error` on every exit (the
/// callers hold it in a [`flow::BookendGuard`], so a panic or an early
/// return still writes `run.error`). Every launch gets the pair, whether
/// its graph dispatches a model or only runs shell steps; the role
/// executions inside it bookend as `dispatch.*` on their own sessions.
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



/// The gate-less finish's `run.complete`/`run.error` payload: whether the run
/// did what it was launched to do, and its outcome status as it renders. The
/// lifecycle rule reads a `run.complete` whose status is
/// [`RunPayload::DEGRADED_STATUS`] as degraded, as the run's row reads its
/// `Degraded` envelope, so the spelling here is that constant's.
/// (#3125) A launch's `run.start` payload: it promises the run session's
/// beat (`RunPayload::beats`) exactly when that beat's first write landed.
fn run_start_payload(mission_presence: Option<&flow::session_presence::SessionEmitter>) -> RunPayload {
    RunPayload { beats: flow::session_presence::beats(mission_presence), ..RunPayload::default() }
}

fn run_close_payload(status: crew::envelope::MissionOutcomeStatus, ok: bool) -> RunPayload {
    RunPayload { status: Some(format!("{status:?}")), ..RunPayload::ended(ok) }
}

/// (#3087 review) Close the run's open bookend with `run.error` carrying the
/// launch's own error text, so a post-mint refusal reads as what it was
/// rather than as the Drop backstop's "terminated before completion".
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

/// The refusal every launch runs first: a stale or invalid user file the
/// launch scope consumes (every effective user-tier mission config
/// included) blocks ALL launches. [`resolve_config`] and the surfaces that
/// list what can be launched (`/mission list`, radio's catalog) share this
/// one call, so a list never offers what a launch would refuse.
pub(crate) fn preflight_launch() -> Result<()> {
    darkmux_crew::user_files::preflight(darkmux_types::config_enum::Scope::MissionLaunch)?;
    Ok(())
}

/// Resolve a launchable config by id: the identifier check, the
/// bad-enum-config refusal, and the registry load, with the refusal text a
/// launch prints. `darkmux mission launch` and the editor panel's
/// `/mission launch` both call this, so an unknown or unreadable config is
/// refused with the same words on either surface.
///
/// (#2947) Bad enum config refuses before anything is loaded or minted, and
/// before the `--dry-run` short-circuit: a dry run surfaces the same loud
/// failures a real launch would, and a launch whose dispatches would each
/// refuse is not worth planning. Not waived by `--force`, which overrides a
/// thermal/battery READING, not a config value.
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

/// The inputs a launch collected, after document defaults, and the names the
/// operator themself supplied (captured before a single default lands: the
/// inert-input checks in [`launch`] must tell "the operator passed this knob"
/// apart from "the document defaulted it").
#[derive(Debug)]
pub(crate) struct ResolvedInputs {
    pub collected: BTreeMap<String, serde_json::Value>,
    pub operator_supplied: std::collections::BTreeSet<String>,
}

/// Parse `--input`/`--param`, apply the document's declared defaults, and
/// refuse a launch that is missing a required input. The one input
/// resolution both `darkmux mission launch` and the panel's in-process
/// route run, so a missing required input reads the same on both.
///
/// (#2310 P4e) Document-declared defaults land BEFORE every consumer, so a
/// defaulted input is indistinguishable from one the operator typed: an
/// EMBEDDED placeholder naming an uncollected input is refused at mint, so
/// without this a config could not ship a default at all.
pub(crate) fn resolve_inputs(
    config: &MissionConfig,
    input_file: Option<&Path>,
    params: &[String],
) -> Result<ResolvedInputs> {
    let mut collected = collect_inputs(input_file, params)?;
    refuse_undeclared_inputs(config, &collected)?;
    let operator_supplied: std::collections::BTreeSet<String> = collected.keys().cloned().collect();
    apply_input_defaults(config, &mut collected);
    refuse_bad_inputs(config, &collected)?;
    Ok(ResolvedInputs { collected, operator_supplied })
}

pub fn launch(
    config_id: &str,
    input_file: Option<&Path>,
    params: &[String],
    timeout_seconds: Option<u32>,
) -> Result<i32> {
    // (#1311, C7 of the #1284 Packet 4b review gate) The dependency-free
    // liveness floor's FIRST marker — before `mission_config::load` below,
    // which reads the user-tier config dir (filesystem I/O that precedes
    // any other observable output; a hang there is exactly the
    // pre-flow-init black-box class the floor exists for).
    darkmux_types::dispatch_liveness::liveness("process-start");
    // (#2678) This run's wall-clock starts HERE — at launch entry, before the
    // config load — so the recorded duration covers the whole run a CI job's
    // `timeout-minutes` is actually waiting on, not just the scheduled part
    // of it. Monotonic, so a clock adjustment mid-run cannot produce the
    // negative or wildly wrong duration that subtracting the mission's two
    // wall-clock timestamps could.
    let run_started = std::time::Instant::now();
    let loaded = resolve_config(config_id)?;
    let config = &loaded.config;

    // (#1685) The command allowlist gate — checked before ANY other work on
    // this config, so a direct `darkmux mission launch <id>` gets the SAME
    // refusal an ACP-panel invocation would (`acp_panel::run_ephemeral`
    // checks the identical `mission_config::check_cmd` first thing).
    // The gate holds regardless of which surface invoked the config.
    if let Some(reason) = mission_config::check_cmd(config) {
        bail!("mission launch: {reason}");
    }

    // (contract 7) Semantic validation is a SEPARATE, explicit pass — this
    // IS the consumption point. `known_kinds` is everything this launcher
    // can actually construct today; anything else warns rather than errors
    // (#1284 Packet 1's own rule — a step kind this call site doesn't
    // recognize isn't necessarily wrong, just not yet reachable through
    // THIS launcher).
    //
    // (#1530 — one global step-kind registry) `registry` is built ONCE here
    // via [`all_step_kinds`] and reused for the rest of this function — both
    // this validation pass AND, further down, the real execution registry
    // `run_step_graph` dispatches through (see the `all_known` check and the
    // `run_step_graph` call site below). Previously each of those three
    // places (validation, the "is this graph executable" check, the
    // execution registry) built or consulted its OWN partial view; now they
    // all resolve against the SAME instance.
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

    let ResolvedInputs { collected, operator_supplied } = resolve_inputs(config, input_file, params)?;

    // Launch inputs that name something (a profile, a role) must name one
    // that exists: refused here, before the `--dry-run` short-circuit and
    // before anything mints, so a dry run surfaces the same refusal a real
    // launch would. An undeclared input was already refused by
    // `resolve_inputs` (contract 9: never a warning and a default).
    refuse_bad_launch_overrides(config, &collected)?;

    // (#1685) If the config's graph references the reserved
    // `__panel_args__` task id (the SAME convention the ACP ephemeral
    // route uses for a panel command's raw argument text — see
    // `mission_config::inject_panel_args_task_if_referenced`'s own doc),
    // inject the synthetic task here too, seeded from `--param
    // args=<value>` — BEFORE minting or interpreting — so a direct
    // `darkmux mission launch <id> --param args=<value>` behaves
    // identically to invoking the SAME config from the editor panel.
    // Before this, a config declaring `reads: ["__panel_args__"]` (any
    // panel verb that takes an argument, e.g. a PR number) resolved fine
    // via `darkmux acp` but hard-failed `interpret` on this direct CLI
    // path with "reads unknown task id `__panel_args__`" — nothing here
    // ever injected the task the ACP route always does. A config that
    // never references the reserved id is untouched (the function's own
    // no-op early return), so this has zero effect on every other config.
    let mut config_owned = config.clone();
    mission_config::inject_panel_args_task_if_referenced(
        &mut config_owned,
        collected.get("args").and_then(|v| v.as_str()).unwrap_or(""),
    );
    // (#2299) `enabled: false` is honored HERE, before anything is minted or
    // interpreted: a disabled phase/task/step never exists in the run — no
    // graph node, no record, nothing gray. The ORIGINAL document (flags and
    // all) is what the config snapshot keeps, so provenance is the snapshot
    // plus the `graph-report.json` written beside it; the PRUNED document is
    // what every step below mints from. No CLI override by design — edit the
    // JSON and run.
    // (#2301) `--param rules=<csv>` is the operator's PER-LAUNCH selection,
    // pruned by the same mechanism with its own reason (`not_selected`), so
    // the graph a run shows is exactly the rules that will run — see
    // [`rule_selection`].
    // (#3631) A selected name no task declares is refused here, before
    // anything mints, in the dry run and the real launch alike.
    let config_as_declared: &MissionConfig = &config_owned;
    let (config_pruned, prune_report) = prune_for_launch(config_as_declared, &collected)?;
    let config: &MissionConfig = &config_pruned;

    // (#1284 review round 1, consider 11) A config whose graph uses the
    // coder-phase step kinds needs workdir/branch/base to EXECUTE — check
    // that BEFORE minting anything, so a user-authored config that uses
    // `mission.*` kinds without declaring those inputs (the built-in
    // declares them, so the required-inputs gate above catches it first)
    // doesn't litter a half-launched instance on disk.
    if config_uses_coder_phase_kinds(config) {
        precheck_coder_phase_inputs(config, &collected)?;
    }

    // (#2310 P4c-2 item 4) An input the document declares `"ignored":
    // true` on (`review.json`'s `mode`/`envelope_out` were the motivating
    // example — CLI-surface parity with the retired funnel launcher's own
    // params, never consumed by review's own pipeline; the post-#2431 fix
    // loop deleted both from the document once neither one turned out to
    // be passed by anything, so the mechanism now has no live shipped
    // example, only this generic one) gets a named warning when the
    // operator supplies it — STRUCTURAL, any config on any input, never
    // keyed on a config id (replaces the old `config.id == "review"`
    // special case). BEFORE the `--dry-run` short-circuit below so the
    // signal is visible on the free path too, not only on a real (costly)
    // launch.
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

    // (#2310 P4c-2 review MUST FIX) Every `{{name}}` placeholder in the
    // document's static graph (every step's `config` AND every task's
    // `grow.config`) must name a declared input or grow's own namespace
    // (`item.*`/`from.output`) — BEFORE the `--dry-run` short-circuit
    // below and before ANYTHING mints. Without this: a static-step typo
    // used to mint the mission directory before `interpret` failed on it;
    // a `grow.config` typo used to run an ENTIRE real phase (dispatch and
    // all) before dying at the next phase's boundary; and `--dry-run`
    // caught neither, since it never calls `interpret` at all.
    //
    // MEASURED redundant-by-design with the `config.validate(&known_kinds)`
    // gate above (line ~423, which ALSO surfaces this as an Error finding
    // now — the review asked for both, and `validate` alone already runs
    // before `--dry-run`, so a mutation test that deleted this exact line
    // still found every regression test below green). Kept explicit
    // anyway: a reader of THIS function shouldn't have to trust that
    // `validate`'s Error-finding set happens to include placeholders, and
    // a future `validate` call site elsewhere (`darkmux doctor`,
    // `mission config show`) that does NOT bail on Error findings must not
    // become a silent way to skip this specific refusal for a real launch.
    mission_config::check_placeholders_declared(config)?;

    // Run id: minted fresh for THIS launch, never derived from inputs
    // (#1503). AI work is non-deterministic, so two launches of the same
    // config with the same inputs are two DIFFERENT runs, not one to
    // dedupe/reopen onto. `spec_fingerprint`, computed from the
    // OPERATOR-SUPPLIED inputs (never `mission_id` itself, so it is taken
    // BEFORE the id is inserted below), is what still lets same-config-same-
    // inputs runs be GROUPED for corpus analysis, via `Mission.spec`: a
    // metadata field, never identity.
    //
    // Minted HERE, ahead of the placeholder checks, because the launcher
    // supplies `mission_id` to `{{mission_id}}` references: a check that
    // substituted params without it would refuse a config the mint runs.
    // `mint_run_id` is pure in-memory derivation (no disk I/O, no signal
    // hazard), so minting before `launch_guard::arm()` is harmless, and a
    // `--dry-run` that returns below simply never uses the id.
    let mission_id = mint_run_id(config_id)?;
    let inputs_fingerprint = spec_fingerprint(&collected)?;
    let mut collected = collected;
    if config.inputs.iter().any(mission_config::MissionInput::is_launcher_supplied) {
        collected.insert("mission_id".to_string(), serde_json::Value::String(mission_id.clone()));
    }

    // (#2310 P4c-2 review round 2, item a) A DECLARED input referenced
    // EMBEDDED (part of a larger string, e.g. `"label": "run-{{tag}}"`)
    // that this specific launch never collected — `check_placeholders_
    // declared` above only catches an UNDECLARED name; `tag` here is
    // declared, just optional and unset. Before this check, only
    // `interpret`'s own `substitute_step_config` (round-1 item 2) refused
    // this, which runs AFTER `--dry-run`'s short-circuit and AFTER
    // minting — proven: a real launch minted a mission directory, then
    // failed and abandoned it; `--dry-run` exited 0, silent. Same
    // placement as the check above: before `--dry-run`, before any mint.
    mission_config::check_embedded_inputs_collected(config, &collected)?;

    // Every static step's config, with this launch's params substituted as a
    // mint does, must be one its kind accepts: a `--param draws=0` the
    // document's own `{{draws}}` reference let past the schema gate is
    // refused here, before `--dry-run`'s short-circuit and before any mint.
    // Grown copies are checked as they are minted (`grow_phase`).
    mission_config::check_resolved_step_configs(config, &collected)?;

    // (#2384) The OTHER direction: a DECLARED input that no step config
    // (including a `grow.config` template) references and that this
    // launcher does not read itself. `review.json`'s `review-probe-high`
    // was the originally measured case (back when the file was named
    // `review-v2.json` and still ran the probe stage the #2310 P4d
    // retirement later deleted) — the operator passed
    // `--param review-probe-high=probe-4b`, the launch accepted it, and
    // every `unit-<rule>` dispatch logged `via profile deep` with nothing
    // saying the knob had done nothing. That specific input is gone along
    // with the probe stage; the check itself is general-purpose and still
    // guards any config against the same class of silently-ignored
    // param. Refused BEFORE the `--dry-run` short-circuit and before any
    // mint, beside the two checks above.
    //
    // Run against `config_as_declared` (the UNPRUNED document), never
    // `config`: pruning drops disabled tasks and rules this launch did not
    // select, so a `--param rules=<one>` launch would otherwise flag an
    // input whose only reference lives in a task that was pruned away.
    //
    // Two strengths, for two different readers. SUPPLIED (by the OPERATOR
    // — see `operator_supplied`, captured before defaults, above) and
    // inert is the operator's own action being silently discarded —
    // refused, below. Merely declared and inert is the document's bug, and
    // refusing a launch over a knob nobody touched would block work rather
    // than protect it — a named warning, on every launch AND every dry
    // run, so it is visible on the free path too. See
    // `check_supplied_inert_inputs`'s own doc for why the blanket refusal
    // is not on yet, and what has to happen first.
    //
    // (#2386 MF3) A defaulted-only inert input (declared with a `default`,
    // never named on the operator's own `--param`/stdin) is neither of
    // those two readers: it is not the operator's action (nothing to
    // refuse) and its `collected` value came from the document, not from
    // silently discarding anything the operator asked for. It gets its own
    // WARN wording naming the default explicitly, still on the WARN path
    // — never the refusal, which is reserved for `operator_supplied`.
    for name in mission_config::unreferenced_inputs(config_as_declared, LAUNCHER_CONSUMED_INPUTS) {
        if operator_supplied.contains(&name) {
            // (#2386 C7) `check_supplied_inert_inputs` below is about to
            // bail and list this exact name — one message per input, not
            // a WARN immediately followed by a refusal naming the same
            // thing.
            continue;
        }
        let msg = declared_inert_input_warning(config_id, &name, collected.contains_key(&name));
        eprintln!("{}", darkmux_types::style::warn(&msg));
    }
    mission_config::check_supplied_inert_inputs(
        config_as_declared,
        LAUNCHER_CONSUMED_INPUTS,
        &operator_supplied,
    )?;

    // (#1959) `--dry-run`: everything above this point (config load,
    // command-allowlist gate, semantic validation, panel-args injection,
    // coder-phase input precheck, the placeholder check just above) has
    // already run — a dry run surfaces the SAME loud failures a real
    // launch would. From here, mint NOTHING, emit NO flow records,
    // dispatch NOTHING: print the resolved inputs and the task/step
    // graph, then return.
    if bool_param(&collected, "dry_run") {
        print_dry_run_graph(config, &collected);
        return Ok(0);
    }

    // (#2112 review CONSIDER 3) Power-posture pre-flight (warns on
    // battery/Low Power Mode, refuses on serious/critical thermal unless
    // `--force`) + a held `PreventUserIdleSystemSleep` assertion for this
    // launch's lifetime, released automatically on every exit path via
    // `Drop`. See `src/preflight.rs` and
    // `crates/darkmux-crew/src/sleep_assertion.rs`. Deliberately placed
    // AFTER config load, the command-allowlist gate, semantic validation,
    // and the `--dry-run` short-circuit above (moved here from
    // immediately after the `config_id == "crawl"` routing check) — a
    // typo'd config id now reports "no such config", and `--dry-run`
    // never gets refused on thermal grounds, since neither one is about
    // to do any sustained work this pre-flight exists to protect.
    crate::preflight::check_power_posture(params)?;
    let _sleep_assertion = darkmux_crew::sleep_assertion::SleepAssertion::hold(&format!("darkmux mission {config_id}"));

    // (#2131 review round 4, F2) SIGINT + SIGTERM + SIGHUP — this launcher
    // (generic graphs + coder-phase) previously installed no signal
    // handling at all, the gap #2124 fixed for the now-deleted dedicated
    // review launcher and #1959 fixed (SIGINT only) for the retired crawl
    // launcher. Installed HERE, ahead of the config-snapshot write /
    // interpret / freeform-mint / executable-check work that follows: the
    // first disk write of the launch is the first place a signal could
    // strand state. (`mint_run_id` runs earlier, but it is pure in-memory
    // derivation.) The flag is live well before the real-execution section
    // (below) constructs this launcher's own `LaunchFinalizeGuard`.
    crate::launch_guard::arm();

    // (#2678) The run-level wall-clock bound — orthogonal to `arm()`
    // above, but deliberately built ON TOP of the same interrupt flag
    // rather than a new mechanism of its own: at expiry, the watchdog
    // calls the SAME `darkmux_types::interrupt::mark_interrupted()` a
    // real SIGTERM would, so a bound-triggered stop renders through the
    // identical graceful-abort path this function already has for a real
    // operator signal (see `launch_guard::spawn_wall_clock_watchdog`'s own
    // doc). Armed here — right after `arm()`, well before the mint below —
    // so the bound covers config-load/interpret time too, not just the
    // dispatch loop; `mission_wall_clock_timeout_seconds() == 0` (the
    // default) makes this a no-op, spawning no thread at all, so an
    // operator who never opts in pays no per-run cost. `_wall_clock_guard`
    // must live for the rest of this function — its `Drop` stops the
    // watchdog thread once THIS run reaches any exit, normal or aborted.
    let wall_clock_bound_seconds = darkmux_types::config_access::mission_wall_clock_timeout_seconds();
    let _wall_clock_guard = crate::launch_guard::spawn_wall_clock_watchdog(run_started, wall_clock_bound_seconds);

    let run = RunId::mission(mission_id.clone())?;
    let spec = MissionSpec {
        config_id: config_id.to_string(),
        inputs_fingerprint,
        // (#1562) Recorded at mint so the board never has to guess — a
        // user-tier config's launches are the operator's named work.
        origin: Some(spec_origin_for(loaded.source)),
    };

    // (#1504) `ensure_mission_and_phases_with_provenance` itself is a strand
    // window `reconcile_and_finalize_on_error` (below) can't cover — that
    // helper needs a bound `real_phase_ids`, which is exactly what a failure
    // HERE means was never produced (e.g. `save_mission` wrote `mission.json`
    // but a later `save_phase` failed, or `mission_start_with_reasoning`
    // errored after every phase was minted). Left bare, this `?` would strand
    // a fresh, permanently-Active mission per failed attempt — #1503 made
    // every launch mint a UNIQUE id, so a repeated failing launch no longer
    // converges onto one reused instance the way the old derive-from-inputs
    // id used to. `reconcile_mint_failure` closes the mission (which cascades
    // any partially-minted Planned phases to Abandoned via its own #1504
    // reconcile) ONLY if minting got far enough to write `mission.json` in
    // the first place; a failure before that point never touched disk.
    let real_phase_ids = match ensure_mission_and_phases_with_provenance_and_start_payload(
        &mission_id,
        config,
        None,
        Some(spec),
        Some(serde_json::json!({ "graph": prune_report })),
    ) {
            Ok(v) => v,
            Err(e) => {
                crew::lifecycle::reconcile_mint_failure(
                    &mission_id,
                    &format!("mission launch errored during mint: {e:#}"),
                );
                return Err(e);
            }
        };

    // (#2877, pre-PR review) The mission's own run session beats presence for
    // as long as the launch runs. Its executions beat only while a model call
    // is live, so during the steps between them (a summary, a mod wait, a test
    // gate, delivery) nothing was live, the run page stopped polling, and it
    // could miss its own COMPLETE. Dropped explicitly before every
    // `reap_and_exit_on_signal` (it calls `process::exit`, which runs no
    // destructors: the key would linger ~15s and the reconciler would write a
    // redundant `session.end`), and otherwise at scope end after the bookend
    // has closed. The drop removes the key and suppresses the reconciler's
    // abandoned edge, same as a dispatch's.
    let mission_presence = flow::session_presence::spawn_session_emitter(&SessionId::run(run.clone()), None, None);
    // (#3125) Spawned before the run's `run.start`, which promises the beat
    // (`RunPayload::beats`) only once its first beat published; declared
    // before the bookend guard, so an early return writes `run.error` first.

    // (#3074) The run's liveness bookend opens as soon as the mission is minted,
    // so any post-mint error return (interpret, staffing check, unexecutable kinds)
    // records run.error rather than leaving the run unclosed in the flow trail.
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

    // (#1433 follow-up) The mission is now minted (Active, Planned phases) on
    // disk. Every fallible step from here to the scheduler is a strand window:
    // a bare `?` would leave the instance permanently Active with no envelope,
    // the exact drift #1421 closed for the review launcher. This path can't
    // reorder these before the mint (they read/write the minted instance), so
    // each reconciles the just-minted mission to an honest terminal Error
    // status before propagating the failure — same `reconcile_and_finalize_on_
    // error` the scheduler-error path uses, with whatever tasks exist so far
    // (none for a pre-interpret failure → the phases abandon-on-close).
    //
    // config-snapshot.json — ALWAYS written (fresh mint or relaunch
    // overwrite), regardless of whether the graph turns out executable.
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

    // (#3457) The main repo the coder phase's worktree is created from, as
    // its worktree task records it for finalize/abort.
    let coder_repo = config_uses_coder_phase_kinds(config).then(coder_phase::repo_root).and_then(Result::ok);
    let params = build_launch_params(config, &real_phase_ids, &collected, coder_repo.as_deref());
    // (#2310 P4c-2 item 0) The document's own declared-input vocabulary —
    // threaded into every grown copy's config the same way `interpret`
    // threads it into the statically-declared graph via `params.
    // input_values` (below).
    let declared_inputs: std::collections::BTreeSet<String> =
        config.inputs.iter().map(|i| i.name.clone()).collect();
    // (#2300) `tasks`/`all_steps` are the STATICALLY DECLARED graph — every
    // task the document mints up front. A task declaring `grow` is a
    // template and is deliberately absent from both: its copies are minted
    // at the phase boundary, from an earlier phase's step output, into the
    // cumulative `steps`/`run_tasks` maps the phase loop below carries.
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
    // (#1418) An absent `expand.over` key (typo'd collection name in a
    // user-tier config override, most likely) used to expand silently to
    // zero real copies; now named here so the operator sees it instead of
    // a mission that mints with fewer tasks than the config implies.
    for w in &interpret_warnings {
        eprintln!("{}", style::dim(&format!("mission launch: {w}")));
    }
    // (#2595 review round 2, CONSIDER 5) A statically-declared `dispatch.unit`
    // step (a hand-authored config naming the kind directly, with no
    // `grow`) reaches THIS map, never `grow_phase`'s own stamp — see
    // `stamp_unit_timeout`'s own doc. Stamped here, before the mint-time
    // persist loop just below, so a static unit's on-disk record carries
    // the same stamp timing a grown unit's record already gets (its own
    // stamp runs before ITS mint-time persist too — see the `grow_phase`
    // call site).
    stamp_unit_timeout(&mut all_steps, timeout_seconds);

    // (#2914) A task never runs on the machine's utility model. Every
    // selection path sets the utility model aside on its own
    // (`select::select_model`); this is the same rule applied to the whole
    // graph at once, with the task named, before a single task record is
    // persisted. It needs the INTERPRETED graph, which needs the minted
    // phase ids, so it cannot run before the mint: a refusal here is a
    // post-mint strand window like the interpret error above and gets the
    // same reconcile (the minted mission closes to a terminal status, never
    // left Active with no envelope; #2914 review M1).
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
    // (#2310 fix-loop C2 / S4-1) Persist every MINTED step, `Planned`, at
    // mint time — the same moment its owning task record is written, and
    // the same thing the growth path already does for grown steps (see the
    // `grown_steps` save in the phase loop below).
    //
    // Until this, a step's file appeared only at its FIRST transition, so
    // `load_steps_for_phase` returned a PARTIAL set for any phase whose
    // steps had not all run — and `lazy_close_prior_phases`, which judges a
    // prior phase from exactly that call, read "every step on disk is
    // terminal" and closed the phase `Complete` while never-transitioned
    // steps were still `Planned` in memory. The end-of-run bulk save then
    // wrote those `Planned` steps into the now-`Complete` phase, and
    // `phase_abandon` refuses a `Complete` phase, so finalize could not
    // reconcile: envelope, disk and `mission status` all disagreed, and the
    // board reported "clean". A phase is now always judged from its FULL
    // step set, structurally, rather than from whichever subset happened to
    // have transitioned by that instant.
    for step in all_steps.values() {
        let Some(phase_id) = tasks.iter().find(|t| t.step_ids.contains(&step.id)).map(|t| &t.phase_id)
        else {
            continue;
        };
        if let Err(e) = crew::lifecycle::save_step(&mission_id, phase_id, step) {
            eprintln!("{}", style::dim(&format!("mission launch: step persist warning (mint): {e:#}")));
        }
    }
    // (#2300) The phase record names the tasks it owns. The generic
    // launcher never wrote it, so the field used to mean different things
    // depending on which launcher minted the run — the precondition #2301
    // needed before folding crawl onto this path (done; the crawl launcher
    // is gone). Growth appends to it at the phase boundary.
    for phase in &config.phases {
        let Some(real_phase_id) = real_phase_ids.get(&phase.id) else { continue };
        let ids: Vec<String> = tasks
            .iter()
            .filter(|t| &t.phase_id == real_phase_id)
            .map(|t| t.id.clone())
            .collect();
        write_phase_task_ids(&mission_id, real_phase_id, ids);
    }

    if tasks.is_empty() {
        // Freeform/manual mission (every phase has zero tasks) — mint + start.
        // (#1463) The per-phase `phase start/complete/abandon` bookkeeping
        // retired; the operator does the work by hand, then `mission finalize`
        // (success) or `mission abort` (kill) closes the mission out.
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

    // (#1530 — one global step-kind registry) `known_kinds`, from the SAME
    // `registry` this function validated `config` against above, is reused
    // here (as `all_known`) rather than re-deriving a second hand-maintained
    // "what can this launcher construct" list.
    let all_known: &[&str] = &known_kinds;
    // (#2300) `declared` is the statically-minted step map; the phase loop
    // below MOVES each phase's steps out of it into the cumulative `steps`
    // map it actually runs, so growth can add to that map between phases.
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

    // (#2131) Armed here, right before real execution starts — every exit
    // from this point on (an explicit `close()` call at one of this
    // function's three known terminal points below, an early `?`-return, a
    // panic that unwinds past this point, or a caught SIGTERM/SIGINT/
    // SIGHUP) leaves a matching mission terminal record behind instead of
    // a mission stuck `Active` forever. Deliberately NOT armed any earlier:
    // the freeform-mint (`Ok(0)`, just above) and unexecutable-graph
    // (`Ok(4)`, just above) returns both leave the mission Active ON
    // PURPOSE (freeform: the operator finishes it by hand; unexecutable:
    // nothing was dispatched to abandon) — arming before those would wrongly
    // abort a mission neither return path intends to touch.
    //
    // (#2678) The abort writer used to reconcile against an EXPLICITLY
    // EMPTY step set unconditionally — `tasks`/`steps` at this point in the
    // function are still the pre-phase-loop, statically-declared graph
    // (nothing has run yet), and this closure captures its own copies at
    // CONSTRUCTION time, so they could never reflect whatever the phase
    // loop below goes on to actually do. That made every Drop-path abort
    // (a real signal, a panic, an early return this function's authors
    // didn't give its own `guard.close()`) render a mission with zero
    // completed steps, regardless of how much real work had already
    // finished and been durably persisted to disk (every step this
    // launcher runs is saved at MINT and at every status TRANSITION — see
    // the mint-time persist loop above and the scheduler's own `persist`
    // callback). `reconcile_and_finalize_on_abort` (below) fixes this by
    // LOADING the real tasks/steps back from disk instead of assuming
    // nothing happened — see its own doc.
    // (#2678) This writer always builds an `Error`-status/generic-"aborted"
    // record — the SAME verdict every earlier revision reported for a
    // Drop-path exit. `reconcile_and_finalize_on_abort` -> `finalize_
    // reconciled_mission` re-decides the status through
    // `MissionOutcomeStatus::decide` when the wall-clock bound fired (the
    // same input the happy path's `build_envelope` feeds it), so this closure
    // does not need its own branch on `wall_clock_exceeded()` — a real
    // signal/panic/unexpected-early-return keeps this `Error` status
    // unchanged; a bound that actually fired reads `Degraded` with a reason
    // naming it, unless the steps' own tally says `Error`.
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
    // (#2131) `run_step_graph` (below) is ONE blocking, synchronous call on
    // THIS thread, with no polling seam of its own — the same shape
    // the review launcher's dispatch had before #2124, which fixed
    // it there with a supervised worker thread. That shape doesn't collapse
    // cleanly onto this launcher's much larger surface (coder-phase's own
    // gate machinery, the generic-graph persist/emit closures, and the
    // shared `crew::gate::GateHandler` type all assume a single caller
    // thread) without a much bigger, riskier rewrite than this fix
    // warrants — deliberately scoped out (a follow-up, not silently
    // dropped). Instead: a lightweight watchdog thread (no captures, so no
    // `Send`/`'static` concerns at all) that reaps every registered child
    // pid as soon as a signal is observed. Dispatch failures on this
    // generic/coder-phase path never auto-retry (unlike the review funnel's
    // judge stage), so killing the one blocking dispatch's child unblocks
    // `run_step_graph` promptly instead of waiting out its own per-dispatch
    // timeout; the loop keeps reaping (not just once) so a graph with more
    // than one dispatching step can't outrun a single kill. This makes the
    // response genuinely interruptible, just not to review's tighter
    // poll-tick bound.
    //
    // (#2131 review round 2, MUST-FIX 2 — correction) At the time the
    // paragraph above was written, this watchdog was a no-op for exactly
    // the dispatch this launcher actually runs: a coder-phase/crawl step
    // goes through `dispatch_internal.rs`'s docker/agentic container path,
    // which registered NOTHING with `darkmux_types::child_registry` — so
    // `kill_all` here had no pid to signal, and a caught SIGTERM was
    // silently swallowed until the dispatch's own inactivity timeout (a
    // second signal reproduced the pre-#2131 bug). Fixed at the source:
    // `dispatch_internal.rs`'s container spawn site now registers its
    // child pid, and its own trajectory tailer independently polls this
    // SAME `interrupt::is_set()` flag and kills that pid on its own
    // ~250ms cadence — so THIS watchdog is now a genuine backstop (a
    // graph with more than one dispatching step, or a future dispatch
    // path that registers a pid without its own poll seam) rather than
    // the sole mechanism the paragraph above originally described it as.
    //
    // (#3073-P3-4) Shared reap watchdog — bounded background thread that reaps
    // children when an interrupt is observed.
    let _watchdog_stop_guard = crate::launch_guard::spawn_reap_watchdog();

    // Real execution — start every real phase that has tasks, run the
    // scheduler against `registry` (built once, at the top of this function,
    // via `all_step_kinds` — see its own doc; the coder-phase kinds it
    // registers unconditionally are only ever CONSTRUCTED when the graph
    // actually names them, gated by `uses_coder_phase_kinds` below).
    //
    // Generic/coder-phase timeout default: `None` -> 600, matching
    // `mission run`'s own default (see `launch`'s doc — `review` used to
    // resolve its own 3600 default in the now-deleted dedicated review
    // launcher; it gets this same 600s default now).
    //
    // (#2595 review round 2, MUST FIX 1) The coder step's OWN stamp
    // (`register_coder_phase_kinds`) targets an INERT field
    // (`DispatchOpts::timeout_seconds` — see that function's own doc), so
    // collapsing the flag to a plain `u32` here is safe for that one
    // consumer. `grow_phase`'s crawl/review UNIT stamp is a SEPARATE
    // consumer of a LIVE field and must see the RAW `Option` instead — see
    // `stamp_unit_timeout`'s own doc for why collapsing it the same way
    // here was the bug. Do not reuse `resolved_timeout_seconds` for
    // `grow_phase`; pass the original `timeout_seconds` param.
    let resolved_timeout_seconds = timeout_seconds.unwrap_or(600);
    let uses_coder_phase_kinds = declared.values().any(|s| CODER_PHASE_TIER3_KINDS.contains(&s.kind.as_str()));
    let coder_handles = if uses_coder_phase_kinds {
        // (#1433 follow-up) Still inside the strand window — a registration
        // failure (a missing input, a mission/phase read error) reconciles the
        // minted mission before propagating, so the graph's tasks abandon
        // honestly rather than leaving the instance stranded Active.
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
                // (#2131 review round 2, MUST-FIX 1) Routed through
                // `guard.close`, matching the scheduler-error and
                // failure-before-gate arms below — this call already
                // writes the same informative terminal record `Drop`'s
                // abort writer would, so `guard` must disarm here too.
                // Without this, the still-armed guard's `Drop` ran the
                // abort writer a SECOND time on unwind, and
                // `finalize_mission` (inside `reconcile_and_finalize_on_error`)
                // overwrote `envelope.json` unconditionally — clobbering the
                // real registration error, the reconciled-step warning, and
                // the completed/errored step detail with the generic
                // "launcher exited before a terminal outcome was recorded"
                // abort text.
                guard.close(|| {
                    reconcile_and_finalize_on_error(&mission_id, config, &real_phase_ids, &tasks, &mut declared, &e)
                });
                return Err(e);
            }
        }
    } else {
        None
    };


    // The mission's run session beat (#2877) spawns before `run.start`
    // (#3125): see `mission_presence` above the run bookend.

    // (#1503) The #1400 preflight that used to run here — warning that a
    // phase was already terminal-Complete from a prior finalized run — only
    // ever mattered on the reuse/reopen path: a freshly-minted mission's
    // phases are always `Planned` (`ensure_mission_and_phases_with_provenance`
    // mints unconditionally now, never reopens an existing record), so the
    // condition it checked for can no longer occur. Removed with the reuse
    // path itself.

    // (#2300) CUMULATIVE, not the whole graph up front. The phase loop
    // below adds one phase's tasks (declared, then grown) before running
    // it, so `gather_inputs` still sees every earlier phase's completed
    // steps — that is what carries a producing step's output across the
    // boundary — while the scheduler only ever has THIS phase's `Planned`
    // steps to pick up.
    let mut tasks_by_id: BTreeMap<String, crew::types::Task> = BTreeMap::new();
    let mut steps: BTreeMap<String, crew::types::Step> = BTreeMap::new();
    // Document task id -> real task id(s), for resolving a grown copy's
    // inherited `depends_on`/`reads` at the boundary.
    let grow_real_ids = mission_config::interpret::real_task_ids(config, &params);
    let mut grown_events: Vec<crew::mission_config::grow::Grown> = Vec::new();
    let facts = crew::concurrent_dispatch::standing_facts(None);
    let est = crew::step_kinds::FixedEstimator::default();
    // (#1400) Tracks which phases this dispatch has already lazy-started —
    // see `lazy_start_phase_for_step`'s doc.
    let mut started_phases: std::collections::HashSet<String> = std::collections::HashSet::new();
    // (#1632) The counterpart #1620 gave the review launcher and not this one.
    // Phase order comes from the CONFIG's own declaration, so it matches the
    // strictly-linear order (#1341) the close logic depends on — map iteration
    // would not.
    let phase_order: Vec<String> = config
        .phases
        .iter()
        .filter_map(|p| real_phase_ids.get(&p.id).cloned())
        .collect();
    let mut closed_phases: std::collections::HashSet<String> = std::collections::HashSet::new();
    // (#1530 Packets 2/3b-1) The coder-phase kinds' two structured-result
    // slots, plus the run's identity context, seeded onto the run-scoped
    // `ArtifactBus` via `run_step_graph`'s caller-seed path — `coder_handles`
    // already OWNS the `Arc` clones (`CoderPhaseHandles::coder_slot`/
    // `verify_slot`/`context`, minted in `register_coder_phase_kinds`), so
    // this is a pure hand-off: the SAME instance the kinds write into (via
    // `StepRunCtx::artifact`) is what `coder_phase_gate_outcome` reads back
    // below, directly off `handles`, once the graph returns. Empty (`&[]`) on
    // every non-coder-phase graph — zero behavior change there, mirroring
    // `run_review_graph`'s own `seed_artifacts` shape (#1530 Packet 1).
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
    // (#1397) `persist` durably saves each step at ITS OWN transition
    // (Running at dispatch, Complete/Error at completion), not just at the
    // end of the whole run — see `run_step_graph`'s own doc. The phase id
    // isn't on `Step` itself, so it's resolved per-call from the owning
    // Task via `tasks_by_id` (borrowed here, alongside the scheduler's own
    // immutable borrow of the same map — both read-only, no conflict). The
    // bulk save loop right after this call stays in place as a cheap,
    // idempotent final reconcile.
    // (#1684 Packet 2) Picked once per launch — see `cli_gate_handler`'s
    // own doc. Only ever actually INVOKED if this graph contains a step
    // declaring `"gate": "operator"` (`gate::resolve_gate` never calls it
    // for an ungated step), which today means an operator-authored
    // panel-verb config (e.g. the documented `pr-merge` example) launched
    // directly rather than through the ACP ephemeral route.
    //
    // (#1685 QA MUST-FIX 2) Wrapped the same way `acp_panel::run_ephemeral`
    // wraps its own gate handler: whether the operator actually CONFIRMED a
    // gated step is one of the facts `emit_launch_cmd_audit` records, so
    // it has to be observable AFTER `run_step_graph` returns (the closure
    // below is the only place that decision is made). `Rc<Cell<..>>`, not a
    // captured `&mut`, for the same reason `run_ephemeral` uses one: the
    // closure's last use is the `run_step_graph` call itself, so the borrow
    // checker would tolerate a `&mut` too, but a `Cell` keeps the intent
    // (read this back once the graph is done) obvious at the read site.
    // Stays `None` for the whole run when no gated step ever executes (a
    // read-only verb, or a config with no `gate: "operator"` step at all)
    // so the audit record honestly says "no gate" rather than fabricating a
    // yes/no for a decision that never happened.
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
    // (#2300) ONE `run_step_graph` call PER PHASE, in config order —
    // previously one call over the whole interpreted graph. The scheduler
    // takes its task map by shared reference, so the graph cannot grow
    // mid-run; the phase boundary is the only place a task minted from a
    // step's OUTPUT can enter. **Trade, stated plainly:** cross-phase
    // parallelism is gone. Two phases whose tasks have no edge between
    // them used to be able to overlap; now phase N+1 starts only after
    // phase N's last step settles. That is acceptable because phases are
    // sequential by design in this codebase already (`phase_order` /
    // `lazy_close_prior_phases` assume a strictly linear order, #1341),
    // and parallelism lives INSIDE a phase, where the wave scheduler runs
    // every independent task concurrently exactly as before.
    let mut graph_result: Result<crew::scheduler::SchedulerReport> =
        Ok(crew::scheduler::SchedulerReport::default());
    // Steps that completed with part of their own work failed, across every
    // phase's scheduler pass: the run's verdict must not read Clean over them.
    let mut degraded_steps: Vec<crew::scheduler::DegradedStep> = Vec::new();
    // What growth did across every phase (F10): `decide` reads it so a run
    // whose planning steps all errored never reads as a partial success.
    let mut growth = crew::envelope::GrowthTally::default();
    for phase in &config.phases {
        let Some(real_phase_id) = real_phase_ids.get(&phase.id).cloned() else {
            continue;
        };

        // Growth first: a template's copies must exist before this phase's
        // tasks are handed to the scheduler.
        // (#2310 P4c-2b PR #2357 round-2 review item 3) Set when ANY
        // template in THIS phase grew zero copies because its producer
        // errored — decides whether the `!phase_has_work` branch below
        // closes the phase `Complete` (nothing failed, a plan just found
        // nothing) or `Abandoned` (something upstream genuinely failed).
        let mut phase_producer_errored = false;
        match grow_phase(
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
                        growth.producers_errored += 1;
                        println!(
                            "  {}",
                            style::warn(&format!(
                                "graph: `{}` grew ZERO copies from `{}` — producer step `{}` ended \
                                 {:?}, not Complete (producer_errored)",
                                event.task_template, event.from, pe.step_id, pe.status
                            ))
                        );
                    } else if event.minted.is_empty() {
                        // A plan that planned nothing is a real outcome,
                        // not a failure: the phase simply has no work.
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
                    // (#2300) `reason` is OMITTED, never `null`, when the
                    // growth minted something — a key present with a null
                    // value reads as "there was a reason and it was
                    // unknown", which is not what happened.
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
                    // (#2310 P4c-2b PR #2357 round-2 review item 3) A
                    // producer that ERRORED gets its OWN reason, distinct
                    // from a producer that legitimately found zero items —
                    // `grew_nothing` used to cover BOTH, which read as
                    // "nothing failed" on a run where something genuinely
                    // did.
                    if let Some(pe) = &producer_error {
                        payload.reason = Some(GrowReason::ProducerErrored);
                        payload.producer_step = Some(pe.step_id.clone());
                        // (#2310 swarm F / S2-2) The STABLE mapping, never
                        // `format!("{:?}", …)`: a `Debug` rendering on the
                        // wire couples the stream to a derive no schema
                        // governs, and disagreed with the same value as
                        // persisted on the step record (`"Error"` vs
                        // `"error"`). FLOW_SCHEMA 1.40.0 documents the
                        // vocabulary; `NodeStatus::as_str` owns it.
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
                    for task in &grown_tasks {
                        if let Err(e) = crew::lifecycle::save_task(&mission_id, task) {
                            eprintln!(
                                "{}",
                                style::dim(&format!("mission launch: grown task persist warning: {e:#}"))
                            );
                        }
                    }
                    for step in grown_steps.values() {
                        if let Err(e) = crew::lifecycle::save_step(&mission_id, &real_phase_id, step) {
                            eprintln!(
                                "{}",
                                style::dim(&format!("mission launch: grown step persist warning: {e:#}"))
                            );
                        }
                    }
                    // (#2300) The phase record names the tasks it owns.
                    // The mint already wrote this phase's declared task ids
                    // (see `write_phase_task_ids` at the mint), so growth
                    // APPENDS — the field then reads the same on this
                    // launcher as it did on the retired crawl launcher,
                    // which builds `task_ids` per group and saves the phase
                    // (the one launcher that has always written it). #2301
                    // folds the two into one path; the field has to mean
                    // the same thing on both before that can happen.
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

        // Then this phase's statically-declared tasks, moved out of the
        // mint-time map into the cumulative one the scheduler runs.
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

        // (#2310 fix-loop C1 / S4-2) PHASE ENTRY: run the #2350 cascade over
        // the whole minted graph so far, now that THIS phase's tasks are
        // visible in `tasks_by_id`. `run_step_graph`'s own in-pass cascade
        // (`apply_step_terminal` -> `cascade_abandon`) can only reach tasks
        // the map held at the time the failure landed, which since #2300 is
        // "the phases entered so far" — so a dependent in a LATER phase was
        // never reached, and both halves of the `run_on` contract went inert
        // across every phase boundary. The rule stays in the scheduler; this
        // is only the moment it is applied. See
        // `crew::scheduler::cascade_dead_dependents`.
        crew::scheduler::cascade_dead_dependents(&tasks_by_id, &mut steps, &mut |step| {
            persist_step_for_phase(&mission_id, &tasks_by_id, step);
        });

        let phase_has_work = steps.values().any(|s| {
            s.status == crew::types::NodeStatus::Planned
                && tasks_by_id.get(&s.task_id).is_some_and(|t| t.phase_id == real_phase_id)
        });
        if !phase_has_work {
            // (#2300) A phase that declared a `grow` template and grew
            // NOTHING has no steps at all, and phases only ever open and
            // close through `lazy_start_phase_for_step`/
            // `lazy_close_prior_phases`, which are driven BY a step. So
            // such a phase would sit `Planned` for the whole run and get
            // swept to `Abandoned` by the #1504 backstop at finalize —
            // printing a reconcile warning and recording a lie, because
            // nothing failed: the plan planned nothing. Start and complete
            // it explicitly here instead. Scoped to phases that actually
            // declared growth: a freeform phase with no tasks in the
            // document is a different thing (the operator works it by
            // hand) and keeps its existing behavior untouched.
            if phase.tasks.iter().any(|t| t.grow.is_some()) {
                // (#2310 P4c-2b PR #2357 round-2 review item 3) A phase
                // whose grow template(s) all found zero items closes
                // `Complete` (nothing failed); a phase where AT LEAST ONE
                // template grew zero because its producer ERRORED closes
                // `Abandoned` instead — the board must not say "nothing
                // failed" about a phase that never even got to run.
                close_grown_nothing_phase(
                    &mission_id,
                    &real_phase_id,
                    &phase_order,
                    &mut started_phases,
                    &mut closed_phases,
                    phase_producer_errored,
                );
            }
            // Nothing to run in this phase — skip the scheduler setup
            // rather than spinning an empty wave.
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
        // Every record this run's `run_step_graph` call produces already
        // carries this run: the scheduler and every step kind mint their
        // sessions in the `run` handed to it.
        &mut |record| {
            // `flow::record` directly, not `bookend.emit_now`: the bookend
            // is not reachable from inside this closure, and both write to
            // the same sink.
            let _ = flow::record(record);
        },
        &mut |step| {
            let phase_id = tasks_by_id
                .get(&step.task_id)
                .map(|t| t.phase_id.as_str())
                .unwrap_or_default();
            // (#1632) Without this the GENERIC launcher — every non-review
            // config, including coder-phase and any hand-written config
            // — started phases and never closed them, so its board row read
            // `0/N` for the whole run and then jumped to `N/N`. Exactly the
            // #1620 defect, fixed there for the review launcher only.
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
        // (#3074) A pass that returned `Ok` while a signal was observed (the
        // scheduler starts no wave after one, and an interrupted step is only
        // Degraded) is still an interrupted run: it ends here, so no later
        // phase starts, and closes through the error path below rather than
        // as a completed one.
        graph_result = fail_if_interrupted(graph_result);
        if graph_result.is_err() {
            break;
        }

        // (#2310 fix-loop C2 / S4-1) PHASE EXIT: this phase's scheduler pass
        // has returned, so any step of it still `Planned` can never run —
        // its own task errored (its later steps are stranded by
        // `step_is_ready`'s intra-task rule, deliberately outside the
        // cascade's domain) or its dependency chain holds a status its
        // `run_on` refuses. Roll them to `Abandoned` HERE, in memory and on
        // disk together, so the phase-close rule below judges a fully
        // terminal phase and the end-of-run bulk save can no longer write a
        // stale `Planned` back over it.
        let phase_task_ids: Vec<String> = tasks_by_id
            .values()
            .filter(|t| t.phase_id == real_phase_id)
            .map(|t| t.id.clone())
            .collect();
        crew::scheduler::abandon_stranded_steps(
            phase_task_ids,
            &tasks_by_id,
            &mut steps,
            &mut |step| persist_step_for_phase(&mission_id, &tasks_by_id, step),
        );
    }

    // (#2300) Growth happens long after the mint, so `graph-report.json`
    // (written at mint time, #2299) is loaded, appended to and saved —
    // never rewritten from the prune report, which would drop anything a
    // concurrent writer added.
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

    // (#1406, F4) A scheduler-level `Err` mid-run would otherwise `?`-return
    // here with NO finalize, stranding the mission Active with `Running`
    // phases + steps forever. Reconcile the stranded steps and drive the
    // mission to a terminal Error status BEFORE propagating the failure.
    // The failure is still surfaced to the caller (loud, non-zero exit); the
    // mission board just no longer lies about a dead run being active.
    // (#3074) A signal that landed after the last pass returned (so no pass
    // observed it) is still an interrupted run: it closes through this error
    // path, never as `run.complete`.
    wait_for_late_signal_probe();
    graph_result = fail_if_interrupted(graph_result);
    if let Err(e) = graph_result {
        // (#1877) Explicit close, not the Drop backstop — a scheduler
        // error is a KNOWN outcome with real error text worth carrying,
        // same as `with_dispatch_bookends`'s own `Err` arm. (#2131) Now
        // routed through `guard.close` so the `LaunchFinalizeGuard`
        // armed above disarms here too — this call already wrote the
        // SAME terminal record `Drop`'s abort writer would have, so this
        // is the intentional, informative path, not the fallback.
        guard.close(|| {
            reconcile_and_finalize_on_error_with_loss(
                &mission_id,
                config,
                &real_phase_ids,
                &tasks,
                &mut steps,
                &e,
                RunLoss { degraded: degraded_steps.len(), growth },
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
        // (#1685 QA MUST-FIX 2) A scheduler-level failure is still "the
        // operator's session tried to act as them" — audit-worthy on its
        // own (see `acp_panel::emit_cmd_audit`'s doc on why a failed
        // attempt is never silently dropped from the trail).
        emit_launch_cmd_audit(config, &collected, &run, gate_confirmed.get(), false);
        // (#2131) The terminal record above is already durable — a no-op
        // unless a signal was actually observed, in which case this reaps
        // every child the watchdog above may not have caught yet and
        // exits with the conventional signal-terminated code.
        drop(mission_presence);
        crate::launch_guard::reap_and_exit_on_signal();
        return Err(e);
    }

    for task in &tasks {
        for step_id in &task.step_ids {
            if let Some(step) = steps.get(step_id) {
                if let Err(e) = crew::lifecycle::save_step(&mission_id, &task.phase_id, step) {
                    eprintln!("{}", style::dim(&format!("mission launch: step persist warning: {e:#}")));
                }
            }
        }
    }

    // (#1284 review round 1, must-fix 1) A coder-phase graph has GATE
    // semantics: stop at the operator sign-off gate — phase stays Running,
    // mission stays Active, NO finalize_mission. `mission finalize` finishes
    // the loop from here (#1463). See [`gate_outcome_reached_no_gate`] for the one
    // exception class (failure exits that never reached a reviewable gate).
    if let Some(handles) = &coder_handles {
        let outcome = coder_phase_gate_outcome(&mission_id, handles, &steps, &registry);
        if gate_outcome_reached_no_gate(&outcome) {
            let e = match &outcome {
                Err(e) => anyhow!("{e:#}"),
                _ => anyhow!("coder dispatch failed before a reviewable gate (exit 1)"),
            };
            // (#2131) Disarms `guard` — this is a KNOWN failure-before-gate
            // outcome with real error text, the same shape the scheduler-
            // error branch above uses.
            guard.close(|| {
                reconcile_and_finalize_on_error_with_loss(
                    &mission_id,
                    config,
                    &real_phase_ids,
                    &tasks,
                    &mut steps,
                    &e,
                    RunLoss { degraded: degraded_steps.len(), growth },
                )
            });
        } else {
            // (#2131) The gate WAS reached — the mission stays Active on
            // purpose (operator sign-off is still pending; `mission
            // finalize`/`mission abort` closes the loop later, per this
            // function's own doc above). Disarm without writing anything —
            // `Drop`'s abort writer must never abandon a mission that
            // reached its gate cleanly.
            guard.close(|| {});
        }
        // (#1685 QA MUST-FIX 2) `0` mirrors this function's own exit-code
        // doc above ("`0` — ... coder ran and QA came back clean/flags-only
        // ... gate banner printed"): the coder-phase path never actually
        // pairs with a `cmd` config in practice (the built-in verbs are
        // all `procedural.shell`-only), but the audit call is unconditional
        // here for the same reason `check_cmd` runs before `launch`
        // branches at all — the gate holds regardless of which graph shape
        // a `cmd` config happens to declare.
        let success = matches!(&outcome, Ok(code) if *code == 0);
        // (#1877, QA must-fix; extraction #1877 QA must-fix 3) Explicit
        // close on the coder branch's early return — a coder-phase run
        // doing real dispatch work needs a terminal record, not just the
        // Drop backstop. `success` still gates the command-gate AUDIT call
        // below — that one genuinely wants exit-code success, not
        // gate-reached; see `coder_branch_terminal_bookend`'s own doc for
        // why the bookend record itself keys on `reached_gate` instead.
        let (_reached_gate, record) = coder_branch_terminal_bookend(&outcome, config_id, &run);
        bookend.close("run", record);
        emit_launch_cmd_audit(config, &collected, &run, gate_confirmed.get(), success);
        // (#2131) A no-op unless a signal was actually observed — see the
        // scheduler-error branch above for what this does when one was.
        //
        // (#2131 review round 2, item 6) When a signal WAS observed AND
        // the gate was reached (the `else` branch just above — `guard`
        // disarmed WITHOUT writing anything), this still exits 130 with
        // the mission left `Active` — on purpose, not a gap. The gate
        // outcome is real, earned work (the operator's sign-off is
        // genuinely still pending, signal or no signal); reaping +
        // hard-exiting here does not un-earn it. `mission finalize` (or
        // `mission abort`) is how the operator closes the loop from
        // here regardless of whether THIS invocation ended by a signal
        // or by simply returning after printing the gate banner — same
        // as any other gated run.
        drop(mission_presence);
        crate::launch_guard::reap_and_exit_on_signal();
        return outcome;
    }

    // Gate-less generic graph (Tier-1-only kinds) — the standard
    // MissionEnvelope finalization applies: every run reaches a terminal
    // phase/mission status (Packet 2's own doctrine for gate-free work).
    let mut envelope = build_envelope(&mission_id, config, &real_phase_ids, &tasks, &steps, &degraded_steps, growth);
    // (#2678) Stamp the run's own wall-clock before finalization, so the
    // number that decides whether a CI job's `timeout-minutes` needs raising
    // rides the run's artifact instead of being inferred from workflow logs
    // nobody opens. Stamped at the CALL SITE rather than inside
    // `build_envelope` because only this path has a finished run to time: the
    // coder-phase branch returns above with the mission still `Active` at an
    // operator sign-off gate, where a duration would name nothing.
    envelope.wall_ms = Some(run_started.elapsed().as_millis() as u64);
    let status = envelope.status;
    // (#2301) A run's own numbers ride the `mission close` payload — the
    // home the retired crawl launcher used, kept for every generic graph
    // that ends in a summarizing step. See [`run_summary_payload`]. (#2310
    // P3) `?` — a config-authoring mistake in `outcome_from` (an unknown
    // task id) is a loud launch failure, not a silently-null close payload;
    // `guard`'s own Drop-based abort path records the mission as aborted,
    // same as any other pre-close `?` failure in this function.
    let close_payload = run_summary_payload(config, &real_phase_ids, &tasks, &steps)?;
    // (#2131) Disarms `guard` — the third and last known terminal point.
    guard.close(|| crew::envelope::finalize_mission_with_payload(&envelope, close_payload));

    print_run_summary(&mission_id, &steps, status, degraded_steps.len());

    use crew::envelope::MissionOutcomeStatus;
    // The exit code is derived from `status` ALONE: `build_envelope` already
    // folded the delivering task's failure and the wall-clock bound into
    // `MissionOutcomeStatus::decide`, so there is no second owner here.
    let exit_code = match status {
        MissionOutcomeStatus::Clean | MissionOutcomeStatus::Degraded => 0,
        // (#1881) `status` here is `build_envelope`'s OWN freshly-computed
        // value, never a deserialized one, so `Unknown` (a
        // deserialize-only forward-compat fallback) is unreachable in
        // practice. Kept exhaustive with a conservative failing exit code
        // rather than a wildcard, so a future caller that DOES pass a
        // loaded status here fails loudly instead of silently exiting 0.
        MissionOutcomeStatus::Degenerate | MissionOutcomeStatus::Error | MissionOutcomeStatus::Unknown => 1,
    };
    // (#1685 QA MUST-FIX 2) This is the branch the documented `pr-list` /
    // `pr-info` / `pr-approve` / `pr-merge` example verbs actually take —
    // every one of them is a Tier-1-only `procedural.shell`/`procedural.noop`
    // graph, so this is where a direct `darkmux mission launch pr-merge`
    // gets its audit record in practice.
    emit_launch_cmd_audit(config, &collected, &run, gate_confirmed.get(), exit_code == 0);
    // (#1877) Explicit close on the gate-less generic finish — the third
    // and last KNOWN exit this guard covers.
    bookend.close(
        "run",
        run_bookend_record(
            if exit_code == 0 { flow::Edge::Complete } else { flow::Edge::Error },
            config_id,
            &run,
            run_close_payload(status, exit_code == 0),
        ),
    );
    // (#2131) A no-op unless a signal was actually observed.
    drop(mission_presence);
    crate::launch_guard::reap_and_exit_on_signal();
    Ok(exit_code)
}

/// (#3074) A graph pass that returned `Ok` while a signal was observed is
/// still an interrupted run: it must close as an error, never as a completed
/// one. An `Err` passes through untouched.
fn fail_if_interrupted(
    result: Result<crew::scheduler::SchedulerReport>,
) -> Result<crew::scheduler::SchedulerReport> {
    let report = result?;
    crate::launch_guard::bail_if_operator_signal("mission launch observed a signal before finalizing")?;
    Ok(report)
}

/// Test seam for a signal that lands after the last step has returned and
/// before the run is closed. In a debug build, when
/// `DARKMUX_TEST_SIGNAL_AFTER_STEPS` names a path, write `ready` there and
/// wait until an operator signal is observed, or 30s. Compiled out of a
/// release binary (#3074): an environment variable must not be able to hold
/// a shipped launch or make it write to an arbitrary path.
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

/// (#2300) Expand every `grow` template a phase declares, from the output
/// an EARLIER phase's producing task already wrote.
///
/// Returns one triple per template: the provenance event, the real Tasks,
/// and the real Steps. A template that grows ZERO tasks still returns an
/// event (with an empty `minted`) — a plan that planned nothing is a
/// recorded outcome, never a silent no-op.
///
/// Every failure mode here is an `Err` naming the task AND the path, never
/// a panic and never a quiet zero: the producer never ran, produced no
/// output, named a path that isn't there, or wrote something that isn't
/// the JSON shape the template asked for.
/// (#2310 P4c-2b PR #2357 round-2 review item 3) A grow template that grew
/// ZERO copies because its `grow.from` producer step ended `Error`/
/// `Abandoned` — DISTINCT from a template that legitimately grew zero
/// copies because its producer found zero items to grow from (e.g. a plan
/// that matched nothing). Naming this separately is what lets the
/// `mission.grow` record's `reason` say `producer_errored` (never the
/// misleading `grew_nothing`) and lets the phase close `Abandoned` (never
/// `Complete`) — the board and the record both saying what happened,
/// instead of both saying "nothing failed" about a failure.
struct ProducerError {
    step_id: String,
    status: crew::types::NodeStatus,
}

type GrowthBatch = (
    crew::mission_config::grow::Grown,
    Vec<crew::types::Task>,
    BTreeMap<String, crew::types::Step>,
    Option<ProducerError>,
);

/// (#2595 review round 2, MUST FIX 1+2) `--timeout`'s RAW flag value —
/// `None` when the operator omitted it, `Some(n)` when they typed
/// `--timeout n` — stamped onto every grown `dispatch.unit` step's own
/// `config`. This is deliberately the un-collapsed `Option`, not `launch`'s
/// local `.unwrap_or(600)` value: `config.timeout_seconds` routes straight
/// into `DispatchOpts::timeout_override_seconds` (see `unit_step.rs`'s own
/// doc on that field), the ONE field `dispatch_internal::effective_
/// inactivity_timeout_seconds` reads to decide the dispatch's real
/// inactivity budget — a LIVE destination, unlike the coder step's own
/// stamp below (`register_coder_phase_kinds`, whose destination —
/// `DispatchOpts::timeout_seconds` — bounds only the tool-less single-call
/// paths a container-agentic coder dispatch never takes, so collapsing to a
/// plain `u32` there can never claw back anything real).
///
/// Growth (not `register_coder_phase_kinds`) is the right place for a
/// crawl/review unit specifically because a unit `Step` doesn't exist until
/// its phase boundary grows it (`grow_task` below) — there is no static
/// `Step.config` to stamp before then, the way there is for the coder step.
///
/// **The rule: `None` stamps NOTHING; `Some(n)` OVERWRITES unconditionally
/// — never "fill only if absent".** An earlier version of this function
/// collapsed the flag to a `u32` with `.unwrap_or(600)` before reaching
/// here, so an *omitted* flag was indistinguishable from a typed
/// `--timeout 600` and got stamped onto every grown unit regardless. Two
/// live consequences that fix undid: an operator's own `config.runtime.
/// inactivity_timeout_seconds` / `DARKMUX_INACTIVITY_TIMEOUT_SECONDS` was
/// silently overridden by the hardcoded 600 on every default `review`
/// launch (the mission type most likely to need a longer bound), and the
/// resulting dispatch's bounds block mislabeled its own provenance as
/// `"cli"` (`dispatch_internal::resolved_runtime_bounds`'s
/// `Some(n) => ... "source": "cli"` arm) even though no CLI flag was ever
/// typed. Threading the raw `Option` removes the false choice: an omitted
/// flag leaves `config.timeout_seconds` exactly as the template produced
/// it (absent stays absent, so the standing env/config/built-in resolution
/// decides and reports its own real tier); an explicit flag wins OUTRIGHT,
/// overwriting even a hand-authored per-rule `timeout_seconds` a task's
/// `grow.config` or static `config` already declared — the exact same
/// "CLI wins outright, not merely fills a gap" rule `effective_
/// inactivity_timeout_seconds` already applies one layer down for every
/// other `dispatch --timeout` call. A crawl-unit template that wants a
/// timeout an operator's `--timeout` can't clobber has no way to express
/// that today, same as any other `dispatch --timeout` caller — consistent,
/// not a regression.
fn stamp_unit_timeout(steps: &mut BTreeMap<String, crew::types::Step>, timeout_seconds: Option<u32>) {
    let Some(timeout_seconds) = timeout_seconds else {
        // No explicit --timeout: touch nothing. Leaving every grown unit's
        // config exactly as the template produced it is the fix itself —
        // see this function's own doc for what writing the collapsed
        // 600-default in this branch used to break.
        return;
    };
    for step in steps.values_mut() {
        if step.kind != darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND {
            continue;
        }
        // An explicit --timeout wins OUTRIGHT — overwrite even a
        // template-declared per-rule value. Never "fill only if absent":
        // that was the bug (see this function's own doc).
        let is_null = step.config.is_null();
        match step.config.as_object_mut() {
            Some(obj) => {
                obj.insert("timeout_seconds".to_string(), serde_json::json!(timeout_seconds));
            }
            None if is_null => {
                step.config = serde_json::json!({ "timeout_seconds": timeout_seconds });
            }
            // (#2595 review round 2, CONSIDER 7) `Step.config` is untyped
            // — a string/number/array/bool can reach here (nothing
            // upstream guarantees a dispatch.unit step's config is an object
            // or null). Leave it completely untouched rather than
            // clobbering whatever it held with `{"timeout_seconds": n}`:
            // the step's own parse (`UnitStepConfig::from_step`) fails
            // loudly naming the missing `plan`/`unit` fields, which is a
            // far better failure than silently destroying non-null,
            // non-object config data.
            None => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn grow_phase(
    phase: &mission_config::PhaseConfig,
    real_phase_id: &str,
    real_task_ids: &BTreeMap<String, Vec<String>>,
    tasks_by_id: &BTreeMap<String, crew::types::Task>,
    steps: &BTreeMap<String, crew::types::Step>,
    all_known: &[&str],
    declared_inputs: &std::collections::BTreeSet<String>,
    collected: &BTreeMap<String, serde_json::Value>,
    // The raw `--timeout`: see `stamp_unit_timeout`. Why: #2595.
    timeout_seconds: Option<u32>,
) -> Result<Vec<GrowthBatch>> {
    let grow = PhaseGrowth {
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
        let (last_step_id, last_step) = grow.producing_step(task_cfg, spec)?;
        if last_step.status != crew::types::NodeStatus::Complete {
            out.push(grow.zero_copies(task_cfg, spec, last_step_id, last_step.status));
            continue;
        }
        out.push(grow.copies(task_cfg, spec, last_step_id, last_step)?);
    }
    Ok(out)
}

/// [`grow_phase`]'s inputs, shared by every template in the phase.
struct PhaseGrowth<'a> {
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
    ) -> Result<(&'a String, &'a crew::types::Step)> {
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
        Ok((last_step_id, last_step))
    }

    /// An errored producer grows zero copies and the launch continues, so later phases still run. Why: #2310.
    fn zero_copies(
        &self,
        task_cfg: &mission_config::TaskConfig,
        spec: &mission_config::GrowSpec,
        last_step_id: &str,
        status: crew::types::NodeStatus,
    ) -> GrowthBatch {
        let reason = format!(
            "task `{}` grows from `{}`, whose last step `{last_step_id}` ended {:?}, not Complete — \
             growing zero copies from this template",
            task_cfg.id, spec.from, status
        );
        eprintln!("{}", style::warn(&format!("mission launch: {reason}")));
        (
            crew::mission_config::grow::Grown {
                phase: self.real_phase_id.to_string(),
                task_template: task_cfg.id.clone(),
                from: spec.from.clone(),
                // Always the producing step's id. Why: #2310.
                source: last_step_id.to_string(),
                items: 0,
                minted: Vec::new(),
            },
            Vec::new(),
            BTreeMap::new(),
            Some(ProducerError { step_id: last_step_id.to_string(), status }),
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

/// (#2300) Set a phase record's `task_ids` to exactly `ids`.
///
/// Warn-and-continue, never fatal: `task_ids` is a rendering convenience
/// (`mission status`, the graph lens), and every Task record on disk
/// already carries its own `phase_id`, so a failed write costs a nicety,
/// not correctness. #2300 added this so the field meant the same thing on
/// the generic path as on the crawl launcher, which had always written it;
/// #2301 retired that launcher, so this is now the only writer.
fn write_phase_task_ids(mission_id: &str, phase_id: &str, ids: Vec<String>) {
    let result = load_phase_for_brief(mission_id, phase_id).and_then(|mut phase| {
        phase.task_ids = ids;
        crew::lifecycle::save_phase(&phase)
    });
    if let Err(e) = result {
        eprintln!(
            "{}",
            style::dim(&format!("mission launch: phase `{phase_id}` task_ids warning: {e:#}"))
        );
    }
}

/// (#2300) Append grown task ids to a phase record's existing `task_ids`.
/// Growth happens after the mint wrote the declared ids, so this is an
/// append, and it dedups so a re-entered phase can't double-list a task.
fn append_phase_task_ids(mission_id: &str, phase_id: &str, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let existing = load_phase_for_brief(mission_id, phase_id).map(|p| p.task_ids).unwrap_or_default();
    let mut merged = existing;
    for id in ids {
        if !merged.iter().any(|e| e == id) {
            merged.push(id.clone());
        }
    }
    write_phase_task_ids(mission_id, phase_id, merged);
}

/// (#2300; extended #2310 P4c-2b PR #2357 round-2 review item 3) Explicitly
/// open and close a phase whose `grow` template(s) grew zero tasks, so its
/// record reads `Complete`/`Abandoned` honestly rather than being swept to
/// `Abandoned` (unconditionally, with a reconcile warning) by the #1504
/// finalize backstop.
///
/// A phase with no steps is invisible to `lazy_start_phase_for_step` and
/// `lazy_close_prior_phases` — both are driven by a step transition — so
/// without this the phase sits `Planned` all run. Two distinct outcomes
/// this now tells apart:
/// - `producer_errored: false` — every template's producer legitimately
///   found zero items (a plan that matched nothing). Nothing failed;
///   closes `Complete`, same as before this review round.
///   (the `grew_nothing` reason on the `mission.grow` record says exactly
///   that).
/// - `producer_errored: true` — AT LEAST ONE template's producer ended
///   `Error`/`Abandoned` (the `producer_errored` reason on that template's
///   own `mission.grow` record names the failed step). This phase never
///   got to run its real work; closing it `Complete` would say "nothing
///   failed" about a phase where something genuinely did. Closes
///   `Abandoned` instead.
///
/// Closing the prior phases first keeps the strictly-linear phase model
/// (#1341) intact: reaching this phase is still the evidence that the ones
/// before it are over, exactly as a first step transition would have been.
fn close_grown_nothing_phase(
    mission_id: &str,
    real_phase_id: &str,
    phase_order: &[String],
    started: &mut std::collections::HashSet<String>,
    closed: &mut std::collections::HashSet<String>,
    producer_errored: bool,
) {
    if !started.insert(real_phase_id.to_string()) {
        return;
    }
    lazy_close_prior_phases(mission_id, phase_order, real_phase_id, closed);
    // (#1507 MUST-FIX 2) `phase_start_for_reconcile`, NOT `phase_start` —
    // this Planned → Running → Complete/Abandoned idiom is a reconcile
    // stepping stone, not a re-liven. It has to succeed even when the
    // mission went terminal mid-flight (the door #1507's guard says it is
    // closing); `phase_start`'s guard would refuse the start and strand
    // this phase Planned forever, same regression as coder_phase.rs's
    // `teardown_and_terminate_phase`.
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

/// (#1959) `--dry-run`'s report: the resolved inputs, then the phase →
/// task → step structure `config.phases` declares — the SAME document
/// `interpret` would build a real graph from, just read and rendered
/// instead of minted.
fn print_dry_run_graph(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) {
    let report = dry_run_report(config, collected);
    print!("{report}");
    #[cfg(test)]
    LAST_DRY_RUN_REPORT.with(|r| *r.borrow_mut() = Some(report));
}

#[cfg(test)]
thread_local! {
    /// (#2513) The report [`print_dry_run_graph`] last printed on this
    /// thread, so an in-process test of a dry run can read the plan it
    /// printed. `launch` runs synchronously on the caller's thread.
    static LAST_DRY_RUN_REPORT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// (#2513) Take the report the last dry run on this thread printed, or
/// `None` when none printed since the last take.
#[cfg(test)]
pub(crate) fn take_last_dry_run_report() -> Option<String> {
    LAST_DRY_RUN_REPORT.with(|r| r.borrow_mut().take())
}

/// The full text [`print_dry_run_graph`] prints.
fn dry_run_report(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> String {
    format!(
        "darkmux mission launch {} --dry-run — nothing minted\n{}{}",
        config.id,
        dry_run_inputs_section(config, collected),
        dry_run_graph_section(config, &dry_run_role_overrides(config, collected))
    )
}

/// (#3634) The role each task will dispatch after this launch's overrides,
/// keyed by task id: the same [`build_launch_params`] a real launch applies,
/// so the dry run's graph shows the `role=` a real run would use.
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

/// The `resolved inputs:` section of a dry run's report.
fn dry_run_inputs_section(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> String {
    let mut out = String::from("resolved inputs:\n");
    if collected.is_empty() {
        out.push_str("  (none)\n");
    }
    for (k, v) in collected {
        let rendered = match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let launcher_supplied = config.inputs.iter().any(|i| i.is_launcher_supplied() && i.name == *k);
        let note = if launcher_supplied { " (example id: a real launch mints a fresh one)" } else { "" };
        out.push_str(&format!("  {k} = {rendered}{note}\n"));
    }
    out
}

/// The `graph:` section of a dry run's report.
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

/// One task's line in a dry run's graph, then a line per step. `role` is
/// this launch's override for the task, which wins over the document's.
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

/// Parse `--input <file.json>` (a flat object) and `--param key=value`
/// (repeatable; wins over the file) into one collected-inputs map.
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

/// The collected inputs' launch checks, before anything is minted: every
/// required input is present, and (review C5) the workspace spec an input
/// names passes the user-file gate. The plan steps read that spec only
/// after the mission is minted, so this is the launch's one look at it.
fn refuse_bad_inputs(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    let missing = missing_required_inputs(config, collected);
    if !missing.is_empty() {
        bail!("{}", missing_inputs_message(config, &missing));
    }
    refuse_non_string_inputs(config, collected)?;
    refuse_non_whole_numbers(config, collected)?;
    refuse_bad_workspace_specs(config, collected)
}

/// (#3074) An input declared `whole_number` takes digits and nothing else.
/// Refused at launch, a dry run included, so text that is not a number never
/// reaches the step that reads it.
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

/// The inputs a step's `workspace` names (`"workspace": "{{<input>}}"`, the
/// shape every plan step in a shipped config uses).
fn workspace_spec_inputs(config: &MissionConfig) -> std::collections::BTreeSet<String> {
    let steps = config.phases.iter().flat_map(|p| &p.tasks).flat_map(|t| &t.steps);
    steps
        .filter_map(|s| crew::step_config::workspace_of(&s.kind, &s.config))
        .filter_map(|v| v.strip_prefix("{{")?.strip_suffix("}}").map(|n| n.trim().to_string()))
        .collect()
}

/// (F8) Why the value of a workspace-spec input cannot be a spec file, when
/// it cannot: a plan step would fail on it only after the mission is minted
/// (`reading workspace spec ...: Is a directory`), so the launch, a dry run
/// included, names the input and what it wants. A blank value is left alone:
/// the plan step treats it as "no spec" and derives one from `github` +
/// `head_sha`.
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

/// (review C5, F8) The launch preflight's check of the workspace spec a
/// launch input names: it must be a spec file (see
/// [`workspace_spec_input_problem`]), and that file passes the same
/// unknown-key/wrong-type gate as every user file
/// (`darkmux_types::user_files`), refused before anything is minted. An input
/// that is unset is left to the plan step, which derives a spec.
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

/// (#2310 P4e) Fill every declared-but-unsupplied input that carries a
/// document `default` into `collected`.
///
/// **Supplied always wins**, including a supplied empty string: the
/// operator typing `--param mod_wait_seconds=` is a value, not an absence,
/// and silently replacing it with the document's default would be the
/// launcher substituting its judgment for the operator's.
///
/// An `ignored: true` input is never defaulted — the ignored-input warning
/// keys on `collected.contains_key`, so a default would make every launch
/// warn about an input the operator never typed.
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

/// Declared inputs (per [`MissionConfig::inputs`]) still missing from
/// `collected`, excluding `mission_id` (auto-supplied by the launcher — see
/// `launch`'s doc). Optional inputs (`required == Some(false)`) never
/// count as missing.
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

/// (#2386 MF3) The declared-inert WARN text for one name — extracted to a
/// pure function (mirrors `missing_inputs_message` above) so the wording is
/// unit-testable without needing to capture the `eprintln!` this feeds at
/// its one call site. `has_default` distinguishes a defaulted-only input
/// (the document's `default` landed in `collected`, the operator never
/// touched it) from one that is simply unset — the two get different
/// wording (see `mission_launch.rs::launch`'s own call site comment for
/// why).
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

/// Inputs the launcher itself supplies on every launch path, whatever a
/// config declares: the CLI's `--dry-run` and `--force` arrive as
/// `dry_run=true` / `force=true` params (`cmd_mission`).
const LAUNCHER_FLAGS: &[&str] = &["dry_run", "force"];

/// Whether `key` is an input this launch can consume: one the config
/// declares, a launcher flag, or `args` on a config that reads it (its graph
/// reads the panel's argument text, `mission_config::takes_panel_args`, or
/// its `cmd` audit record takes the PR from it, `emit_launch_cmd_audit`).
fn is_consumable_input(config: &MissionConfig, key: &str) -> bool {
    config.inputs.iter().any(|i| i.name == key)
        || LAUNCHER_FLAGS.contains(&key)
        || (key == "args" && (mission_config::takes_panel_args(config) || config.cmd.is_some()))
}

/// Refuse a supplied input the config does not declare (contract 9: a value
/// no entry point can consume is refused, never carried along with a
/// warning). The value used to ride into the resolved inputs while the input
/// it was meant for kept its document default, so a misspelled
/// `--param rulez=<csv>` ran the full default rule set. Each refused key
/// names its closest declared input (the one suggester,
/// `darkmux_types::user_files::closest`), and the refusal lists every
/// declared input. Shared by `mission launch` and the editor panel, which
/// both resolve through [`resolve_inputs`].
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

/// One refused key: `` input `<key>` is not declared by config "<id>"; the closest is `<name>` ``.
fn undeclared_input_line(config: &MissionConfig, key: &str) -> String {
    let hint = darkmux_types::user_files::closest(key, config.inputs.iter().map(|i| i.name.as_str()))
        .map(|near| format!("; the closest is `{near}`"))
        .unwrap_or_default();
    format!("input `{key}` is not declared by config \"{}\"{hint}", config.id)
}

/// The config's declared inputs, as a refusal lists them.
fn declared_inputs_line(config: &MissionConfig) -> String {
    if config.inputs.is_empty() {
        return format!("Config \"{}\" declares no inputs.", config.id);
    }
    let names: Vec<String> = config.inputs.iter().map(|i| format!("`{}`", i.name)).collect();
    format!("Declared inputs: {}.", names.join(", "))
}

/// The inputs the launcher reads itself, as text (`as_str`). A value of any
/// other JSON type reads as absent there, so it is refused instead
/// ([`refuse_non_string_inputs`]).
const LAUNCHER_STRING_INPUTS: &[&str] =
    &["args", "base", "branch", "image", "mod_seat_profile", "profiles", "role", "rules", "workdir"];

/// (#3635) Refuse a non-string value for an input the launcher reads as
/// text. An `--input` file can carry any JSON type, and `as_str()` reads an
/// array or a number as `None`, so `{"rules": ["x"]}` used to mean "no
/// selection" and plan every rule. The refusal names the input, the JSON
/// type it got and the shape it takes, never the value (it may be a pasted
/// credential).
fn refuse_non_string_inputs(config: &MissionConfig, collected: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    for name in LAUNCHER_STRING_INPUTS {
        let Some(value) = collected.get(*name).filter(|v| !v.is_string()) else { continue };
        bail!(
            "mission launch: config \"{}\": input `{name}` takes {}, got {}. Nothing was minted.",
            config.id,
            string_input_shape(name),
            json_type_phrase(value)
        );
    }
    Ok(())
}

/// The shape a launcher-read text input takes, as a refusal names it.
fn string_input_shape(name: &str) -> &'static str {
    match name {
        "rules" => "a string: a comma-separated list of rule ids (for example `\"test-gap,swallowed-error\"`)",
        _ => "a string",
    }
}

/// `a JSON array`, `a JSON number`, and so on.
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

/// The launch inputs that name something (a profile, a role), checked
/// against what exists before the `--dry-run` short-circuit and before
/// anything mints.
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

/// (#3634) A coder-phase graph's `role=` override must name a role darkmux
/// can dispatch. An unknown one used to dry-run green, with the graph still
/// showing the document's own role, and nothing checked it before a real
/// launch minted the mission. Only a graph using the coder-phase step kinds
/// reads `role` ([`build_launch_params`]).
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

/// (#2310 P4f review, CONSIDER 3) `mod_seat_profile` names the profile
/// `review`'s optional endpoint create-mod seat dispatches to. A name that
/// matches NO defined profile does not fail on its own: it silently becomes
/// the machine's `default_profile`, because
/// `ProfileRegistry::resolve_active` falls back by design. That is a silent
/// substitution of the operator's stated intent (#44), worth more here than
/// elsewhere because the whole POINT of this input is that the seat is a
/// different TIER: the failure is invisible in the graph, in the records,
/// and in the delivered review. Keyed on the input NAME, so any config
/// declaring `mod_seat_profile` gets the same check. The refusal names the
/// closest defined profile (#3634) and lists them all.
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

/// (#1503) Mint a fresh, UNIQUE run id for one `mission launch` call — never
/// derived from inputs. Two launches of the same config with the same
/// inputs are two DIFFERENT runs (AI work is non-deterministic); collapsing
/// them onto one id was the category error #1503 fixes (the old
/// `derive_mission_id`'s deterministic hash-of-inputs id, which made a
/// relaunch collide with — and reopen — its own prior run).
///
/// Shape mirrors the lab harness's own `run_id` convention
/// (`crates/darkmux-lab/src/lab/run.rs`: `<workload>-<profile>-<unix-secs>-
/// <index>`) for mission↔lab consistency: `<config-id>-<unix-secs>-<6-hex
/// token>`. The lab convention's own disambiguator is a batch-loop index
/// (`--repeat N`); `mission launch` has no such loop, so the token here is a
/// blake3 digest over (nanosecond time, pid, an in-process atomic counter)
/// instead — robustly unique even for two launches within the same
/// wall-clock second (the lab scheme is itself only second-granular).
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

/// (#1503) The spec fingerprint — what USED to be the mission id itself,
/// now demoted to `Mission.spec.inputs_fingerprint`, a grouping key rather
/// than identity. Blake3 over the canonical (BTreeMap-sorted) JSON of the
/// OPERATOR-SUPPLIED inputs (never including `mission_id`, which the
/// launcher supplies separately — hashing it in would be circular): the
/// SAME inputs against the SAME config always fingerprint identically (so
/// those runs group for corpus analysis), while different inputs
/// fingerprint differently.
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

/// One Phase JSON literal, minted for every declared phase at launch.
/// `display_name` (#1398) is `PhaseConfig::display_name` verbatim — `None`
/// on a config that doesn't set one, which every renderer falls back to
/// `id` for (never `description`).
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

/// Pure, no-I/O derivation of the doc phase id → real (composed) phase id
/// map (`<mission_id>-<doc_id>`). Extracted from
/// [`ensure_mission_and_phases_with_provenance`] (#1417) so a caller can
/// compute the SAME map — and validate/consume it — before minting the
/// Mission the map would otherwise only be available after. Both this
/// function and the mint below derive it identically from `mission_id` +
/// `config.phases`, so precomputing here never drifts from what the mint
/// itself would produce.
pub(crate) fn derive_phase_ids(mission_id: &str, config: &MissionConfig) -> BTreeMap<String, String> {
    config.phases.iter().map(|p| (p.id.clone(), format!("{mission_id}-{}", p.id))).collect()
}

/// (#2299) The same mint, with an optional payload for the `mission start`
/// record — the config launcher passes its prune report (`graph`) here so
/// the record says what the config declared and what was minted.
pub(crate) fn ensure_mission_and_phases_with_provenance_and_start_payload(
    mission_id: &str,
    config: &MissionConfig,
    description: Option<&str>,
    spec: Option<MissionSpec>,
    start_payload: Option<serde_json::Value>,
) -> Result<BTreeMap<String, String>> {
    let real_phase_ids: BTreeMap<String, String> = derive_phase_ids(mission_id, config);

    let mission_path = crew::lifecycle::mission_path(mission_id);
    if let Some(parent) = mission_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // (#3074) Atomic claim with create_new(true) (O_EXCL) prevents two launches
    // racing on the same id from both passing an exists() check.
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
        // (must-fix 2) The config's `source_input` (the operator's verbatim
        // words, #815) and `ticket` (#816) ride onto the mission record.
        source_input: config.source_input.clone(),
        ticket: config.ticket.clone(),
        spec,
        // (#1810) Stamped once at mint time so `/runs` has a durable
        // machine to read even after this mission ages out of the
        // RUNS_FLOW_SCAN_WINDOW_DAYS-bounded flow join.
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

/// (#3087 review) Persist the mission over the zero-byte claim file. When the
/// save fails, remove the claim: left behind, it is an empty `mission.json`
/// that `reconcile_mint_failure`'s `exists()` guard would mistake for a minted
/// mission, and a retry would read it as an id collision.
fn save_claimed_mission(mission_path: &Path, save: impl FnOnce() -> Result<()>) -> Result<()> {
    save().context("persisting mission.json").inspect_err(|_| {
        let _ = std::fs::remove_file(mission_path);
    })
}

/// Build the [`LaunchParams`] `mission_config::interpret` needs: every
/// phase's composed real id (generic, always safe), plus the
/// role/workdir/image/description overrides `collected` supplies for a
/// coder-phase-shaped graph. A graph that uses none of the coder-phase kinds
/// gets no task_overrides (pure pass-through of its own document defaults).
///
/// (#1549) Routed STRUCTURALLY — by which tasks declare the coder-phase step
/// kinds — not by `config.id == "coder-phase"` and not by the literal task
/// ids `build-coder`/`build-verify`. Both literals were live bugs, because
/// EXECUTION already routes structurally (`config_uses_coder_phase_kinds`):
/// a copied config under any other id ran correctly but skipped this block,
/// so its `Task.workdir` was never persisted — and `resolve_run_workdir`
/// (`src/coder_phase.rs`) then falls back to the DERIVED worktree path,
/// pointing `mission finalize`/`mission abort` at the wrong directory. That
/// function exists precisely "so finalize/abort target the ACTUAL worktree
/// even when the operator launched into a non-default location," which the
/// id gate silently broke for every config not literally named
/// `coder-phase`. Same treatment review's own id gate got in #1538.
/// (#2301) The LAST phase's last step output, when it is a JSON OBJECT —
/// the run's own summary, promoted to the `mission close` record's
/// payload. (#2310 P3) `config.outcome_from`, when set, OVERRIDES the
/// positional rule: it names a document task id directly, and THAT task's
/// last step becomes the promoted candidate instead of "the last phase's
/// last task" — `review.json` names `review-synthesis-task` so the review
/// mission's close payload is the final envelope (`review.rs`'s
/// `ReviewEnvelope`), not whatever task happens to be graph-positionally
/// last (the `report` task's own render step, once the review render step
/// step lands after synthesis).
///
/// Deliberately positional-by-DEFAULT rather than keyed on a step KIND: the
/// rule a config author can rely on absent `outcome_from` is "end your graph
/// with a step that outputs your run's summary", which composes with any
/// kind. A last step that outputs nothing, or outputs something that is not
/// a JSON object (a path, a branch name, a shell command's stdout),
/// contributes no payload — exactly the pre-#2301 behavior for every config
/// that has one, and unchanged for every config that never sets
/// `outcome_from`.
///
/// An `outcome_from` naming a task id this config's `phases` never declares
/// AT ALL (a typo) — or one that resolves to zero real tasks by construction
/// (a `grow`-templated task, never itself minted) — is a loud, named `Err`:
/// a config author who explicitly names a task deserves the mistake surfaced
/// at launch, not a close payload silently drawn from the wrong step (see
/// [`MissionConfig::outcome_from`]'s own doc).
///
/// (#2345 CONSIDER-2, round 2) **A disabled `outcome_from` target is ALSO a
/// loud `Err` here, not `Ok(None)`.** This function's own earlier revision
/// treated a task pruned dynamically (`enabled: false` on the task or its
/// phase) as "a legitimate runtime shape, not a config mistake" — that was
/// wrong: `real_task_ids` (called below) does NOT check `enabled` at all,
/// so a disabled task's real id still resolves cleanly, `tasks.iter()
/// .find(...)` then finds nothing (the task was pruned before minting), and
/// the whole call silently fell through to `Ok(None)` — a null close
/// payload with no explanation anywhere. `MissionConfig::validate` now
/// refuses this at validate/launch time (the primary defense — the mistake
/// never reaches a real run), so reaching this branch here means either a
/// caller skipped `validate` or a document was hand-edited after launch;
/// either way this is the BACKSTOP, and a backstop that stays silent isn't
/// one. The `None` (positional-default) branch is UNCHANGED — a config
/// that never sets `outcome_from` still silently gets `Ok(None)` for every
/// other "nothing to promote" reason (no last step, incomplete, non-object
/// output), because there is no operator-named task to have failed.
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

/// (#2310 P3, extracted for fix-loop C5) The task whose last step carries
/// THIS run's outcome: `config.outcome_from` when set (the operator-named
/// delivery/report task), else the positional default — the last phase's
/// last task. `Ok(None)` means there is nothing to promote and nothing to
/// judge (a config with no tasks in its last phase); the `Err` arms are
/// [`run_summary_payload`]'s own documented config-authoring failures,
/// unchanged.
///
/// Two consumers, one resolution: `run_summary_payload` reads this task's
/// OUTPUT for the `mission close` payload, and `launch`'s exit-code match
/// reads its STATUS (#2310 fix-loop C5 / S4-C1) — a run whose delivery task
/// itself failed must not exit 0 just because earlier steps completed.
fn outcome_task<'a>(
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    tasks: &'a [crew::types::Task],
) -> Result<Option<&'a crew::types::Task>> {
    let task: Option<&crew::types::Task> = match &config.outcome_from {
        Some(doc_task_id) => {
            // A minimal `LaunchParams` — `real_task_ids` reads only
            // `phase_ids` to compose a document task id into its real one
            // (see that function's own doc); the task/step overrides this
            // struct also carries never affect id composition.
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
                // (#2345 CONSIDER-2) `real_task_ids` resolved a real id
                // (this is NOT the "unknown task id" case above), but no
                // minted `Task` carries it — the declared task exists in
                // the document but was pruned before minting (disabled, on
                // itself or its phase). `MissionConfig::validate` refuses
                // this before a mission ever mints; this is the backstop
                // for whatever reaches it anyway.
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

/// (#2310 fix-loop C5 / S4-C1) Did THIS run's delivering task — the one
/// [`outcome_task`] resolves — end dead (`Error`, or cascade-`Abandoned`)?
///
/// A run that delivered nothing is not a success, however much work
/// happened upstream. `build_envelope`'s run-level status is a per-STEP
/// aggregate (some completed + some errored => `Degraded` => exit 0), which
/// is the honest verdict for a partially-constrained run — but it cannot
/// tell "the report shipped, minus three findings" from "the report step
/// itself failed and nothing shipped at all". The delivering task's own
/// terminal status is what separates them, and it is the thing a workflow
/// consumer (a CI job, `gh workflow run`) actually keys on.
///
/// **Scoped to an EXPLICIT `outcome_from`**, never to [`outcome_task`]'s
/// positional fallback. `outcome_from` is a config author naming "this
/// task is what this run delivers"; the positional "last phase's last
/// task" rule is only a convenience guess about where a summary usually
/// sits, and a run with two independent sibling tasks in its final phase
/// has no delivery semantics at all — one of them merely sorts last.
/// Reading that guess as a delivery verdict would flip the exit code of
/// every `Degraded` panel-style run, which #1893 pins at `0` and rightly
/// so: a partially-constrained run is not a failed one. Declaring
/// `outcome_from` is how a config opts into the stricter rule.
///
/// Best-effort: an unresolvable `outcome_from` is already a loud `Err` at
/// `run_summary_payload`, so this returns `false` rather than raising the
/// same failure twice.
///
/// (#2310 fix-loop C2 / C2-4) **Who subscribes.** `review.json` declares
/// `outcome_from: "deliver"` — a review that never shipped is a failed run,
/// and the CI job that launches it keys on the exit code. `crawl.json`
/// deliberately does NOT: its `summary` task TOTALS a run rather than
/// delivering one, so an errored summary is a lost tally, not a missing
/// deliverable, and exiting 1 for it would misreport the crawl. The
/// distinction is the config author's to make, which is exactly why this
/// rule reads an explicit declaration instead of the positional guess.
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
    statuses.iter().any(|s| matches!(s, NodeStatus::Error | NodeStatus::Abandoned))
}

/// (#2301, extracted #2310 P3) A typed output rides in a
/// `step_output::Output` envelope (`{"kind": ..., "body": {...}, ...}`) —
/// the payload readers want is the BODY, not the wrapper. An unwrapped
/// object passes through as-is (the pre-wrapper shape); anything that isn't
/// a JSON object contributes nothing.
///
/// **Was shared with the now-deleted dedicated review launcher**
/// (#2310 P3) — the review launcher's own close-payload promotion. That
/// caller never walked a persisted `Step.output` string the way
/// [`run_summary_payload`] does (the bespoke launcher's `dispatch_worker`
/// thread boundary dropped `tasks`/`steps` after persisting them, keeping
/// only the finished `ReviewEnvelope`); it called this SAME unwrap on
/// `serde_json::to_value(&env)` instead. That caller is gone (#2310 P4d),
/// but this unwrap stays for the generic path's own consumers.
///
/// (#2345 I1) **Provably identical ONLY on a CLEAN run** — the case above
/// actually describes: when `review-synthesis-task` reaches
/// `NodeStatus::Complete`, its only step wraps EXACTLY `env` as its
/// `Output` body (`ReviewSynthesisStepKind::run_streaming`'s
/// `Output::wrap(REVIEW_ENVELOPE_OUTPUT_KIND, env, producer)`), so
/// unwrapping that persisted step's output through this same function
/// yields the identical JSON `env` already round-trips to. **The two
/// launchers DIVERGE on an ERRORED run**, where `review-synthesis-task`
/// never completes: `run_summary_payload`'s own `step.status !=
/// NodeStatus::Complete` gate (a few lines up) makes it promote `None` —
/// the generic launcher's honest "nothing to promote" for a task that
/// never finished. The bespoke `finalize_review_mission` has no such gate:
/// it always promotes whatever `Result<ReviewEnvelope>` it was handed,
/// which on an errored run is the FALLBACK envelope `run_review_graph`
/// built from whichever typed step outputs completed before the failure
/// (see that function's own `fallback_env`/`fold_review_outputs_into_
/// envelope` doc) — a real, useful payload, but not literally
/// `review-synthesis-task`'s own output, since that task never ran. So
/// "reusing the function keeps the two launchers from drifting" is true
/// for the UNWRAP RULE (#2310 P3's own review gate: "one function, not a
/// copy"); it does not mean the two launchers promote the same VALUE on
/// every run outcome.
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

/// (#2301) The rule id a task is FOR — the `rule` key on any of its step
/// configs. A task with no such key (the crawl's own `summary`, and every
/// task in every other config) belongs to no rule and is never deselected.
fn task_declares_rule(task: &mission_config::TaskConfig) -> Option<String> {
    task.steps.iter().find_map(|s| crew::step_config::crawl_identity(&s.kind, &s.config).rule)
}

/// (#2301) The set `--param rules=<csv>` names, or `None` when the operator
/// named none (every enabled task runs). An explicitly EMPTY value selects
/// nothing — the operator's own honest no-op, the same reading `--param
/// limit=0` had — rather than silently meaning "all".
fn rule_selection(
    collected: &BTreeMap<String, serde_json::Value>,
) -> Option<std::collections::BTreeSet<String>> {
    let csv = collected.get("rules").and_then(|v| v.as_str())?;
    Some(csv.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
}

/// The document this launch mints from: `enabled: false` pruned, and, when
/// `--param rules=` is set, every rule task it does not name. A named rule
/// no task declares is refused ([`check_rules_declared`]) rather than
/// pruning the rest silently.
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

/// (#3631) Refuse a `--param rules=` name that no task in the declared
/// document (disabled tasks included) is for. Without this, the name
/// matches nothing, every rule task is pruned as `not_selected`, and the
/// launch plans no rule at all while exiting 0. Each unknown name is listed
/// with its closest declared rule (the one suggester,
/// `darkmux_types::user_files::closest`).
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

/// One refused name: `` `<name>` is not declared; the closest is `<rule>` ``.
fn unknown_rule_line(name: &str, declared: &std::collections::BTreeSet<String>) -> String {
    let hint = darkmux_types::user_files::closest(name, declared.iter().map(String::as_str))
        .map(|c| format!("; the closest is `{c}`"))
        .unwrap_or_default();
    format!("  `{name}` is not declared{hint}")
}

/// The declared rules as a refusal lists them, or `(none)`.
fn declared_rules_list(declared: &std::collections::BTreeSet<String>) -> String {
    if declared.is_empty() {
        return "(none)".to_string();
    }
    declared.iter().map(|d| format!("`{d}`")).collect::<Vec<_>>().join(", ")
}

// (#2310 P4c-2 item 0) `crawl_plan_step_overrides` + `param_as_u64`, which
// used to hand-substitute `{{workspace}}` and inject `sizing`/`no_fetch`
// into every `crawl.plan` step, are RETIRED — `mission_config::interpret`
// now substitutes every declared `{{<input-id>}}` placeholder generically
// (see `LaunchParams::input_values`), and `crawl.json`'s `plan-<rule>-step`
// configs carry `sizing`/`no_fetch` placeholders of their own so those
// knobs still reach `crawl.plan` (`PlanStepConfig::from_step` now parses
// them leniently — string-or-typed — the same convention `bool_param`/the
// CLI param layer already uses, since a `--param` value always arrives as
// a JSON string).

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
        // The tasks are identified by what they DO (their step kinds), so a
        // renamed task in a copied config still receives its overrides.
        let coder_task = task_id_declaring_step_kind(config, "mission.coder");
        let verify_task = task_id_declaring_step_kind(config, "mission.verify");
        // (#3457) The worktree task records the branch it creates, so
        // finalize/abort delete that name and never read it back from the
        // worktree's HEAD, which the run could repoint.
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
        // (#2310 P4c-2 item 0) The old `crawl_plan_step_overrides` (deleted)
        // only ever substituted `{{workspace}}`, and only into `crawl.plan`
        // steps — `review.json`'s `plan.sites` steps never got their
        // `{{workspace}}`/`{{diff_file}}`/etc placeholders resolved on a
        // real launch (P4c-1's BLOCKER). `mission_config::interpret` now
        // substitutes every declared input generically, from
        // `input_values` below.
        step_config_overrides: BTreeMap::new(),
        input_values: collected.clone(),
    }
}

/// (#1549) The id of the first task whose graph declares a step of `kind`.
/// Lets [`build_launch_params`] attach its overrides to what a task DOES
/// rather than to what it — or its config — is NAMED, so a copied config
/// with renamed tasks still gets its `workdir`/`role`/`image` persisted onto
/// the right `Task` records.
fn task_id_declaring_step_kind(config: &MissionConfig, kind: &str) -> Option<String> {
    config
        .phases
        .iter()
        .flat_map(|p| p.tasks.iter())
        .find(|t| t.steps.iter().any(|s| s.kind == kind))
        .map(|t| t.id.clone())
}

/// True when any step in the config's graph names one of the coder-phase
/// Tier 3 kinds — checked BEFORE minting (#1284 review round 1, consider
/// 11) so a config that can't possibly execute doesn't litter a
/// half-launched instance.
fn config_uses_coder_phase_kinds(config: &MissionConfig) -> bool {
    config.phases.iter().any(|p| {
        p.tasks
            .iter()
            .any(|t| t.steps.iter().any(|s| CODER_PHASE_TIER3_KINDS.contains(&s.kind.as_str())))
    })
}

/// Pre-mint check (#1284 review round 1, consider 11): a graph using the
/// coder-phase kinds needs `workdir`/`branch`/`base` to execute. The
/// built-in `coder-phase` config declares them required (so the generic
/// missing-inputs gate fires first); this catches a USER-authored config
/// that uses `mission.*` kinds without declaring those inputs — before
/// anything lands on disk.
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
    Ok(())
}

/// Handles `register_coder_phase_kinds` keeps back for the post-scheduler
/// gate decision (#1284 review round 1, must-fix 1a): the two result slots
/// the step kinds populate (the generic `StepOutcome.output: String`
/// contract can't carry the rich verdict/verifier detail), plus the
/// launch-resolved identifiers the gate banners print.
///
/// (#1530 Packets 2/3b-1) `coder_slot`/`verify_slot`/`context` are the SAME
/// `Arc`s `launch` seeds onto the run-scoped `ArtifactBus` (`coder_phase::
/// CODER_RESULT_ARTIFACT`/`CODER_VERIFY_RESULT_ARTIFACT`/
/// `CODER_CONTEXT_ARTIFACT`) before calling `run_step_graph` —
/// `MissionWorktreeStepKind`/`MissionCoderStepKind`/`MissionVerifyStepKind`
/// read/write them via `StepRunCtx::artifact` inside `run_streaming` (and,
/// for `context`, `seat()` too), and this struct's fields are simply
/// the caller's own clone of that hand-off, read directly (no bus access
/// needed post-run — `run_step_graph` exposes none; see `coder_phase.rs`'s
/// artifact-name doc for the full reasoning). `coder_slot`/`verify_slot`'s
/// TYPES/NAMES are unchanged from the pre-#1530-Packet-2 bespoke-slot shape;
/// `context` is new in Packet 3b-1 — the three kinds no longer hold
/// `workdir`/`branch`/`real_phase_id`/`role` etc. as constructor fields, so
/// nothing else keeps that data alive for `launch`'s `seed_artifacts` call
/// except this handle.
pub(crate) struct CoderPhaseHandles {
    coder_slot: Arc<Mutex<Option<coder_phase::CoderStepResult>>>,
    verify_slot: Arc<Mutex<Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>>>,
    context: Arc<coder_phase::CoderPhaseContext>,
    workdir: std::path::PathBuf,
    branch: String,
    real_phase_id: String,
    /// The phase's coder-run session (`SessionId::phase`).
    session: SessionId,
}

/// Register `coder_phase.rs`'s three `coder-phase` Tier 3 kinds
/// (`mission.worktree`/`mission.coder`/`mission.verify`) onto `registry` —
/// the KIND-REGISTRATION half of what was, before #1530 ("one global
/// step-kind registry"), inlined directly into [`register_coder_phase_kinds`]
/// below. Extracted so [`all_step_kinds`] can register these three kinds
/// once, unconditionally, alongside Tier 1 builtins and `darkmux-lab`'s
/// review kinds — the MINTING half (resolving `workdir`/`branch`/`base`/
/// `role`/`image`, stamping `Step.config`, building [`CoderPhaseHandles`])
/// stays in `register_coder_phase_kinds`, which now ASSUMES these three ids
/// are already present on `registry` rather than registering them itself
/// (see that function's own doc).
///
/// Every kind here is a stateless unit struct (#1536/#1537/#1553), so this
/// is a one-time registration of shared `Arc` instances, not per-call
/// construction.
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

/// Mint a [`CoderPhaseHandles`] for a `coder-phase`-shaped graph, using the
/// operator-collected `workdir`/`branch`/`base`/`role`/`image` inputs plus a
/// launcher-resolved `repo_root`. Bails loud (naming the missing input)
/// rather than proceeding with an empty path if the graph needs these kinds
/// but the operator didn't supply them. Returns the [`CoderPhaseHandles`]
/// the caller reads after `run_step_graph` to decide the gate outcome — and
/// also, since #1530 Packet 2, seeds onto the `ArtifactBus` via
/// `run_step_graph`'s `seed_artifacts` parameter (see `launch`'s own call
/// site).
///
/// **Precondition (#1530 — one global step-kind registry):** `registry`
/// must already carry `mission.worktree`/`mission.coder`/`mission.verify` —
/// this function no longer registers them itself (see
/// [`register_coder_phase_step_kinds`], which [`all_step_kinds`] calls
/// unconditionally when building the registry `launch` passes in here).
/// Before this packet, this function registered the three kinds directly
/// against a registry `launch` built fresh (`StepKindRegistry::
/// with_builtins()`) just for this call; now `launch` passes in the SAME
/// registry it already validated `config`'s step kinds against, which
/// `all_step_kinds` populated with these ids unconditionally — registering
/// them again here would hit `StepKindRegistry::register`'s duplicate-id
/// guard.
///
/// (#1530 Packet 3b-1) The run's identity (repo_root/wt_path/branch/base/
/// mission_id/phase_id/session_id/role) is stamped onto `CoderPhaseContext`
/// (never onto per-kind constructor fields — the kinds stay stateless
/// singletons), and `steps` (the SAME interpreted graph `launch` is about to
/// run) is mutated in place to stamp the coder step's own
/// `timeout_seconds`/`image`/`injected_budget_chars` onto its `Step.config`
/// — the same "compute once, stamp, read back in `run_streaming`" pattern
/// the dedicated review launcher used for its judge seat's staffing
/// (#1530 Packet 3a) before that launcher was deleted (#2310 P4d).
///
/// (#1546) `message` is no longer among the stamped fields — composing the
/// brief text itself (the mission/phase disk load, the corrections/
/// cautions/lessons walk, the rank + budget, the provenance printing) is no
/// longer this function's job at all. It moved into `MissionCoderStepKind::
/// run_streaming`, which now calls `coder_phase::
/// coder_brief_with_injected_context` itself, reading `injected_budget_chars`
/// back off `Step.config` and `mission_id`/`phase_id`/`wt_path` off the SAME
/// `CoderPhaseContext` this function already stamps — mirroring #1545's
/// bundling-becomes-runtime migration for the review pipeline: no
/// domain data (a composed, model-facing brief) is produced before graph
/// execution, only the pointer + a build-time-knowable budget number are.
fn register_coder_phase_kinds(
    registry: &crew::step_kinds::StepKindRegistry,
    mission_id: &str,
    config: &MissionConfig,
    real_phase_ids: &BTreeMap<String, String>,
    collected: &BTreeMap<String, serde_json::Value>,
    timeout_seconds: u32,
    steps: &mut BTreeMap<String, crew::types::Step>,
) -> Result<CoderPhaseHandles> {
    // (#1530 — one global step-kind registry) Loud precondition check —
    // see this function's own doc. `all_step_kinds` always registers these
    // three ids, so this only ever fires if a future caller passes in a
    // registry built some OTHER way; failing here, by name, beats a later
    // "unknown step kind" surfacing from deep inside `run_step_graph`.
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

    // The `coder-phase` config has exactly one phase; find its real id.
    let phase_doc_id = config
        .phases
        .iter()
        .find(|p| p.tasks.iter().any(|t| t.steps.iter().any(|s| CODER_PHASE_TIER3_KINDS.contains(&s.kind.as_str()))))
        .map(|p| p.id.clone())
        .ok_or_else(|| anyhow!("mission launch: internal error — no phase in `{}` declares a coder-phase step", config.id))?;
    let real_phase_id = real_phase_ids[&phase_doc_id].clone();
    let session = SessionId::phase(RunId::mission(mission_id)?, &real_phase_id);

    // (#1546) Mission/phase records are no longer loaded here — that disk
    // read is composition's own run-time work now (see the
    // `injected_budget_chars` note below), done by `MissionCoderStepKind::
    // run_streaming` itself off the `mission_id`/`phase_id` `CoderPhaseContext`
    // already carries.
    let coder_slot: Arc<Mutex<Option<coder_phase::CoderStepResult>>> = Arc::new(Mutex::new(None));
    let verify_slot: Arc<
        Mutex<Option<std::result::Result<crate::phase_review::PhaseReviewOutput, String>>>,
    > = Arc::new(Mutex::new(None));

    let repo_root = coder_phase::launch_repo_root(&workdir)?;

    // (#1546, mirroring #1545's bundling-becomes-runtime migration for the
    // review pipeline) The coder brief's INPUTS are the build-time-known
    // SPEC: mission id / phase id / worktree path already ride
    // `CoderPhaseContext` below, and the one coder-step-specific value is
    // this — the injected-context char budget (#1011). It's genuinely
    // knowable here: a pure function of the default profile's context
    // window (config, not graph output) and the operator's configured
    // fraction, with no dependency on the mission/phase records or the
    // worktree the composition itself needs. Stamped onto the coder step's
    // OWN `Step.config`, mirroring how `timeout_seconds`/`image` already
    // are. Composition ITSELF — loading the mission/phase records, walking
    // flow records for prior adjudication corrections (#849) and detector
    // cautions (#994), reading the engagement lessons store, ranking +
    // budgeting those sources (#1011), printing the operator-facing
    // provenance lines (#1426 ship-4), and assembling the final brief text
    // — moves into `MissionCoderStepKind::run_streaming`, the pipeline's
    // ONE call site for it now (never called from here), so there is no
    // double-print/double-disk-walk hazard to guard against by computing it
    // early: it happens exactly once, when the coder step actually runs.
    let injected_budget_chars = coder_phase::injected_budget_chars(
        // (#1282) `Err` = the default profile is quarantined; the coder
        // dispatch itself would hard-fail with the same error, so fail
        // loud here, at registration — the same point in the sequence the
        // retired eager call used to fail at.
        // (#2905) Role-aware: the coder step dispatches `role` with no
        // `--profile`, so its window comes from `role_profiles.<role>` when
        // mapped. Sizing from `default_profile` here would budget the brief
        // for a different model than the one that reads it.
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

/// (#1433 follow-up) Whether a coder-phase gate outcome is a FAILURE exit
/// that never reached a reviewable gate — a worktree-creation bail (`Err`) or
/// a coder dispatch error (`Ok(1)`). ONLY these reconcile+finalize the
/// mission: leaving them `Running`/`Active` is the stranded drift the
/// scheduler-error path reconciles. The gate exits PROPER — `Ok(0)` clean,
/// `Ok(2)` QA found blockers, `Ok(3)` QA unavailable — must return `false`:
/// they deliberately hold the phase `Running` at the sign-off gate so
/// `mission finalize`/`mission abort` finish or tear down the loop (finalizing
/// `Ok(2)` would close the mission under QA-blockers before sign-off).
fn gate_outcome_reached_no_gate(outcome: &Result<i32>) -> bool {
    matches!(outcome, Err(_) | Ok(1))
}

/// (#1877 QA must-fix 3) The coder branch's terminal mission-level bookend
/// record — extracted out of `launch`'s `if let Some(handles) = &coder_
/// handles` arm so the `reached_gate` decision and the record it produces
/// are unit-testable directly against a scripted `outcome`, without driving
/// a real coder-phase dispatch through the scheduler (`launch` hardcodes
/// `crew::concurrent_dispatch::lms_host_factory` — there is no injectable
/// mock host on this path, so a full `launch()` integration test can only
/// ever reach an `Err` outcome here via a cheap, real failure like an
/// invalid worktree `base`, never `Ok(2)`/`Ok(3)`, which need a real
/// dispatch to produce).
///
/// Returns `(reached_gate, record)` — `launch` still owns EMITTING it
/// (`bookend.close`, and the command-gate audit call after — the per-run
/// telemetry drain that used to sit immediately before `bookend.close`
/// here is gone, #2413 M3: host samples now come from the machine-scoped
/// sampler joined to this run by time, not a drain this function performs),
/// this function owns only the DECISION: same split responsibility
/// `run_bookend_record` itself already has relative to its callers.
///
/// The complete-vs-error split is `reached_gate`
/// (`!gate_outcome_reached_no_gate(outcome)`), NOT `outcome == Ok(0)` —
/// see `gate_outcome_reached_no_gate`'s own doc for why: `Ok(2)` (QA found
/// blockers) and `Ok(3)` (QA unavailable) both leave the mission Active at
/// the sign-off gate, which is real dispatch work that started and
/// FINISHED, same as a clean `Ok(0)`. Reading `outcome == Ok(0)` here
/// instead would mismark `Ok(2)`/`Ok(3)` as `run.error`, flipping
/// those missions to Error on the Runs lens even though they are the
/// expected "QA has findings, come look" outcome — the exact regression
/// this function's own tests pin against.
fn coder_branch_terminal_bookend(
    outcome: &Result<i32>,
    config_id: &str,
    run: &RunId,
) -> (bool, flow::FlowRecord) {
    let reached_gate = !gate_outcome_reached_no_gate(outcome);
    let record = run_bookend_record(
        if reached_gate { flow::Edge::Complete } else { flow::Edge::Error },
        config_id,
        run,
        RunPayload { gate: Some("coder-phase".to_string()), ..RunPayload::ended(reached_gate) },
    );
    (reached_gate, record)
}

/// (#1530 Packet 2) Resolve WHICH step in `steps` is the graph's declared
/// sign-off gate (`StepKind::is_gate`) by asking `registry` for each step's
/// registered kind, rather than a hardcoded step-id naming convention. This
/// is the declaration-driven half of the gate mechanism — see
/// `StepKind::is_gate`'s own doc for the full reasoning, and
/// `coder_phase_gate_outcome`'s doc for the one production consumer today.
///
/// Falls back to `default_id` (the historical `"<phase>-verify-step"`
/// convention) when no step's kind resolves to `is_gate() == true` —
/// best-effort, fails open, the same shape `StepKind::seat`'s own doc
/// documents for a structurally analogous lookup. This covers a
/// hand-scripted test graph that never registers a real kind (this
/// module's own `scripted_gate_fixture` uses a placeholder `"mission.test"`
/// kind id) without forcing every test to stand up a full registry just to
/// exercise the gate-outcome MAP, which is what those tests are actually
/// pinning.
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

/// The post-scheduler gate decision for a coder-phase graph — a faithful
/// mirror of `coder_phase::run`'s own post-graph sequence (#1284 review
/// round 1, must-fix 1), same outcome map, same banners, same records:
///
/// | condition                    | outcome                                | exit |
/// |------------------------------|----------------------------------------|------|
/// | worktree step errored        | hard `Err` (same as `mission run`)     | err  |
/// | coder step errored           | phase Running; worktree kept           | 1    |
/// | verify step errored          | "gate — QA unavailable" banner         | 3    |
/// | QA found blocker(s)          | "QA found N blocker(s)" gate banner    | 2    |
/// | clean / flags-only           | "gate — awaiting sign-off" banner      | 0    |
///
/// Never transitions the phase or the mission: the phase stays `Running`
/// and `mission finalize <mission-id>` (or `mission abort <mission-id>`)
/// is the operator's next move, after the frontier ships the git work by hand.
///
/// (#1530 Packet 2) The VERIFY step — the row this table calls "the gate" —
/// is located via [`resolve_gate_step_id`] against `registry`'s
/// `StepKind::is_gate()` declaration (`MissionVerifyStepKind` is the one
/// kind that returns `true`), not a hardcoded `"<phase>-verify-step"` id.
/// The worktree/coder step ids stay convention-derived — they are
/// PRE-gate stages whose errors bypass the gate entirely, not the gate
/// itself. Packet 3's generic runner is expected to apply this SAME
/// declaration-driven lookup to hold ANY graph's declared gate step,
/// rather than reimplementing coder-phase's own hardcoded logic.
/// The command the coder-phase gate suggests for re-running QA on its
/// worktree. `review` takes the change as `diff_file` and the tree as a
/// `workspace` spec FILE (a directory is refused), so the command names both
/// and says what each must hold; it never names an input `review` does not
/// declare, which a launch refuses.
fn review_rerun_command(workdir: &Path) -> String {
    format!(
        "darkmux mission launch review --param diff_file=<diff> --param workspace=<spec> \
         (<diff>: the worktree's change as a unified diff; <spec>: a workspace spec whose one source is \
         the path {})",
        workdir.display()
    )
}

/// Why a review with no blockers still holds the coder-phase gate.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReviewHold {
    /// The reviewer's reply carried no severity markers and no clean marker.
    Unreadable,
    /// (#3740 review 4) QA could not measure the whole change: what it could
    /// not see, and (review 8) the `.gitignore` lines for tool-named
    /// directories among it.
    NotMeasured { lines: Vec<String>, tool_ignore_lines: Vec<String> },
}

/// The hold for `review`, if any: a change whose file count was not
/// measured (`diff_files_changed` is `None`; phase review then records the
/// verdict `indeterminate`), or an unreadable reply.
fn review_hold(review: &crate::phase_review::PhaseReviewOutput) -> Option<ReviewHold> {
    if review.diff_files_changed.is_none() {
        return Some(ReviewHold::NotMeasured {
            lines: review.not_measured.clone(),
            tool_ignore_lines: review.tool_ignore_lines.clone(),
        });
    }
    (review.verdict == ReviewVerdict::Indeterminate).then_some(ReviewHold::Unreadable)
}

/// Print why the gate holds, and the operator's ways on.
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

/// The not-measured hold: what QA could not see, each line escaped, and the
/// operator's real ways on. Re-running QA on the same worktree sees the
/// same thing, so it is not offered.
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

/// (#3740 review 8) The not-measured hold's ways on. When the held
/// directories are named like a Python tool's, the fix is one step: the
/// exact lines for the base branch's `.gitignore`. A directory a NEW
/// `.gitignore` hides is never trusted by its name or content; once the
/// base branch ignores it, the change no longer touches an ignore rule
/// there and later reviews stay measured.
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

    // (#1530) These three ids are a NAMING CONTRACT, and until this check
    // every read below was a raw `steps[&id]` — a bare `BTreeMap` panic with
    // no step id, no config, and no fix. Two plausible compositions reached
    // it, both newly expressible now that launching routes on step KINDS
    // rather than a config id: a coder-phase graph that declares no
    // `mission.verify` step at all (`resolve_gate_step_id` is documented as
    // failing OPEN, so it hands back the fallback id that isn't in the map),
    // and a worktree step named anything else.
    //
    // Generalizing the launcher is what made an operator's own graph able to
    // be wrong here, so the error has to say what's wrong and how to fix it.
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

    // Worktree creation failing is a hard stop — same as `mission run`'s
    // pre-migration `add_worktree(...)?` propagating out of `run()`.
    if steps[&worktree_step_id].status == NodeStatus::Error {
        bail!(
            "{}",
            steps[&worktree_step_id]
                .output
                .clone()
                .unwrap_or_else(|| "worktree step failed".to_string())
        );
    }

    // Coder dispatch failing maps to `mission run`'s early `return Ok(1)`;
    // the step kind itself already printed the error + emitted the
    // `mission.coder` error record. verify never ran (unreachable).
    if steps[&coder_step_id].status == NodeStatus::Error {
        return Ok(1);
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

    // QA dispatch itself failing is NOT a coder failure — `mission run`'s
    // distinct exit 3 path ("gate — QA unavailable, manual review
    // required").
    if steps[&verify_step_id].status == NodeStatus::Error {
        let verify_err = handles
            .verify_slot
            .lock()
            .expect("mission.verify result mutex poisoned")
            .take();
        let err_text = match verify_err {
            Some(Err(msg)) => msg,
            _ => "QA dispatch failed".to_string(),
        };
        coder_phase::emit_step_result(
            flow::Level::Warn,
            session_id,
            phase_id,
            StepResultPayload {
                error: Some(err_text.clone()),
                total_tokens: Some(tokens_total),
                ..StepResultPayload::new(&verify_step_id, "mission.verify")
            },
        );
        println!("\n{}", style::header("▶ gate — QA unavailable, manual review required"));
        coder_phase::print_unverified_banner(&failed_verifiers);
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
        return Ok(3);
    }

    let review = match handles
        .verify_slot
        .lock()
        .expect("mission.verify result mutex poisoned")
        .take()
    {
        Some(Ok(review)) => review,
        // Unreachable in practice — see `coder_phase::run`'s identical arm.
        _ => bail!("internal error: mission.verify step completed without a review result"),
    };

    // Stop at the gate. The frontier ships the git work by hand, then
    // `mission finalize` closes out; never commit/PR/merge here (#1463).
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

    // An UNREADABLE review is not a clean review. `parse_signoff` yields
    // `indeterminate` when the dispatch text carried NO recognizable
    // severity markers AND no explicit clean marker — an empty/truncated
    // local-model response, or a marker style the parser doesn't know. That
    // outcome has been observed in production once already (#66's dogfood,
    // documented at its parse site), and before this arm it fell straight
    // through to the same "✓ ready for sign-off" + exit 0 as a genuinely
    // clean review, because the gate checked only `block > 0`. A broken QA
    // response must never read as a green check (#1113's contract, applied
    // to the coder gate) — so it takes the SAME exit-3 posture as a failed
    // QA dispatch: gate holds, manual review required. (#3740 review 4) So
    // does a change QA could not MEASURE (files it could not list: inside
    // a submodule, past a listing's cap, behind a changed ignore file):
    // the reviewer judged only what it was shown, so its "clean" is not a
    // pass, whatever it replied.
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

// (#1546) No longer called by production code — brief composition (the
// mission/phase disk load it used to feed) moved into `coder_phase.rs`'s own
// `load_mission_record`, called from `MissionCoderStepKind::run_streaming`.
// Kept `#[cfg(test)]`-only: this module's own tests still use it as a
// read-back helper (`mission_status_on_disk`, the source_input/ticket
// hydration test) unrelated to brief composition.
#[cfg(test)]
fn load_mission_for_brief(mission_id: &str) -> Result<Mission> {
    let text = std::fs::read_to_string(crew::lifecycle::mission_path(mission_id))
        .with_context(|| format!("reading mission.json for `{mission_id}`"))?;
    serde_json::from_str(&text).context("parsing mission.json")
}

// `pub(crate)` — the now-deleted dedicated review launcher used to reuse
// this (and `lazy_start_phase_for_step` below) rather than re-deriving the
// same read; no external caller remains since that launcher's removal
// (#2310 P4d), but the visibility is left as-is.
pub(crate) fn load_phase_for_brief(mission_id: &str, phase_id: &str) -> Result<Phase> {
    let text = std::fs::read_to_string(crew::lifecycle::phase_path(mission_id, phase_id))
        .with_context(|| format!("reading phase JSON for `{phase_id}`"))?;
    serde_json::from_str(&text).context("parsing phase JSON")
}

/// (#1400) Called from a `run_step_graph`/`run_review_graph` `persist`
/// closure on EVERY step transition this dispatch performs — starts
/// `phase_id` the FIRST time one of ITS OWN steps flips to `Running`, and
/// is a no-op for every other call: a terminal (`Complete`/`Error`)
/// transition never starts anything, and a SECOND step in an
/// already-started phase is skipped via `started` (a phase whose `Running`
/// flip already fired would otherwise hit `phase_start`'s "already
/// Running" error on every subsequent step in the same phase — the state
/// machine only allows the transition once).
///
/// This is the mechanism that makes phases start LAZILY instead of every
/// phase pulsing "running" from second zero at mint: a downstream phase
/// (e.g. review's `adjudicate`/`report`) whose steps the scheduler hasn't
/// reached yet never gets a `persist` call with `Running` for one of its
/// own steps, so it stays `Planned` until the graph actually reaches it —
/// the pipeline-progressing-left-to-right story the graph lens is meant to
/// tell.
///
/// Reads a fresh phase status per FIRST-encountered phase (never trusts a
/// caller-precomputed status, which could be stale by the time the
/// scheduler reaches this phase in a long-running dispatch) — `Planned`/
/// `Abandoned` starts it; `Running` (a relaunch of a gated run mid-flight)
/// and `Complete` (a relaunch past a terminal phase — logged separately by
/// the caller's own preflight pass) are left alone. Failure to start is a
/// loud dim warning, never a hard error — the same "continue, the whole-mission
/// terminal (`mission finalize` / `mission abort`) reconciles phase state"
/// posture the pre-#1400 eager loop used (#1463).
/// Returns `true` when this call is the one that brought `phase_id` live —
/// the caller's cue that the bands BEFORE it are over (#1620, see
/// [`lazy_close_prior_phases`]). `false` on every later step of an
/// already-started phase, so the advance fires exactly once per band.
/// (#2310 fix-loop C1/C2) Persist one step under its owning task's phase,
/// best-effort. The scheduler-driven persist hook in `launch` ALSO does
/// phase lifecycle bookkeeping (`lazy_start_phase_for_step`); this one
/// deliberately does not — the two callers it serves (the phase-entry
/// cascade and the phase-exit stranded sweep) only ever write TERMINAL
/// statuses, and a step reaching `Abandoned` must not start a phase.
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
    if matches!(status, PhaseStatus::Planned | PhaseStatus::Abandoned) {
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

/// (#1620) The counterpart to [`lazy_start_phase_for_step`]: close the phases
/// a newly-started one has moved past.
///
/// Without this, a launcher that starts phases lazily never CLOSES them, so
/// every phase it touched sat `Running` until the whole mission finalized and
/// reconciled them in bulk. The board counts `Complete` phases, so a review
/// read `0/3` for its entire run and then jumped to `3/3` — no intermediate
/// state at all, on the one column an operator consults to see how far along a
/// run is. `0/3` on a mission whose judge is working is not stale, it is
/// indistinguishable from a mission that never started. Two phases also read
/// `Running` at once, contradicting the strictly-linear phase model (#1341).
///
/// The advance itself is the evidence: phases are strictly sequential, so
/// reaching phase N means N-1's work is over. What that phase EARNED is not
/// assumed — it is derived from its own steps by the same
/// [`phase_finalization`] rules `finalize` would apply later, so closing early
/// yields the identical verdict, just sooner.
///
/// Deliberately conservative in one place: a prior phase with a step still
/// RUNNING is LEFT ALONE rather than abandoned. Concurrency could in
/// principle overlap bands, and an early wrong `Abandoned` is far worse than a
/// late-but-correct one — finalize still reconciles whatever this skips.
///
/// (#2310 fix-loop C2 / C2-1) A still-`PLANNED` step is deferred on for the
/// same reason: since `depends_on` ids are DOCUMENT-WIDE, a task in THIS
/// phase may legally name one in a LATER phase, and every pass runs over
/// the cumulative maps — so a `Planned` step that survived the phase-exit
/// reachability sweep is genuinely pending work a later pass will run, not
/// evidence the phase failed. Closing it early is how a forward
/// `depends_on` came to close its own phase `Abandoned` while the step it
/// declared went on to complete.
///
/// Deferring is safe against the S4-1 defect this rule briefly tried to
/// fix by closing early, because the CAUSE of that defect is fixed
/// elsewhere: every minted step is persisted `Planned` at mint (see
/// `launch`), so this function judges a phase's FULL step set rather than
/// whichever subset had transitioned; and a deferred phase is still closed
/// by the end-of-run finalize from its own final step statuses
/// ([`derive_phase_outcomes`]), whose `phase_abandon` carries the #1504
/// reconcile for anything left non-terminal.
///
/// **Scope.** The GENERIC launcher (this module) is the ONLY caller now —
/// `review`'s own dedicated launcher (which used to persist phases at
/// transition only and close them in its own finalize) retired onto this
/// path in #2310 P4d, so this doc covers `review` too, same as every other
/// generic-path config.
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
        // (#1620) NO steps on disk is absence of evidence, not evidence of
        // failure — and `phase_finalization` reads an empty slice as "the
        // scheduler never reached this phase", i.e. Abandoned. Deriving a
        // verdict from nothing is the same defect as rendering an unknown run
        // as `running` (#1621); it just fails in the pessimistic direction.
        // Caught by `advancing_a_phase_closes_the_ones_before_it`, which
        // abandoned a healthy phase on the first advance.
        //
        // Likewise a phase with a step still RUNNING is not ours to close —
        // that is genuinely live work, and an early wrong verdict on it is
        // far worse than a late-but-correct one; finalize reconciles it.
        //
        // (#2310 fix-loop C2 / C2-1) A still-`PLANNED` step is deferred on
        // too. The phase-exit sweep
        // (`crew::scheduler::abandon_stranded_steps`) has already rolled
        // every UNREACHABLE step of this phase to `Abandoned` by the time a
        // later phase's first step triggers this close — so one still
        // `Planned` here is, by that sweep's own reachability rule, work a
        // LATER pass can still run: a forward `depends_on` (document-wide
        // ids, cumulative maps). Closing the phase `Abandoned` for holding
        // it declared the phase failed while its step went on to complete,
        // and left the envelope's `Complete` unable to drive the record
        // (`phase_complete` refuses an Abandoned phase). The end-of-run
        // finalize closes a deferred phase from its FINAL step statuses
        // instead, which is the honest verdict either way.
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
        // (#2406) Explicit, not a `_` wildcard: a wildcard here would have
        // silently routed the new `Degraded` outcome to `phase_abandon`,
        // the exact "any Error wins" over-collapse this packet fixes —
        // `Degraded` drives the SAME lifecycle terminal `Complete` does
        // (see `PhaseOutcomeKind`'s own doc), same as the whole-mission
        // finalize path (`finalize_mission_with_payload`) below now does.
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

/// (#1406, revised #2406) Derive each executed phase's finalization outcome
/// from THAT phase's OWN step statuses, rather than stamping every phase
/// with one uniform run-level outcome. The old uniform mapping marked a
/// never-started (`Planned`) phase `Complete` on a `Degraded` run;
/// `finalize_mission` then called `phase_complete` on a `Planned` phase,
/// which the state machine refuses, leaving a Finalized mission with a
/// permanently `Planned` phase whose `envelope.json` disagreed with disk.
/// The honest per-phase rules, applied to the phase's TASK-collapsed
/// statuses (see [`phase_finalization`] for why the grain is the task, not
/// the raw step):
///
/// - all of the phase's tasks `Complete` (and it has at least one) → Complete
/// - every task terminal, SOME `Complete` AND some `Error`/`Abandoned` →
///   **Degraded (#2406)** — real output shipped, some of it did not; NOT the
///   same as Abandoned, and NOT a lesser Complete either (see
///   [`crew::envelope::PhaseOutcomeKind`]'s own doc)
/// - NONE `Complete`, but some errored → Abandoned (errored) — `PhaseOutcomeKind`
///   still has no `Error` variant (unchanged by #2406), so an all-errored
///   phase abandons, matching the existing terminal status vocabulary
/// - a phase the scheduler never reached (no started steps) → Abandoned
/// - any work left non-terminal (`Running`/`Planned`) → Abandoned (this
///   function's own defensive branch, not the live case — callers guard
///   against invoking it on a phase that still has non-terminal steps;
///   `phase_finalization_rule4_two_step_phase_mixed_complete_and_planned_abandons`
///   pins this)
///
/// **#2406's fix is narrowly the SOME-complete + SOME-errored/abandoned
/// branch above.** Before this, `errored > 0` alone routed straight to
/// Abandoned regardless of how many OTHER tasks in the same phase
/// completed — a phase with 11 completed units and 1 errored one read
/// "abandoned", the same over-collapse #2406's issue names for the DISPLAY
/// side (`crates/darkmux-serve/src/mission_graph.rs::phase_display_status`).
/// Every other branch (all-complete, all-errored, never-started,
/// left-non-terminal) is UNCHANGED.
///
/// Only phases that actually had tasks in this run are named (a phase with no
/// tasks is a freeform/manual phase this launcher doesn't drive).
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
                // Not an executed phase (no tasks/steps), so nothing to finalize.
                return None;
            }
            let phase_steps: Vec<&crew::types::Step> =
                phase_step_ids.iter().filter_map(|sid| steps.get(*sid)).collect();
            let (outcome, reason) = phase_finalization(&phase_steps);
            Some(PhaseOutcome { phase_id: real_id.clone(), outcome, reason })
        })
        .collect()
}

/// (#2406, post-review) Collapse ONE task's step statuses into that task's
/// status, with the scheduler's own "a task is one unit of work" rule:
/// any `Error` wins, else any `Running`, else all-`Complete`, else any
/// `Abandoned`, else `Planned`. Byte-for-byte the same rule as the display
/// side's `crates/darkmux-serve/src/mission_graph.rs::derive_task_status`
/// — the two must stay in lock-step, which is the whole point of
/// [`phase_finalization`] collapsing at this grain.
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

/// (#1406, revised #2406) The per-phase outcome + provenance for one
/// phase's step slice. See [`derive_phase_outcomes`] for the rules.
///
/// **The grain is the TASK, not the raw step (#2406 post-review).** The
/// steps are grouped by `Step::task_id` and each group collapsed by
/// [`task_status_from_steps`] BEFORE the mix rule is applied. Counting raw
/// steps applied the mix rule one level too low — the mirror image of the
/// bug #2406 fixes, which applied the collapse one level too high:
///
/// - The issue itself specifies the grain ("1 of 12 unit **tasks**
///   errored… task level keeps 'any Error wins'"). A phase is a set of
///   INDEPENDENT tasks; a task's steps are STAGES of one unit, not
///   independent deliverables.
/// - So a single task whose steps are `[Complete, Abandoned]` is a
///   half-finished unit, not "real output shipped, some of it did not".
///   Step-grain counting called that phase `Degraded` while the graph
///   lens called it `Abandoned` and disk said `complete` — three words
///   for one phase, and that particular disagreement was NEW in #2406
///   (pre-fix both sides said `Abandoned`).
/// - That shape arises wherever a MULTI-STEP task is terminalized
///   BETWEEN its steps. `cascade_abandon` skips a dependent only when
///   `task_status(dep) != Planned` (`scheduler.rs`), and a half-run task
///   derives exactly `Planned` — `task_status` returns `Complete` only
///   when EVERY step is complete, so `[Complete, Planned]` falls through
///   to `Planned` — so the cascade abandons its leftover steps and leaves
///   `[Complete, Abandoned]` behind rather than stepping over it.
///   (An earlier version of this comment cited the repo's `fail-probe`
///   fixture as an example of the shape. It is NOT one: `s-fail` runs
///   `exit 3`, so `t-fail` is `[Error, Abandoned]`, which collapses to
///   `Abandoned` under the old step-grain rule and the new task-grain one
///   alike. The fail probe's envelope is byte-identical either side of
///   this fix — see `tests/cli.rs`'s `s-after` assertion.)
/// - Grouping costs nothing: every `Step` already carries its
///   `task_id`, so both call sites keep their existing step-slice
///   signature and need no extra loading.
///
/// One thing deliberately stays at STEP grain: `any_started`. "The
/// scheduler never reached this phase" is a statement about whether any
/// step ever left `Planned`, and a task collapsing to `Planned` (e.g.
/// `[Complete, Planned]`) would otherwise be misread as never-started.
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
    // Step grain on purpose — see this fn's own doc.
    let any_started = phase_steps.iter().any(|s| s.status != NodeStatus::Planned);
    let all_complete = total > 0 && completed == total;
    if all_complete {
        (PhaseOutcomeKind::Complete, None)
    } else if non_terminal == 0 && completed > 0 && (errored > 0 || abandoned > 0) {
        // (#2406) The fix: a mix of Complete and Error/Abandoned among a
        // TERMINAL phase's own tasks is Degraded, not Abandoned — real
        // output shipped, some of it did not. This is the ONLY branch
        // #2406 changes; every other arm below is byte-identical to the
        // pre-#2406 rule.
        //
        // The `non_terminal == 0` guard is defensive, not decorative
        // (#2406 post-review). This fn's own doc says callers guard
        // terminality, and `lazy_close_prior_phases` genuinely does
        // (it `continue`s on any `Running`/`Planned` step) — but
        // `derive_phase_outcomes` does NOT. Without the guard, a phase
        // holding `[Complete, Error, Planned]` reached this branch and
        // returned `Degraded`, which routes to `phase_complete` and
        // CLOSES a phase that still has planned work. Every other arm
        // already tolerates non-terminal input; this new one has to as
        // well, and the leftover falls through to the non-terminal arm
        // at the bottom exactly as it did before #2406.
        (
            PhaseOutcomeKind::Degraded,
            Some(format!("{completed} of {total} task(s) completed, {errored} errored, {abandoned} abandoned")),
        )
    } else {
        (PhaseOutcomeKind::Abandoned, Some(abandoned_phase_reason(phase_steps, errored, any_started)))
    }
}

/// Why a phase that did not complete is abandoned, most specific first.
fn abandoned_phase_reason(phase_steps: &[&crew::types::Step], errored: usize, any_started: bool) -> String {
    if let Some(stop) = phase_steps.iter().find(|s| s.stopped_by_operator()).and_then(|s| s.stop_reason.as_deref()) {
        // An operator's stop ended this phase's work: say so, not "errored"
        // or "steps left non-terminal".
        format!("stopped by the operator ({stop})")
    } else if errored > 0 {
        format!("{errored} task(s) errored")
    } else if !any_started {
        "phase never started (scheduler did not reach it)".to_string()
    } else {
        "phase did not complete (steps left non-terminal)".to_string()
    }
}

/// Fold the interpreted graph's final step statuses into a
/// [`crew::envelope::MissionEnvelope`] — the generic (mission-type-
/// agnostic) status decision: every step Complete → Clean; some Complete
/// and some Error → Degraded (real output produced, but part of the run was
/// constrained); every relevant step Error (nothing completed) → Error.
/// Per-phase finalization outcomes come from [`derive_phase_outcomes`]; the
/// run-level `status` is NOT stamped uniformly onto every phase (#1406). See
/// `envelope.rs`'s own module doc for the phase/mission-outcome mapping.
///
/// Reached ONLY by a gate-less generic Tier-1-only graph — a coder-phase
/// config's `coder_handles` branch (see `launch`, above) always `return`s
/// before this call. See the `MissionOutcomeStatus::from_outcome` /
/// `RunOutcome` deferral note attached to `launch`'s exit-code match, right
/// after this call site, for why this function still constructs `status`
/// directly and the real (not "different shape") reason it hasn't adopted
/// `RunOutcome` yet.
///
/// (#2310 swarm F, from the C2 post-merge review; factored out in F2) The
/// three buckets a finalized run reports — completed, errored, and
/// declared work that NEVER RAN — in one place, so the happy path
/// ([`build_envelope`]) and the failure path
/// ([`reconcile_and_finalize_on_error`]) cannot disagree about what a
/// step that neither completed nor failed counts as. They did disagree:
/// the failure path emitted `completed_steps`/`errored_steps` and no
/// `abandoned_steps` at all, so the key an operator's tooling could read
/// on a clean-ish run vanished on the path where never-ran steps are MOST
/// common (everything downstream of the error).
///
/// A never-ran step is one the CONFIG asked for and the run did not do —
/// a cascade off an errored dependency, a `run_on` whose condition could
/// not be met, a task the phase-exit sweep found unreachable. It is not
/// an error (nothing failed) and it is emphatically not a success, and
/// before #2374 it was neither: it fell out of BOTH vectors, so a run
/// could report `clean` with `0 errored` while its own phase records read
/// `abandoned`.
///
/// The rule is "not terminal-with-work" rather than `== Abandoned` on
/// purpose, and it is the SAME rule [`derive_phase_outcomes`] applies one
/// level up ("any step left non-terminal → Abandoned"). Two statuses
/// reach the end of a run meaning the same thing: `Abandoned` (the sweep
/// or the cascade got to it) and `Planned`/`Running` (nothing did, and
/// the #1504 finalize backstop will abandon it on disk moments later,
/// AFTER the envelope is built). Counting only the first left the
/// run-level status disagreeing with the per-phase outcomes in the same
/// envelope — exactly the drift the C2 invariant test exists to catch,
/// arriving through the run-level door instead.
fn partition_step_outcomes(
    steps: &BTreeMap<String, crew::types::Step>,
) -> (Vec<&str>, Vec<&str>, Vec<&str>) {
    let (mut completed, mut errored, mut never_ran) = (Vec::new(), Vec::new(), Vec::new());
    for step in steps.values() {
        // Exhaustive on purpose: a new `NodeStatus` must be classified
        // here rather than falling into a `_` arm that guesses.
        match step.status {
            NodeStatus::Complete => completed.push(step.id.as_str()),
            NodeStatus::Error => errored.push(step.id.as_str()),
            // (#3035) A status this build does not know is not a completion.
            NodeStatus::Planned | NodeStatus::Running | NodeStatus::Abandoned | NodeStatus::Unknown => {
                never_ran.push(step.id.as_str())
            }
        }
    }
    (completed, errored, never_ran)
}

/// (#2310 swarm F, F2) The one-line launch warning, written so the COMMON
/// case does not lead with a zero. A run that simply abandoned work read
/// "0 of 2 step(s) errored and 1 never ran (abandoned)…", which invites
/// the eye to the `0` and buries the fact that anything went wrong at
/// all. Each clause appears only when its count is non-zero; both appear
/// when both are.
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

/// The steps an operator's stop ended (`Step::stopped_by_operator`): abandoned,
/// so they are in the never-ran bucket, but they did not simply never run, and
/// the warning says so rather than "never ran".
fn stopped_steps(steps: &BTreeMap<String, crew::types::Step>) -> Vec<&crew::types::Step> {
    steps.values().filter(|s| s.stopped_by_operator()).collect()
}

/// The one-line warning for the steps an operator's stop ended, naming the
/// stop. `None` when none was.
fn stopped_warning(stopped: &[&crew::types::Step], total: usize) -> Option<String> {
    let reason = stopped.first()?.stop_reason.as_deref().unwrap_or("interrupted");
    Some(format!("{} of {total} step(s) stopped by the operator ({reason})", stopped.len()))
}

/// Append the steps a scheduler pass reported as completed-but-degraded.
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

    // The ONE decision (F10/F11): see `MissionOutcomeStatus::decide`. A run
    // with no error whose work simply never happened stays Degraded rather
    // than Error: nothing failed, so `Error` would name a failure with no
    // step to point at. The tally is built by `run_tally`, the same function
    // the error-path reconcile uses, so the two cannot decide differently.
    let tally = run_tally(config, real_phase_ids, tasks, steps, RunLoss { degraded: degraded.len(), growth });
    let status = MissionOutcomeStatus::decide(&tally);

    let reason = if let Some(bound) = wall_clock_bound_reason(status, &tally) {
        Some(bound)
    } else if errored.is_empty() {
        None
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

    // (#1406) Per-phase outcomes derived from each phase's OWN steps, NOT
    // the run-level `status` stamped uniformly (which marked a never-started
    // phase Complete on a Degraded run). `new(.., &[])` seeds the schema
    // version + defaults; the honest phases override the (empty) default.
    let mut envelope = MissionEnvelope::new(mission_id, status, &[]);
    envelope.phases = derive_phase_outcomes(config, real_phase_ids, tasks, steps);
    envelope.reason = reason;
    // (#2310 swarm F) One line, counting BOTH ways a declared step failed
    // to produce work. Emitted whenever either count is non-zero — the
    // old guard also required a completed step, so a run that errored
    // everything carried no warning at all. (F2) Only the non-zero halves
    // are named; see `launch_outcome_warning`.
    let stopped = stopped_steps(steps);
    envelope.warnings.extend(launch_outcome_warning(errored.len(), never_ran.len() - stopped.len(), steps.len()));
    envelope.warnings.extend(stopped_warning(&stopped, steps.len()));
    // A degraded step is `Complete`, so the counts above never see it; each
    // names its own reason, so the envelope says which step lost what.
    envelope.warnings.extend(degraded.iter().map(|d| format!("step `{}` completed degraded: {}", d.step_id, d.reason)));
    envelope.payload = serde_json::json!({
        "completed_steps": completed,
        "errored_steps": errored,
        // Named for what a reader of the mission board sees on disk: every
        // one of these is `abandoned` by the time the finalize backstop is
        // done, whether the sweep or the backstop got there.
        "abandoned_steps": never_ran,
    });
    envelope
}

/// What a mission launch lost that its step buckets do not show: steps that
/// completed with partial work, and what growth did. The error-path reconcile
/// has only what its caller has in scope, so it takes the default.
#[derive(Clone, Copy, Default)]
struct RunLoss {
    degraded: usize,
    growth: crew::envelope::GrowthTally,
}

/// The ONE builder of a run's [`crew::envelope::RunTally`], called by both
/// `build_envelope` and the error-path reconcile so the two cannot drift: the
/// step buckets, whether the delivering task failed, whether the wall-clock
/// bound fired, and how many errored steps ended BECAUSE of that interrupt
/// (their error carries [`darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL`]).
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
                steps[**id].output.as_deref().is_some_and(|o| o.contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL))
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

/// (#2678) The reason a run's own wall-clock bound gives for a `Degraded`
/// verdict, or `None` when the bound never fired (the common case, and every
/// in-time run), the decided status is not `Degraded`, or a step errored for
/// a real reason of its own (its real error text must stay the reason). The
/// bound is an INPUT to [`crew::envelope::MissionOutcomeStatus::decide`] (a
/// real `Error` still wins over it), never a post-hoc override of the verdict.
///
/// A wall-clock-bound interrupt kills the in-flight dispatch the SAME way a
/// real SIGTERM does (see `launch_guard::spawn_wall_clock_watchdog`'s doc), so
/// the interrupted step carries "interrupted by an operator signal" error text
/// that would otherwise be the reason. darkmux describes, never adjudicates:
/// this says only that the bound was reached and in-flight steps were cut off,
/// never what the run had produced by then.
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

/// (#1406, F4) Error-path reconcile. A scheduler-level `Err` mid-run (a step
/// kind lookup failure, a `run_bounded` failure) propagates through
/// `run_step_graph`'s `?` BEFORE the normal finalize runs, leaving steps
/// persisted as `Running` and the mission Active with `Running` phases
/// forever: the same stranded-Active drift class an operator hit at scale
/// (10 Active missions whose phases were stranded `running` with no process
/// behind them, mobile report 2026-07-16). This brings the failed run to an
/// honest terminal state, the same discipline the (now-deleted) dedicated
/// review launcher followed by always finalizing off its captured `Result` (never
/// `?`-propagating past the finalize): flip every still-`Running` step to
/// `Error` (persisting it),
/// then finalize the mission with an Error-status envelope whose PER-PHASE
/// outcomes come from each phase's own steps ([`derive_phase_outcomes`]), so a
/// phase that fully completed before the failure still reads `Complete`;
/// everything the failure interrupted or never reached abandons.
///
/// Best-effort throughout, matching [`crew::envelope::finalize_mission`]'s
/// own discipline: the caller still propagates the original `Err`, so the
/// failure is never swallowed; a persistence hiccup here degrades only the
/// mission-board VIEW.
///
/// (#1877 item 4) THIS is the site that actually owns a coder-phase
/// `launch`'s Error-status envelope on a pre-gate failure: the caller hands
/// it an explicit `Error`, since a mission-level `Err` has no step tally to
/// decide from. (Only a fired wall-clock bound re-decides it through
/// `MissionOutcomeStatus::decide`, see [`finalize_reconciled_mission`].)
/// `coder_phase.rs`'s `finalize_mission_if_complete` decides from the QA gate
/// verdict instead. `MissionOutcomeStatus::from_outcome` has no route to
/// `Error`, so adopting `RunOutcome` here would be a status change, not a
/// pure refactor.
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

/// [`reconcile_and_finalize_on_error`] for a caller that still has the run's
/// own tally of lost work in scope (`launch`'s scheduler-error path), so the
/// bound-fired re-decision sees the same facts `build_envelope` does.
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

/// (#2678) The `LaunchFinalizeGuard` Drop-path counterpart to
/// [`reconcile_and_finalize_on_error`] — used ONLY from that guard's abort
/// writer, which (unlike every OTHER call site of
/// `reconcile_and_finalize_on_error`) has no live `tasks`/`steps` of its
/// own to hand in: those were captured, as EMPTY collections, once, at
/// guard-CONSTRUCTION time, before the phase loop that actually runs the
/// mission even begins. By the time `Drop` fires, whatever progress the
/// run made lives only on disk — every step this launcher runs is
/// persisted at MINT and at every status TRANSITION (see the mint-time
/// persist loop in `launch`, and the scheduler's own `persist` callback) —
/// not in any variable the closure closed over. This function loads that
/// real state back from disk, across every phase the run actually minted,
/// rather than assuming (as every earlier revision of this guard did)
/// that nothing happened. That is the entire fix: an aborted run's
/// terminal record now describes what the run actually did, not an empty
/// mission that never ran anything.
///
/// `status`/`reason` are the caller's to choose. `launch`'s ONE abort
/// writer always passes `Error` with a generic "aborted" reason — the SAME
/// verdict every earlier revision of this guard reported (unchanged by
/// this fix; only the DATA changed, not the verdict) — and relies on
/// [`finalize_reconciled_mission`] to re-decide it through
/// `MissionOutcomeStatus::decide` (`Degraded` with an honest bound-naming
/// reason, unless the steps' own tally says `Error`) when the run's own
/// wall-clock bound is what actually caused the interruption. A future caller with its own known reason may still pass
/// something else here directly.
///
/// A load failure for one phase is best-effort and non-fatal, matching
/// [`finalize_reconciled_mission`]'s own discipline throughout: it warns
/// and contributes nothing for that phase rather than aborting the
/// abort-render itself, since a `Drop` is already the last-resort path
/// and has nowhere further to propagate an error to.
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

/// The output a step still `Running` at reconcile time is given. When the
/// wall-clock bound fired, that step was cut off by its interrupt, so the text
/// carries the interrupt marker `run_tally` counts; otherwise it names the
/// mission-level error.
fn reconciled_step_output() -> String {
    if crate::launch_guard::wall_clock_exceeded() {
        format!("{} (the run's wall-clock bound) before completion", darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL)
    } else {
        "interrupted by a mission-level error before completion".to_string()
    }
}

/// The verdict a reconcile caller hands [`finalize_reconciled_mission`]: the
/// explicit status and reason it wants on the mission-level failure path, and
/// the lost work it knows about (used only if the wall-clock bound fired).
struct ReconcileVerdict {
    status: crew::envelope::MissionOutcomeStatus,
    reason: String,
    loss: RunLoss,
}

/// Shared envelope-building tail for [`reconcile_and_finalize_on_error`]
/// and [`reconcile_and_finalize_on_abort`]: flip every still-`Running` step
/// to `Error` (persisting it), then finalize the mission with a `status`-
/// tagged envelope whose PER-PHASE outcomes come from each phase's own
/// steps ([`derive_phase_outcomes`]), so a phase that fully completed
/// before the interruption still reads `Complete`; everything the
/// interruption cut off or never reached abandons.
///
/// Best-effort throughout, matching [`crew::envelope::finalize_mission`]'s
/// own discipline: a persistence hiccup here degrades only the
/// mission-board VIEW, never masks the caller's own outcome.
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

    // step id → owning phase id, so a flipped step persists under the right
    // phase directory.
    let phase_of_step: BTreeMap<&str, &str> = tasks
        .iter()
        .flat_map(|t| t.step_ids.iter().map(move |sid| (sid.as_str(), t.phase_id.as_str())))
        .collect();

    let mut reconciled = 0usize;
    for step in steps.values_mut() {
        if step.status == NodeStatus::Running {
            // An operator's stop ends it abandoned (aborted), anything else
            // an error: the one decider the scheduler's terminal reads too.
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

    // (#2678) A run interrupted by its own wall-clock bound is decided by the
    // SAME `decide` over the SAME tally (`run_tally`) the happy path uses
    // (`build_envelope`), whichever of this function's callers caught it: the
    // bound reads `Degraded` unless the tally says `Error`. Any other caller
    // keeps the explicit status it was handed.
    let (completed, errored, never_ran) = partition_step_outcomes(steps);
    let tally = run_tally(config, real_phase_ids, tasks, steps, loss);
    let status =
        if tally.wall_clock_bound { crew::envelope::MissionOutcomeStatus::decide(&tally) } else { status };
    let mut envelope = MissionEnvelope::new(mission_id, status, &[]);
    envelope.phases = derive_phase_outcomes(config, real_phase_ids, tasks, steps);
    envelope.reason = Some(wall_clock_bound_reason(status, &tally).unwrap_or(reason));
    if reconciled > 0 {
        let ended = if darkmux_types::interrupt::stop_reason().is_some() { "abandoned (the operator stopped the run)" } else { "error" };
        envelope.warnings = vec![format!("{reconciled} running step(s) reconciled to {ended} on the failure path")];
    }
    // (F2, from #2374's review) The SAME three buckets the happy path
    // reports, off the same helper. This path omitted `abandoned_steps`
    // entirely, which is backwards: a mission-level `Err` mid-run is
    // precisely where declared steps never start, so the key was missing
    // exactly where it carries the most. Everything the failure did not
    // interrupt and never reached is here, named, rather than dropped
    // from the tally.
    // (F3, from #2379's review) ...and the same one-line WARNING the happy
    // path emits, so an operator reading `warnings` learns about the steps
    // that never ran on the path where that is most common — not only a
    // reader of the payload key.
    let stopped = stopped_steps(steps);
    envelope.warnings.extend(launch_outcome_warning(errored.len(), never_ran.len() - stopped.len(), steps.len()));
    envelope.warnings.extend(stopped_warning(&stopped, steps.len()));
    envelope.payload = serde_json::json!({
        "completed_steps": completed,
        "errored_steps": errored,
        "abandoned_steps": never_ran,
    });
    crew::envelope::finalize_mission(&envelope);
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

/// The terminal line, reading the run's ONE decided status (F11) beside the
/// step counts, so "0 errored" can never stand alone over a run that did not
/// finish its work. Pure so the wording is testable.
fn run_summary_line(
    mission_id: &str,
    steps: &BTreeMap<String, crew::types::Step>,
    status: crew::envelope::MissionOutcomeStatus,
    degraded: usize,
) -> String {
    // (#2310 swarm F) The summary counts what NEVER RAN too. (F3) Off the
    // same exhaustive partition the envelope uses, so the terminal line and
    // the envelope cannot classify a status differently.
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

// (#2310 P4d) Test-only since the bespoke review launcher — its last
// production caller — retired; the tests below still exercise the real
// mission/phase provenance write.
#[cfg(test)]
/// Mint the Mission + one Phase per declared phase, with per-launcher
/// PROVENANCE overrides (#1284 Packet 4b review gate, must-fix 2). (#1503)
/// Every call is a FRESH mint — the reuse/reopen-by-derived-id path is
/// gone: since `mission_id` is now minted uniquely per launch (never
/// derived from inputs), a launch never revisits an existing mission's id,
/// so there is nothing to reopen. If the id somehow already exists on disk
/// (should be impossible given `mint_run_id`'s uniqueness guarantee), this
/// bails loud rather than silently reopening or overwriting a stranger's
/// record.
///
/// A dedicated launcher whose instances are per-case (the review launcher:
/// N CI reviews of N PRs) passes a case-bearing `description` ("PR review
/// — owner/repo@sha (crew `x`)") so the mission board / viewer can tell
/// the instances apart — falling back to the generic config-derived
/// description when `None` (the generic `launch` path). `spec` (#1503) is
/// the run's GROUPING metadata — which config, which resolved-inputs
/// fingerprint — recorded on the minted `Mission`; `None` for a caller
/// with no meaningful spec (a bare test fixture, e.g.).
///
/// Hydrates `Mission.source_input`/`Mission.ticket` from the config's
/// `source_input`/`ticket` fields (#1284 review round 1, must-fix 2): the
/// operator's verbatim words (#815) and ticket id (#816). Dropping them
/// silently broke `coder_brief`'s source-input injection plus the
/// conventions' `{ticket}` templates.
///
/// Returns the doc phase id → real (composed) phase id map every subsequent
/// step needs.
pub(crate) fn ensure_mission_and_phases_with_provenance(
    mission_id: &str,
    config: &MissionConfig,
    description: Option<&str>,
    spec: Option<MissionSpec>,
) -> Result<BTreeMap<String, String>> {
    ensure_mission_and_phases_with_provenance_and_start_payload(mission_id, config, description, spec, None)
}

/// (#2914) The registry the staffing gate reads: the launch's own
/// `profiles` input when supplied, else the machine's. A registry that
/// cannot be loaded is the dispatch path's loud #1269 hard stop; the gate
/// does not duplicate that error, but (#2902 review M1) it SAYS it checked
/// nothing: the second value is the warning the caller prints.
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

/// (#2914) Refuse a graph in which a task would run on the machine's
/// utility model (`internal.utility`). Two ways that happens, both checked
/// here with the SAME predicate the selection paths use
/// (`darkmux_crew::select::work_models`):
///
/// - a task whose staffing (the task's `role_id`/`profile_name`, else a
///   `dispatch.internal` step's own `config.role_id`/`config.profile_name`)
///   resolves (`profile_name` > `role_profiles` binding > `default_profile`)
///   to a profile with no work model once the utility model is set aside,
///   so the dispatch's own selection would refuse it anyway, minutes later
///   and with the run half-minted;
/// - a LOCAL model-naming step (`dispatch.single_shot`/`dispatch.map`, which
///   select nothing and put `config.model` on the wire as given) whose
///   `config.model_key`/`config.model` names the utility model; a hosted
///   step (`config.endpoint`) names a deployment, never the local instance.
///
/// A binding to a profile the registry lacks is NOT reported here (the
/// scheduler raises that one, loudly, on its own); `Ok` when no utility
/// model is registered. `mapped` is the live `role_profiles` read, passed
/// in so the gate is testable with the config tier empty (#811).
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
        // (C7) `dispatch.internal` resolves its role and profile from the
        // task, else from the step's own `config.role_id`/`config.
        // profile_name` (`task_or_config_str`); the gate reads the same two
        // sources so a config-authored staffing is checked too.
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
            // (C2) A hosted step's `config.model` is the provider's own
            // deployment name, never the local utility instance.
            // (#2902) Through the one resolver: an unmanaged endpoint (or one
            // that cannot be resolved, which `run` refuses) skips the check.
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
    use std::env;
    use std::io::Write as _;
    use tempfile::{NamedTempFile, TempDir};

    /// (#3074) An `Ok` graph pass is turned into an interrupt error once a
    /// signal was observed, and left alone before one. An `Err` is never
    /// replaced.
    #[test]
    #[serial_test::serial]
    fn fail_if_interrupted_turns_an_ok_pass_into_an_error_only_after_a_signal() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        darkmux_types::interrupt::reset_for_test();
        assert!(fail_if_interrupted(Ok(crew::scheduler::SchedulerReport::default())).is_ok());
        darkmux_types::interrupt::raise_for_test();
        let err = fail_if_interrupted(Ok(crew::scheduler::SchedulerReport::default())).unwrap_err();
        assert!(err.to_string().contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{err:#}");
        let own = fail_if_interrupted(Err(anyhow!("its own failure"))).unwrap_err();
        assert_eq!(own.to_string(), "its own failure");
        darkmux_types::interrupt::reset_for_test();
    }

    // ─── #2914: a task never runs on the machine's utility model ───────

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

    /// (#2914 review, M1) The staffing gate runs AFTER the mint (it needs the
    /// interpreted graph, which needs the minted phase ids), so a refusal is
    /// a strand window like every other post-mint `?`: the mission must be
    /// closed to a terminal status, never left Active with no envelope. This
    /// drives `launch()` end to end through a config whose one step names
    /// the utility model outright.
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

    /// The `run.*` records the launch wrote, as `(action, payload error text)`.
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

    /// (#3087 review) The post-mint refusal closes the run with `run.error`
    /// carrying the REAL refusal text, not the Drop backstop's "run terminated
    /// before completion". Before the explicit close the pair was still
    /// `run.start` + `run.error`, but the text was the backstop's.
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

    /// (#3087 review) A freeform launch has no graph to drive: it mints, writes
    /// the launch's own `run.start` + `run.complete` pair, and leaves the
    /// MISSION Active for work by hand. The pair says the launch finished; it
    /// is not a verdict on the mission (see the serve-side
    /// `build_runs_3087_freeform_launch_bookends_do_not_complete_the_active_mission`).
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

    /// (#2914) The launch refuses, before minting anything, a task whose
    /// staffing resolves to the machine's utility model: a profile listing
    /// only it (through the task's own `profile_name`, or through the
    /// `role_profiles` binding), or a `dispatch.single_shot`/`dispatch.map`
    /// step whose `config.model` names it outright. The error names the
    /// task and the fix.
    #[test]
    fn launch_refuses_a_task_staffed_on_the_utility_model() {
        let registry = utility_gate_registry();
        let no_binding = |_: &str| None;
        let radio_binding = |role: &str| (role == "coder").then(|| "radio".to_string());
        let steps: BTreeMap<String, Step> = BTreeMap::new();

        // A profile that still lists the utility model beside a work model is
        // fine: the work model is what the task runs on.
        let ok = [staffed_task("t-ok", Some("coder"), Some("leftover"), &[])];
        refuse_utility_staffed_tasks(&ok, &steps, &registry, &no_binding).expect("a work model is available");

        // The task's own profile lists only the utility model.
        let own = [staffed_task("t-own", Some("coder"), Some("radio"), &[])];
        let err = refuse_utility_staffed_tasks(&own, &steps, &registry, &no_binding).unwrap_err().to_string();
        assert!(err.contains("t-own") && err.contains("radio") && err.contains("util-4b"), "{err}");
        assert!(err.contains("internal.utility"), "names the fix: {err}");

        // The role_profiles binding points the role at that profile.
        let bound = [staffed_task("t-bound", Some("coder"), None, &[])];
        let err = refuse_utility_staffed_tasks(&bound, &steps, &registry, &radio_binding).unwrap_err().to_string();
        assert!(err.contains("t-bound"), "{err}");
        // ...but an explicit task profile wins over the binding, as everywhere.
        let explicit = [staffed_task("t-explicit", Some("coder"), Some("work"), &[])];
        refuse_utility_staffed_tasks(&explicit, &steps, &registry, &radio_binding).unwrap();

        // A model-naming step (no selection at all) is checked by its config.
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

        // (C7) `dispatch.internal` resolves its role and profile from the
        // step's own config when the task names none; the gate reads the
        // same two keys.
        let step_staffed = [staffed_task("t-step", None, None, &["s-step"])];
        let steps: BTreeMap<String, Step> = [(
            "s-step".to_string(),
            configured_step("s-step", "t-step", "dispatch.internal", serde_json::json!({ "role_id": "coder", "profile_name": "radio", "message": "hi" })),
        )]
        .into();
        let err = refuse_utility_staffed_tasks(&step_staffed, &steps, &registry, &no_binding).unwrap_err().to_string();
        assert!(err.contains("t-step") && err.contains("radio"), "{err}");

        // (C2) A hosted step naming a deployment that happens to share the
        // utility id is not the local utility instance.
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

        // No utility model registered: nothing to set aside, nothing refused.
        let mut unbound = utility_gate_registry();
        unbound.internal = None;
        refuse_utility_staffed_tasks(&own, &steps, &unbound, &no_binding).unwrap();
    }

    /// (#2902 review M1) A registry the staffing gate cannot load is
    /// REPORTED (the gate checked nothing), never a silent pass.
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

    /// (#2302) What the close payload actually does with a LAST step that
    /// is a dispatch. The rule is "promote the last phase's last step
    /// output when it is a JSON OBJECT", and a `dispatch.internal` step's
    /// output is the model's final text — so an enabled crawl create-mods phase
    /// (which becomes the last phase) closes with NO payload, rather than
    /// with the create-mods outcome. Pinned here because create-mods
    /// phase's own description and DESIGN.md both state it; a prose claim
    /// about a promotion rule should be executable.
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
        // The control: the summarizing shape a copy would end with DOES
        // promote, which is why the remedy in the docs is what it is.
        assert_eq!(
            mk(crew::types::NodeStatus::Complete, r#"{"findings":2}"#),
            Some(serde_json::json!({"findings": 2})),
            "a JSON-object output still promotes — the rule is the shape, not the kind"
        );
    }

    /// (#2310 P3) A two-task, ONE-phase config whose `outcome_from` names
    /// the FIRST task — the positional rule would pick the SECOND (last)
    /// task's output instead, so this is red before `outcome_from` is
    /// honored and green after.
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
        // `real_task_ids`/`substitute_id` only replace a task id's PREFIX
        // when it literally starts with `"<doc_phase_id>-"` (`"p-"` here);
        // neither `"first-task"` nor `"second-task"` does, so both pass
        // through VERBATIM — these fixture task/step ids match that
        // resolution exactly (no invented `"m-1-"` mission-scoped prefix).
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

    #[test]
    fn outcome_from_naming_an_unknown_task_id_is_a_loud_error() {
        let (cfg, real_phase_ids, tasks, steps) = two_task_fixture(Some("no-such-task"));
        let err = run_summary_payload(&cfg, &real_phase_ids, &tasks, &steps)
            .expect_err("an outcome_from naming a task this config never declares must error, not silently promote nothing");
        let msg = format!("{err:#}");
        assert!(msg.contains("no-such-task"), "{msg}");
        assert!(msg.contains("outcome_from"), "{msg}");
    }

    /// (#2345 CONSIDER-2, round 2) Simulates a disabled `outcome_from`
    /// target reaching this function's BACKSTOP anyway (`MissionConfig::
    /// validate` now refuses this earlier — see that fn's own `outcome_from`
    /// checks — this test exercises the defense-in-depth layer, not the
    /// primary one). The CONFIG still declares the task (`enabled: false`,
    /// pruned before minting), so `real_task_ids` resolves a real id for
    /// it, but no `Task` in the minted `tasks` slice carries that id —
    /// exactly what a real pruned mint produces. Before this fix this fell
    /// through to a silent `Ok(None)`.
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
        // Only "live-task" was actually minted — "disabled-task" was pruned
        // before this point, matching real mint behavior (`prune.rs`).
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

    /// Isolates both the crew root (mission/phase/config JSON) and the flow
    /// sink to TempDirs — mirrors `envelope.rs`'s own `CrewGuard`. Every
    /// test using this MUST be `#[serial_test::serial]` since env-var
    /// mutation is a global, cross-test concern.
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

    // ── (#1685) command allowlist gate on the DIRECT CLI launch path ────
    // `acp_panel::run_ephemeral`'s own tests cover the ACP route; these
    // cover the SAME `mission_config::check_cmd` gate on a bare
    // `darkmux mission launch <id>` invocation, proving the allowlist holds
    // on both entry points named in the #1685 spec.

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

    /// (#1685) Direct `darkmux mission launch <id> --param args=<value>`
    /// must deliver the value into a config's `reads: ["__panel_args__"]`
    /// task exactly like the ACP ephemeral route does (`acp_panel::
    /// run_ephemeral`'s own `ephemeral_run_seeds_args_when_a_task_reads_
    /// the_synthetic_args_task`). Before this fix, ANY config declaring
    /// that read hard-failed `interpret` on this CLI path — this is the
    /// regression test for the fix, not just new-feature coverage.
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

    /// The no-args case must still resolve cleanly (an empty string, not a
    /// dangling-reference failure) — mirrors `ephemeral_run_with_empty_
    /// args_still_resolves_a_task_that_reads_the_reserved_id` on the ACP side.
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

    /// Find a file named `name` anywhere under `dir` (the step json lives
    /// one phase-subdirectory deep — `steps/<phase-task-id>/<step-id>.json`
    /// — and this test doesn't want to hardcode that shape).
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

    /// (#1685 QA MUST-FIX 2) `darkmux mission launch pr-merge` must leave
    /// the SAME `gh.verb.executed` audit record `acp_panel::run_ephemeral`
    /// emits for the identical config launched from the panel — before this
    /// fix, `check_cmd` and the args-injection wiring covered this
    /// entry point, but NOTHING emitted the audit record after: a bare
    /// `darkmux mission launch pr-merge` executed the merge, gated only by
    /// the tty prompt, with zero trace in `/flow`. The gated step here is
    /// DECLINED (cargo test's stdin/stdout are never real terminals, so
    /// `cli_gate_handler` resolves to `refusal_handler`, which fails
    /// closed) — proving `confirmed: false` and `success: false` land in
    /// the payload for a real, non-approved attempt, not just a happy path
    /// this launcher never actually exercises without Docker.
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

    /// The inverted case (red-prove): a config with NO `cmd` running
    /// through the SAME generic tail path (`emit_launch_cmd_audit` is
    /// called unconditionally there and must no-op) never emits this
    /// record — mirrors `acp_panel::run_ephemeral_emits_no_audit_record_
    /// for_a_non_cmd_config`.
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

    /// (#1893) The generic gate-less launch path's exit code for
    /// `MissionOutcomeStatus::Degraded` is unpinned: `Clean` and `Error`
    /// both have coverage (this file's cmd-gate tests drive `Error` to exit
    /// 1 already), but nothing drives `launch()` with a config that mixes a
    /// completed step and an errored one in the same run — the shape
    /// `build_envelope` maps to `Degraded`, and the shape every
    /// operator-authored `cmd` panel config (`pr-list`, `pr-info`,
    /// `pr-approve`, `pr-merge`) actually produces on a partial run. Two
    /// independent, ungated tasks in one phase — one succeeds, one fails —
    /// so the scheduler runs both to completion regardless of the other's
    /// outcome.
    ///
    /// Mutating the `Degraded` arm from `=> 0` to `=> 1` in `mission_launch`'s
    /// exit-code match must fail this test.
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

    // ── Generic launch path — freeform (no dispatch, no Docker) ────────

    /// All mission ids currently minted under the test's isolated crew root
    /// (`missions_dir()`'s per-mission SUBDIRECTORIES — see
    /// `crew::lifecycle::mission_path`'s own doc), sorted for a stable
    /// comparison order. (#1503) Since a mission id is no longer derivable
    /// from its inputs, tests recover the minted id(s) by reading the
    /// isolated crew root back, rather than re-deriving what `launch`
    /// itself minted.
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

    /// The single mission id minted so far — panics if zero or more than
    /// one exists, so a test asserting "exactly one launch happened" fails
    /// loud on a miscount rather than silently reading the wrong mission.
    fn single_mission_id() -> String {
        let ids = all_mission_ids();
        assert_eq!(ids.len(), 1, "expected exactly one minted mission, found {ids:?}");
        ids.into_iter().next().unwrap()
    }

    /// (#1641) Every flow record written to the isolated `DARKMUX_FLOWS_DIR`
    /// so far, across every per-day JSONL file `LaunchTestGuard` set up —
    /// read raw off disk rather than through any in-process buffer, so this
    /// exercises the SAME on-disk shape a real `mission-graph` page's
    /// backfill fetch would see.
    /// Whether a written record is a run bookend (`run.*`).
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

        // (#1503) The run id is minted fresh, never derived from (the
        // empty) inputs — recover it from disk rather than re-deriving it.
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

        // (#1503) `spec` records the grouping key: this config, zero inputs.
        let expected_fingerprint = spec_fingerprint(&BTreeMap::new()).unwrap();
        assert_eq!(
            mission.spec,
            Some(MissionSpec {
                config_id: "freeform-test-mission".to_string(),
                inputs_fingerprint: expected_fingerprint.clone(),
                // (#1562) This test launches a USER-tier config (it writes the
                // config into the user mission-configs dir), so the recorded
                // origin must be UserConfig — the named-work classification.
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

        // No MissionEnvelope for a freeform launch — nothing executed, so
        // finalize_mission never ran.
        assert!(crew::lifecycle::load_envelope(&mission_id).unwrap().is_none());

        // (#1503) The core behavior change: a relaunch with IDENTICAL
        // (empty) inputs mints a DISTINCT run — never reuses/reopens the
        // prior one — but the two runs still GROUP (equal `spec`).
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

    /// (#1918) Two missions launched from the SAME config must NOT share a
    /// step-lifecycle `session_id`. Before #1918 a task session was a
    /// literal string straight out of the mission config document — byte-identical across every launch
    /// of the same config (`crates/darkmux-crew/src/scheduler.rs`'s
    /// `step_lifecycle_record` doc names this exact collision) — so
    /// `darkmux-serve`'s flow index, keyed by `session_id` ALONE, folded
    /// every mission that ever ran this config into ONE bucket (98 records
    /// / 49 distinct `mission_id` / 1 `session_id`, measured live on the
    /// reporting machine). The pre-#1918 `mission_id` backfill (#1641,
    /// this test's own former name) stamped the RIGHT mission id onto each
    /// record, but that alone did not help: the flow index's KEY is
    /// `session_id`, so the AGGREGATE itself — role, model, timestamps,
    /// liveness — stayed cross-contaminated across every mission sharing
    /// the bucket even though each record still carried its own correct
    /// `mission_id`.
    ///
    /// Every session is now minted in its run (`SessionId`), and the
    /// scheduler is handed the launch's run. This test proves BOTH
    /// directions: two runs of the same config now mint DIFFERENT session
    /// ids for the same task (the actual fix), and one run's OWN
    /// step-lifecycle records still share exactly ONE session id so a
    /// step's start/complete/timing records keep grouping (the direction
    /// an over-eager fix could break).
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

        // Every "step start"/"step complete" record the scheduler emitted
        // across BOTH runs, straight off the isolated flow sink.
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

        // mission_id continues to disambiguate every record (#1641,
        // unchanged by this fix).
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

        // The direction an over-eager fix could break: ONE mission's own
        // step-lifecycle records (its `s1` start + complete) must still
        // share exactly ONE session_id, so they keep grouping.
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

        // The actual fix under test: the SAME task, run in TWO different
        // missions, must mint DIFFERENT session ids — the #1918 collision
        // surface closed.
        assert_ne!(
            first_sessions, second_sessions,
            "two missions launched from the SAME config must mint DIFFERENT session ids \
             for the same task — this is the #1918 collision surface"
        );

        // Each session id must carry its OWN mission's identity: a session
        // names its run.
        for sid in &first_sessions {
            assert!(sid.contains(&first_id), "session id `{sid}` must carry mission `{first_id}`'s own identity");
        }
        for sid in &second_sessions {
            assert!(sid.contains(&second_id), "session id `{sid}` must carry mission `{second_id}`'s own identity");
        }

        // `handle` (the plain step id) is unaffected by this fix — still
        // just `s1` for both missions.
        let handles: std::collections::BTreeSet<&str> =
            step_records.iter().filter_map(|r| r.get("handle").and_then(|v| v.as_str())).collect();
        assert_eq!(
            handles,
            std::collections::BTreeSet::from(["s1"]),
            "both runs' step-lifecycle records must share the SAME handle, got {handles:?}"
        );
    }

    /// (#1877, final wiring step) A generic Tier-1 mission launched the
    /// ordinary way (through `launch()` itself, not a hand-rolled
    /// scheduler call) also reaches the flow stream with a "step timing"
    /// record, and it carries this run's real `mission_id` the same way
    /// every other scheduler-authored record does (`get_or_insert`, see
    /// `launch`'s own `emit` closure). This is the sibling of the
    /// coder-phase acceptance test above, proving the wiring is generic
    /// (every mission through `run_step_graph`), not coder-phase-specific.
    ///
    /// **Proved failing first**: same mechanism as the coder-phase test.
    /// With `apply_step_terminal`'s `emit(step_timing_record(...))` call
    /// removed, `timing` here is empty and the length assertion fails.
    /// Observed directly while writing this test.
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
        // `procedural.shell` never reports item counts. The honesty
        // contract (`StepRecord::items_in`/`items_out`, both `Option`)
        // means they must be ABSENT from the wire shape, not a fabricated
        // zero.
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

        // (#1503) Relaunch: same config, same (empty) inputs -> mints a
        // FRESH run id. The implicit reopen-of-a-terminal-mission path is
        // gone — a relaunch is a new run, never a rendezvous with a prior
        // one.
        let exit = launch("freeform-test-mission", None, &[], None).unwrap();
        assert_eq!(exit, 0);
        let ids = all_mission_ids();
        assert_eq!(ids.len(), 2, "relaunch after close must mint a SECOND mission, never reopen the first");
        let new_id = ids.into_iter().find(|id| id != &mission_id).unwrap();
        assert_ne!(new_id, mission_id, "relaunch must mint a NEW id, never reuse the terminal one");

        let new_mission: Mission =
            serde_json::from_str(&std::fs::read_to_string(crew::lifecycle::mission_path(&new_id)).unwrap()).unwrap();
        assert_eq!(new_mission.status, MissionStatus::Active, "the new run starts Active");

        // The prior (closed) mission is untouched by the relaunch.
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
        // `note` is declared (an undeclared input is refused) and ignored, so
        // supplying it only varies the fingerprint.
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

        // (#1503) The load-bearing behavior different inputs now drive:
        // distinct SPEC fingerprints (distinct groups), not distinct ids
        // (every launch already gets a distinct id regardless of inputs).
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
        // `coder-phase` is embedded — resolves with no user-tier file at all
        // (this test never writes one), and declares workdir/branch/base as
        // required inputs the operator hasn't supplied.
        let err = launch("coder-phase", None, &[], None).expect_err("missing required inputs must bail");
        let msg = err.to_string();
        assert!(msg.contains("workdir"), "{msg}");
        assert!(msg.contains("branch"), "{msg}");
        assert!(msg.contains("base"), "{msg}");
        assert!(msg.contains("--param"), "expected a copy-pasteable --param example: {msg}");
        assert!(msg.contains("Example --input file"), "expected a copy-pasteable --input example: {msg}");
        assert!(!msg.contains("`mission_id`:"), "mission_id is launcher-supplied, never asked of the operator: {msg}");

        // Nothing minted for any coder-phase-derived id.
        let missions_dir = crew::loader::missions_dir();
        assert!(
            !missions_dir.is_dir() || std::fs::read_dir(&missions_dir).unwrap().next().is_none(),
            "a missing-inputs bail must not mint anything"
        );
        let _ = guard;
    }

    /// (F8) A workspace-spec input naming a directory (or nothing) is refused
    /// before the mint and before `--dry-run` returns, naming the input.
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
        // (#1959) `coder-phase` names real inputs so the required-inputs
        // gate above passes; `--dry-run` (a synthetic `dry_run=true`
        // param, exactly what the CLI layer injects) must then resolve +
        // validate everything a real launch would, print the graph, and
        // mint NOTHING — no mission.json, no flow records.
        let guard = LaunchTestGuard::new();
        let exit = launch(
            "coder-phase",
            None,
            &[
                "workdir=/tmp/darkmux-dry-run-does-not-need-to-exist".to_string(),
                "branch=feature/x".to_string(),
                "base=main".to_string(),
                "dry_run=true".to_string(),
            ],
            None,
        )
        .expect("a dry run must succeed even though workdir was never touched");
        assert_eq!(exit, 0);
        assert!(all_mission_ids().is_empty(), "a dry run must mint no mission");
        let _ = guard;
    }

    /// (#2513) The dry-run report, byte for byte: every branch the renderer
    /// takes (a launcher-supplied input, a string and a non-string value, a
    /// phase's display name, a task's role, depends_on and reads, a task
    /// with none of them), plus the empty config's `(none)`/`(no phases)`.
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

    /// (F8) The live shape: `review --dry-run` with `workspace=<a directory>`
    /// is refused, naming the param, and mints nothing.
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
        // (#1959) `--dry-run` short-circuits AFTER input validation, not
        // before — the same missing-input bail a real launch would hit.
        let guard = LaunchTestGuard::new();
        let err = launch("coder-phase", None, &["dry_run=true".to_string()], None)
            .expect_err("a dry run must still bail on missing required inputs");
        let msg = err.to_string();
        assert!(msg.contains("workdir"), "{msg}");
        assert!(all_mission_ids().is_empty());
        let _ = guard;
    }

    // ── (#2386 MF1/MF3) declared-but-unreferenced input ("inert knob") ──
    // on the real `launch()` path, not just `check_supplied_inert_inputs`
    // in isolation — proving the checks actually fire from their real call
    // site, not only that the pure function they call is correct.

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

    /// (#2386 MF1) `check_supplied_inert_inputs`'s call site in `launch()`
    /// is unpinned without this — deleting the call (or passing it the
    /// wrong set) leaves the bin suite green. An operator-supplied `--param
    /// knob=1` naming an input NO step references must bail, pre-mint,
    /// naming `knob` — on the real launch path, with a real on-disk
    /// mission config (not `check_supplied_inert_inputs` called directly).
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

    /// A step config the schema gate passes (`"{{draws}}"` is a reference) but
    /// its kind refuses once the launch's `--param` is substituted is refused
    /// before anything mints, `--dry-run` included, naming the step, the key
    /// and the rule.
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

    /// (#2386 MF3) The mirror case: `knob` is declared with a `default`
    /// and the operator never named it on `--param`/stdin. Before the
    /// MF3 fix, `apply_input_defaults` ran BEFORE the supplied-set was
    /// captured, so the defaulted value looked operator-supplied and this
    /// exact launch was refused — unlaunchable even under `--dry-run`,
    /// over a value the operator never touched. Must now succeed (the
    /// WARN path, not the refusal path).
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

    /// The launch-time step-config check must see the same `mission_id` the
    /// mint injects: a `mods.gate` whose `for_key` is `{{mission_id}}` is a
    /// config the real mint runs, so `--dry-run` must not refuse it.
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

    /// (#2386 C7) One message per input: an operator-supplied inert input
    /// must not ALSO print the declared-inert WARN before the refusal
    /// names it. `declared_inert_input_warning` (the WARN body) is a
    /// separate concern tested directly below; the guard the call site
    /// applies (`operator_supplied.contains(&name)` skips the WARN loop
    /// entirely) is proven by `launch_refuses_an_operator_supplied_input_
    /// no_step_references` above bailing with the refusal's own wording
    /// ("would change nothing about this run") rather than the WARN's
    /// ("supplying it would do nothing").
    #[test]
    fn c7_refusal_wording_differs_from_the_warn_wording_so_the_two_are_distinguishable() {
        let warn = declared_inert_input_warning("cfg", "knob", false);
        assert!(warn.contains("supplying it would do nothing"), "{warn}");
        assert!(!warn.contains("would change nothing about this run"), "{warn}");
    }

    /// (#2386 MF3) The two declared-inert WARN wordings are distinct and
    /// each names the input.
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

    /// (review C5) Both shipped plan configs name their spec through the
    /// `workspace` input, and a clean spec passes the launch check.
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

    // ── coder-phase wiring — registration only, never a live dispatch ──
    // (mocked dispatches only, never real LMStudio — the actual
    // `MissionCoderStepKind::run` dispatch is exercised, mocked, by
    // `crates/darkmux-crew/tests/mock_dispatch_proof.rs` against the SAME
    // underlying `crew::dispatch::dispatch` primitive this module reuses
    // unchanged; a live coder-phase dogfood dispatch is the release-gate
    // discipline's job per CLAUDE.md, not a `cargo test`-embedded one.)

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

        // (#1530 Packet 3b-1) `register_coder_phase_kinds` now stamps the
        // coder step's own `message`/`timeout_seconds`/`image` onto
        // `Step.config` — it needs `steps` to contain the interpreted
        // graph's `<real-phase-id>-coder-step` entry, the same convention
        // `coder_phase_gate_outcome` already assumes. The built-in
        // `coder-phase` config's only phase doc id is `"build"`.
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
        // (#1530 — one global step-kind registry) `register_coder_phase_kinds`
        // no longer registers the three kinds itself — it now assumes the
        // caller already did, exactly what `all_step_kinds` does in
        // production. Mirror that here.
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
        // The coder run's session is its phase's, in this mission.
        assert_eq!(
            handles.session,
            SessionId::phase(RunId::mission(mission_id.as_str()).unwrap(), handles.real_phase_id.as_str()),
        );
        // (#1546) The build-time-stamp ↔ run-time-read seam. The launcher
        // stamps `injected_budget_chars` here; `MissionCoderStepKind::
        // run_streaming` `.expect()`s it. Nothing else pins the two sides to
        // the same key, so a rename on either one is a worker-thread panic
        // inside a live mission — after the worktree exists and the mission
        // has minted. Pin the key at the point it's written.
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

    /// (#2905) Registers the built-in `coder-phase` graph for role `coder` and
    /// returns the `injected_budget_chars` stamped on the coder step.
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

    /// (#2905) The coder step dispatches role `coder` with no `--profile`, so
    /// its model comes from `role_profiles.coder` when mapped. The brief
    /// budget stamped at registration must be sized from that SAME profile's
    /// window, not `default_profile`'s.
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
        // (#1530 — one global step-kind registry) The precondition check
        // this function now runs first needs these ids present — see the
        // sibling test above — so the missing-input bail (what this test
        // actually pins) is the one that fires, not the precondition one.
        register_coder_phase_step_kinds(&registry).unwrap();
        // (#1530 Packet 3b-1) The missing-input bail fires before
        // `register_coder_phase_kinds` ever touches `steps` — an empty map
        // is sufficient here.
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
        // (#2131 review round 2, MUST-FIX 1 — regression proof) `launch()`'s
        // `register_coder_phase_kinds` `Err` arm used to call
        // `reconcile_and_finalize_on_error` directly and `return Err(e)`
        // WITHOUT going through `guard.close` — the still-armed guard's
        // `Drop` then ran the abort writer a SECOND time, and
        // `finalize_mission` (inside `reconcile_and_finalize_on_error`)
        // overwrites `envelope.json` unconditionally — the operator lost
        // the real registration error in favor of the guard's generic
        // "aborted before a terminal outcome was recorded" text. This test
        // mirrors that exact arm against two separate mission instances:
        // one exercising the buggy shape (reconcile called directly, guard
        // left armed to Drop) to prove it clobbers, and one exercising the
        // fixed shape (`guard.close(...)`, this function's own current
        // code) to prove the informative envelope survives.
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
            // Pre-fix shape: reconcile runs with the REAL error, then the
            // still-armed guard drops and its generic abort writer runs a
            // second time on top of it.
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

    // ── Gate outcome map (#1284 review round 1, must-fix 1) — mirrors ──
    // coder_phase::run's own post-graph decision, pinned per condition.
    // Slots + step statuses are scripted (mocked dispatches only); the
    // load-bearing assertions are the exit code AND the phase staying
    // Running (ship-able), never auto-finalized past the sign-off gate.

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
            // (#1530 Packet 3b-1) `coder_phase_gate_outcome` (the only
            // consumer of `scripted_gate_fixture`'s output) never reads
            // `context` — it's scripted here purely to satisfy the struct's
            // field list.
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

    /// Seed a Running mission+phase so the gate tests can assert the end
    /// state is still Running (ship-able) after the outcome decision.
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

        // (#1530 Packet 2) A fixture-scripted registry — `scripted_step`'s
        // placeholder `"mission.test"` kind resolves to nothing real, so
        // `resolve_gate_step_id` falls back to the `"<phase>-verify-step"`
        // convention (its own doc's best-effort clause).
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

    #[test]
    #[serial_test::serial]
    fn gate_outcome_indeterminate_verdict_exit_3_never_reads_as_a_pass() {
        // (#swarm-4) An UNREADABLE review — `parse_signoff` yields
        // `indeterminate` when the dispatch text carried no severity
        // markers and no clean marker (empty/truncated reply, or a marker
        // style the parser doesn't know; observed in production during
        // #66's dogfood). Before this arm the gate checked only
        // `block > 0`, so this fell through to the SAME "✓ ready for
        // sign-off" + exit 0 as a genuinely clean review — the operator
        // shipped code that was never actually reviewed. It must take the
        // exit-3 "manual review required" posture, with the phase left
        // Running so the operator's next move (re-run QA or adjudicate)
        // stays open.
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

    /// Test-setup git without the operator's global or system config or
    /// the session's injected settings.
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

    /// A coder worktree (`seed` shapes the base repository before it is
    /// committed, `work` is what the coder leaves in the worktree), reviewed
    /// by the REAL review with only the model scripted to reply "No
    /// findings", then run through the real gate: its exit code, the
    /// review, and the prompt the reviewer was given.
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
                execution: None,
                out_dir: None,
                trajectory: None,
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

    /// (#3740 review 4) End to end through the gate: a coder worktree whose
    /// only change is a file inside an uninitialized submodule's path. The
    /// real review runs (only the model is scripted, and it says "No
    /// findings"); the change is not measured, so the gate HOLDS (exit 3)
    /// whatever the reviewer replied, never "ready for sign-off". (review 5)
    /// And the review is recorded `indeterminate`, never `clean`: the
    /// verdict is decided once, in phase review, and every record and the
    /// step's output carry it.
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

    /// Write `files` (path, content) under `dir`, making parents.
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

    /// A directory, the `.gitignore` its tool writes there, and its files.
    type ToolRun = (&'static str, &'static str, &'static [(&'static str, &'static str)]);

    /// The files each tool writes, recorded from real runs (and, where no
    /// run was possible here, the tool's source), so these fixtures cannot
    /// drift from what the tools do:
    /// - `python3 -m venv --without-pip` (CPython 3.14.5, macOS):
    ///   `.gitignore bin/ include/ lib/ pyvenv.cfg`
    /// - virtualenv 20.21 `--no-seed` (macOS): `.gitignore .Python bin/
    ///   lib/ pyvenv.cfg`; virtualenv 21.x adds `CACHEDIR.TAG`
    ///   (`create/creator.py` on main; a 21.16 run in review 7)
    /// - pytest 8.4.2 `--nf --sw` on a failing test: `.gitignore
    ///   CACHEDIR.TAG README.md v/cache/lastfailed v/cache/nodeids
    ///   v/cache/stepwise`
    /// - mypy (`build.py`): `.gitignore CACHEDIR.TAG missing_stubs 3.14/`
    /// - ruff (`crates/ruff/src/cache.rs`): `.gitignore CACHEDIR.TAG
    ///   <version>/`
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

    /// (#3740 review 8) Tool-written directories that ignore themselves
    /// (pytest, venv, virtualenv, mypy, ruff), laid out exactly as each
    /// tool writes them ([`TOOL_RUNS`]), are new ignored content under a
    /// new ignore file: the gate holds (exit 3), recorded `indeterminate`,
    /// and never names a cache as safe. No tool signature is trusted: the
    /// one-time remedy is to ignore them in the base branch.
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

    /// (#3740 review 8) The not-measured remedy names the exact base-branch
    /// `.gitignore` lines when there are some, says why that is enough, and
    /// always offers the manual sign-off.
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

    /// (#3740 review 8) The same tool directories when the base branch
    /// already ignores them: the change's ignore rules are unchanged, so the
    /// review stays measured and reaches sign-off. This is the one-time
    /// remedy the hold names.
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

    /// (#3740 review 7) pytest's exact `.gitignore` over code pytest never
    /// writes: a new `tests/` holding `v/main.rs` (cargo builds
    /// `tests/*/main.rs`), and a real-named `.pytest_cache` with an extra
    /// file under `v/`, and pytest's exact files in a directory not named
    /// `.pytest_cache`. None is a tool cache; the gate holds or shows the
    /// code, and never names a cache.
    #[test]
    #[serial_test::serial]
    fn gate_outcome_pytest_signature_over_other_files_is_not_a_cache() {
        // The last: pytest's exact files in a directory not named
        // `.pytest_cache`; only the name rule refuses it.
        const PLANTED: &str = "fn main() { println!(\"PLANTED RAN\"); }\n";
        let probes: [ToolRun; 5] = [
            ("tests", PYTEST_IGNORE, &[("v/main.rs", PLANTED)]),
            (".pytest_cache", PYTEST_IGNORE, &[("v/main.rs", PLANTED)]),
            (".pytest_cache", PYTEST_IGNORE, &[("v/cache/planted", PLANTED)]),
            ("tests", PYTEST_IGNORE, &[("v/cache/lastfailed", PLANTED)]),
            // (review 8) A fake venv: cargo builds `tests/bin/main.rs`.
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

    /// (#3740 review 6) A tool's exact `.gitignore` in a directory that is
    /// not that tool's own layout hid everything beside it: a venv made in
    /// a directory holding tracked code or new code, or a pytest signature
    /// planted beside new code. None is a tool cache: the new code is shown
    /// to the reviewer, and where the directory also holds directories git
    /// did not walk (a venv's `bin/`, `lib/`) the gate holds.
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

    /// (#3740 review 5) A self-ignoring directory whose `.gitignore` is NOT
    /// exactly a known tool's (here: pytest's header with one more line, and
    /// a bare `*`) stays conservative: the gate holds.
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

    /// (#1530) A coder-phase graph that declares no verify step must ERROR
    /// with the naming contract named — not panic.
    ///
    /// `resolve_gate_step_id` fails OPEN by design (no step declares
    /// `is_gate()` -> it returns the `<phase>-verify-step` fallback), so
    /// before this check the fallback id went straight into `steps[&id]` and
    /// the operator got a bare `BTreeMap` panic: no step id, no config, no
    /// fix. "A coder phase without QA" is an ordinary composition now that
    /// launching routes on step KINDS rather than a config id.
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
        // The composition under test: the verify step simply isn't there.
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

    /// (review C5 follow-up) A workspace path that comes only from the
    /// input's document DEFAULT is checked too: the spec check runs after
    /// defaults land, still before minting and before `--dry-run`.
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

    // ── source_input/ticket hydration (#1284 review round 1, must-fix 2) ─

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

        // (#1503) The run id is minted fresh, not the bare config id —
        // recover it from disk.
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

    // ── run id minting is unique, never derived from inputs (#1503) ─────

    #[test]
    fn zero_input_launch_still_mints_a_config_id_prefixed_run_id() {
        // (#1503) A run id is never derived from inputs at all now — zero
        // inputs no longer collapses onto the bare config id (that
        // must-fix-3 concern doesn't apply once every launch mints
        // uniquely); it's still config-id-PREFIXED for readability.
        let id = mint_run_id("draft-blog-post").unwrap();
        assert!(id.starts_with("draft-blog-post-"), "a minted id is still config-id-prefixed, got {id}");
        assert_ne!(id, "draft-blog-post", "a minted id is never the bare config id — every launch is unique");
    }

    // ── gate-arm failure predicate (#1433 follow-up) ────────────────────

    #[test]
    fn gate_predicate_finalizes_only_the_no_gate_failures() {
        // Failure exits that never reached a reviewable gate: reconcile.
        assert!(gate_outcome_reached_no_gate(&Err(anyhow!("worktree bail"))));
        assert!(gate_outcome_reached_no_gate(&Ok(1)), "coder dispatch error finalizes");
        // Gate exits PROPER must NOT finalize. Ok(2) is the load-bearing pin:
        // a regression to `Err(_) | Ok(1) | Ok(2)` would close the mission
        // under QA-blockers before sign-off (#1463) — this line is what
        // fails on that regression.
        assert!(!gate_outcome_reached_no_gate(&Ok(0)), "clean gate holds for sign-off");
        assert!(!gate_outcome_reached_no_gate(&Ok(2)), "QA-blockers gate holds for fix, never finalizes");
        assert!(!gate_outcome_reached_no_gate(&Ok(3)), "QA-unavailable gate holds for manual review");
    }

    // ── pre-mint coder-input check (#1284 review round 1, consider 11) ──

    #[test]
    #[serial_test::serial]
    fn user_config_with_coder_kinds_but_no_inputs_bails_before_minting() {
        let guard = LaunchTestGuard::new();
        // A user-authored config that uses mission.* kinds WITHOUT
        // declaring workdir/branch/base as inputs — the generic
        // required-inputs gate can't catch it; the pre-mint check must.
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

    // ── Pure-function unit coverage (no filesystem) ─────────────────────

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
        // (#1503) `mint_run_id` takes no inputs at all — it can't derive
        // anything from them. Two mints of the SAME config id must never
        // collide, and the result must satisfy `fleet::validate_identifier`'s
        // charset ([a-z0-9_-]).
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
        // (#1503) The grouping key: same inputs -> same fingerprint (runs
        // group); different inputs -> different fingerprint (distinct
        // groups) — the exact behavior the old `derive_mission_id` used to
        // give the mission ITSELF, now demoted to metadata.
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

    /// (#2310 P4e review, item 4) The three rules `apply_input_defaults`
    /// owns, each with a mutation that kills exactly one of them:
    ///
    /// - a declared default is injected — delete the `or_insert_with` and
    ///   `defaulted` is absent;
    /// - a SUPPLIED value wins, including a supplied empty string — swap
    ///   `or_insert_with` for `insert` and `supplied` becomes `"9"`;
    /// - an `ignored: true` input is NEVER defaulted — delete the
    ///   `continue` and `ignored_with_default` appears, which then makes
    ///   the launcher warn "input `x` is ignored" on every launch about an
    ///   input the operator never typed.
    ///
    /// That last one is why it is tested here rather than left to the
    /// integration tests: its failure is a spurious WARNING, not a wrong
    /// value, so nothing downstream goes red.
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

    /// (#3074) A whole-number input refuses text that is not one at launch,
    /// before anything is minted: `review`'s `mod_wait_seconds` lands inside
    /// a wait script, so a quote or a `;` in it must never get that far.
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

    /// (#1530) Structural conformance: every step kind the SHIPPED mission
    /// configs declare must be in the known-kind union `launch` feeds to
    /// `MissionConfig::validate` — the Tier-1 builtins plus the launch-owned
    /// coder-phase and crawl-family kinds. A kind missing from that union
    /// doesn't fail: it emits a `Warning` per step, so every launch of that
    /// config prints a spurious "unknown step kind" line and erodes a
    /// loud-validation surface. A step kind added to a shipped document
    /// without registering it hit exactly that once, caught only by review;
    /// this pins the registry against the documents instead of against a
    /// reviewer noticing. Reads the embedded
    /// templates directly (never `mission_config::load`, which would prefer a
    /// user-tier copy and make the test machine-dependent).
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

        // (#1530 — one global step-kind registry) `known` now comes straight
        // from `all_step_kinds`'s real registry — the SAME one `launch`
        // validates every config against — rather than a hand-maintained
        // union of `CODER_PHASE_TIER3_KINDS`/`REVIEW_TIER3_KINDS` that could
        // silently drift from what the registry can actually construct.
        // This makes the test STRICTLY stronger: it now also fails if a kind
        // is listed in one of those consts but was never actually
        // registered (previously invisible to this test, since the old
        // `known` list was built from the consts directly, not the registry).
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

    /// The step-config gate's promise covers every kind darkmux ships: a
    /// registered kind with no config struct would take any config
    /// unchecked, and a struct with no registered kind is checking nothing.
    /// `all_step_kinds` is the production registry, so this pins the two
    /// lists to each other.
    #[test]
    fn every_registered_step_kind_has_a_config_struct_and_every_struct_a_kind() {
        let registry = all_step_kinds().expect("all_step_kinds must build cleanly in a test process");
        let mut registered = registry.ids();
        registered.sort();
        let mut typed: Vec<String> = crew::step_config::ConfigKind::ALL.iter().map(|k| k.id().to_string()).collect();
        typed.sort();
        assert_eq!(registered, typed);
    }

    /// `darkmux-crew`'s `records_gather` scan reads a `dispatch.unit` outcome's
    /// `result` to tell a unit that REVIEWED its windows from one the thermal
    /// breaker skipped before it ever dispatched (#2454). It cannot depend on
    /// `darkmux-lab`, so it keeps its own copy of the skip marker
    /// (`UNIT_RESULT_THERMAL_STOP`); this test lives here because `src/` is
    /// the one place that sees both crates' real constants. Drift is silent
    /// AND produces a false claim rather than a mere blind spot: a skipped
    /// unit would go back to counting as covered, so a posted review would
    /// assert coverage of hunks a thermally shortened run never looked at.
    /// (The kind ids the scan matches are `ConfigKind` ids, and the registry
    /// conformance test proves each is registered.)
    #[test]
    fn records_gather_thermal_stop_marker_matches_the_lab_constant() {
        assert_eq!(
            crew::step_kinds::UNIT_RESULT_THERMAL_STOP,
            darkmux_lab::crawl::unit_step::THERMAL_STOP,
            "records.gather's local literal has drifted from darkmux-lab's real `THERMAL_STOP`: \
             thermally-skipped units would silently count as reviewed coverage again"
        );
    }

    /// (#1530 — one global step-kind registry; #2310 P4d) The payoff this
    /// packet exists to deliver: a config whose GRAPH names BOTH a
    /// coder-phase step (`mission.coder`) and a crawl/review planning step
    /// (`plan.sites`) resolves EVERY kind against `all_step_kinds`'s single
    /// shared registry — never a real built-in document shape, but exactly
    /// the capability that was structurally impossible while each pipeline's
    /// dedicated launcher built its own PARTIAL registry. (The review
    /// family's own Tier-3 kinds retired with the funnel launcher in
    /// #2310 P4d; the crawl-shared kinds took their place in this test.)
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

        // The SAME validation pass `launch` runs on every config: a step
        // whose kind isn't in `known_kinds` produces an "unknown step kind"
        // warning (`mission_config::validate`'s own doc). Neither
        // `mission.coder` nor `plan.sites` should trigger one — both
        // resolve against this ONE registry.
        let findings = cfg.validate(&known_kinds);
        let kind_warnings: Vec<_> =
            findings.iter().filter(|f| f.message.contains("unknown step kind")).collect();
        assert!(
            kind_warnings.is_empty(),
            "a graph naming both a coder-phase kind and a crawl-shared kind must produce no \
             \"unknown step kind\" warnings against ONE shared registry — got: {kind_warnings:?}"
        );

        // And each kind resolves to a real, constructible `StepKind` through
        // that SAME registry instance (not merely absent from the warning
        // list — actually gettable).
        assert!(registry.get("dispatch.internal").is_ok(), "dispatch.internal must resolve");
        assert!(registry.get("mission.coder").is_ok(), "mission.coder must resolve");
        assert!(registry.get("plan.sites").is_ok(), "plan.sites must resolve");
    }

    /// Every embedded built-in config, parsed from its template file, so a
    /// config added later cannot escape the wiring check.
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

    /// (#2312) Every built-in is wired consistently with its kinds' declared ports.
    #[test]
    fn every_builtin_config_validates_clean_against_the_kinds_ports() {
        for (id, value) in builtin_configs() {
            let errors = wiring_errors(&value);
            assert!(errors.is_empty(), "built-in `{id}` must validate clean: {errors:?}");
        }
    }

    /// (#2312) The static shape: a `dispatch.unit` whose own `config.plan` names
    /// the plan has no producer task and validates clean; with no `config.plan`
    /// and no producer it is refused.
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

    /// (#2312) Rewire `crawl`'s growth to a `procedural.shell` producer: the
    /// unit's plan would be shell text, so the config is refused naming both
    /// tasks and both kinds. (Probed on main first: such a config mints, then
    /// every unit fails reading its plan, "missing field `kind`".)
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

    /// (#1549) The overrides must reach a coder-phase-shaped graph even when
    /// the config is NOT named `coder-phase` and its tasks are NOT named
    /// `build-coder`/`build-verify`. Both literals used to gate this, while
    /// EXECUTION already routed structurally — so a copied config ran fine
    /// but persisted no `Task.workdir`, and `resolve_run_workdir` then sent
    /// `mission finalize`/`abort` to the derived path instead of the
    /// operator's actual worktree. Silent, and worse for `abort`.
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

        // The verify task's workdir is the one `resolve_run_workdir` reads
        // back, so finalize/abort target the real worktree.
        let verify = params
            .task_overrides
            .get("qa")
            .expect("the task declaring `mission.verify` must receive the workdir override");
        assert_eq!(verify.workdir.as_deref(), Some(std::path::Path::new("/tmp/some-other-tree")));

        // (#3457) The worktree task records the launch branch: the one name
        // finalize/abort may force-delete.
        collected.insert("branch".to_string(), serde_json::json!("feature/x"));
        let params = build_launch_params(&cfg, &BTreeMap::new(), &collected, Some(std::path::Path::new("/main/repo")));
        let wt = params.task_overrides.get("wt").expect("the task declaring `mission.worktree` records the branch");
        assert_eq!(wt.branch.as_deref(), Some("feature/x"));
        assert_eq!(wt.repo_root.as_deref(), Some(std::path::Path::new("/main/repo")), "and the main repo it comes from");

        // And a graph with none of the coder-phase kinds still gets nothing.
        let plain = config_with_kind("something", "dispatch.internal");
        assert!(build_launch_params(&plain, &BTreeMap::new(), &collected, Some(std::path::Path::new("/main/repo"))).task_overrides.is_empty());
    }

    // ── #1530: review routes STRUCTURALLY (by its kinds), not by id ──

    fn config_with_kind(id: &str, kind: &str) -> MissionConfig {
        // Minimal graph carrying one step of `kind`; other fields default.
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

    /// (#1635) Killed a mutant `cargo-mutants` found surviving in
    /// `lazy_start_phase_for_step`: flipping `||` to `&&` in the guard
    ///
    /// ```ignore
    /// if phase_id.is_empty() || !started.insert(phase_id.to_string()) {
    /// ```
    ///
    /// changed when a phase starts, and NO test noticed — every phase test
    /// passes a non-empty id, so the empty-string arm was unconstrained.
    ///
    /// An empty `phase_id` is not hypothetical: the generic launcher's persist
    /// closure derives it via `.unwrap_or_default()` when a step's task is not
    /// in the map, so a graph with a dangling task reference reaches here with
    /// `""`. Under the mutant that would `phase_start("")` and mint lifecycle
    /// records against a phase that does not exist.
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

        // The other arm of the same guard: a real id starts exactly once.
        assert!(lazy_start_phase_for_step("some-mission", "p1", NodeStatus::Running, &mut started));
        assert!(
            !lazy_start_phase_for_step("some-mission", "p1", NodeStatus::Running, &mut started),
            "a second step in the same phase must not re-report it as newly started"
        );
    }

    /// (#1632) The invariant, asserted at the LIFECYCLE level rather than for
    /// one launcher's phase count.
    ///
    /// Phases are strictly linear (#1341), so at most ONE may be Running at any
    /// instant. #1620 fixed that for the review launcher and left the generic
    /// one — every non-review config, including coder-phase and anything from
    /// the retired `mission propose` verb — starting phases it never closed. The board then read
    /// `0/N` for the whole run and jumped to `N/N`, indistinguishable from a
    /// mission that never started.
    ///
    /// The old test walked p1 -> Running, p2 -> Running and asserted nothing
    /// about p1 closing, so it PASSED while demonstrating the defect. This one
    /// asserts the property that makes the defect impossible, and it holds for
    /// any launcher that drives phases through these two helpers.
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

        // Phase 1 goes live.
        assert!(lazy_start_phase_for_step(mission_id, &order[0], NodeStatus::Running, &mut started));
        lazy_close_prior_phases(mission_id, &order, &order[0], &mut closed);
        assert_eq!(running_count(&order), 1, "exactly one phase live after the first advance");

        // Give phase 1 a finished step, then advance. Without a terminal step
        // the close path deliberately leaves it alone (an empty step list is
        // absence of evidence, not evidence of failure — the bug inside
        // #1620's own first draft), so this mirrors a real completed band.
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
        // (#2406) The mid-run twin of `finalize_mission_drives_a_degraded_
        // phase_to_complete_on_disk` (envelope.rs) — this is the OTHER
        // caller of `phase_finalization`, the "advance" partial-close path
        // that fires the moment a LATER phase starts while an EARLIER one
        // is still marked Running. Before the `_ => phase_abandon`
        // wildcard was replaced with an explicit match, a mixed phase
        // closing here would have silently abandoned instead of
        // completing — the exact #2406 bug, reachable from a SECOND call
        // site the envelope-level test above does not exercise.
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "advance-degraded-test";
        let real = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let order: Vec<String> = config.phases.iter().filter_map(|p| real.get(&p.id).cloned()).collect();
        assert!(order.len() >= 2, "the fixture must have enough phases to advance between");

        let mut started = std::collections::HashSet::new();
        let mut closed = std::collections::HashSet::new();
        assert!(lazy_start_phase_for_step(mission_id, &order[0], NodeStatus::Running, &mut started));

        // Phase 0 gets TWO steps: one Complete, one Error — the terminal
        // mix #2406 names.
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

    // ── #1400: lazy phase start ("phase 2 stays planned until reached") ──

    #[test]
    #[serial_test::serial]
    fn lazy_start_phase_for_step_only_starts_the_phase_its_step_belongs_to() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "lazy-start-test";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let p1 = &real_phase_ids["p1"];
        let p2 = &real_phase_ids["p2"];

        // Both phases start life Planned — mint never eagerly starts
        // anything (this is #1400's headline finding: a 3-phase mission
        // used to show every phase Running from second zero).
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Planned);
        assert_eq!(phase_status_on_disk(mission_id, p2), PhaseStatus::Planned);

        let mut started = std::collections::HashSet::new();
        // A step belonging to p1 flips Running — only p1 starts; p2 (which
        // the scheduler hasn't reached yet) stays Planned.
        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Running, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Running, "p1 starts on its own first step");
        assert_eq!(
            phase_status_on_disk(mission_id, p2),
            PhaseStatus::Planned,
            "p2 must stay Planned until ITS OWN step starts — not pulsed at the same time as p1"
        );

        // A terminal transition for a p1 step is a no-op for phase-start
        // purposes — only a `Running` call can ever start a phase.
        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Complete, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Running);
        assert_eq!(phase_status_on_disk(mission_id, p2), PhaseStatus::Planned);

        // p2 finally gets its own step start — it starts too, independently
        // and later, matching the pipeline-progressing-left-to-right story
        // the graph lens is meant to tell.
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
        // Two DIFFERENT steps in the SAME phase both flip Running (a
        // multi-task phase) — the second call must not re-attempt
        // `phase_start` (which errors against an already-Running phase);
        // `started` is what prevents the re-attempt, never a second read
        // of the live phase status racing the first call's write.
        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Running, &mut started);
        lazy_start_phase_for_step(mission_id, p1, NodeStatus::Running, &mut started);
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Running);
    }

    /// (#1507 MUST-FIX 2) Same regression class as `coder_phase.rs`'s
    /// `teardown_and_terminate_phase`, proven at a second call site:
    /// `close_grown_nothing_phase` uses the identical Planned -> Running ->
    /// Complete/Abandoned idiom to honestly close a phase whose `grow`
    /// template(s) produced nothing, because `phase_complete`/`phase_abandon`
    /// only transition out of Running. Under a mission that went terminal
    /// mid-flight — the door #1507's guard says it is closing — the plain
    /// `phase_start` this used to call would refuse the start and strand the
    /// phase Planned forever. `phase_start_for_reconcile` is the fix: it
    /// keeps `phase_start`'s phase-status checks but drops ONLY the
    /// mission-terminal refusal, because this call is a reconcile stepping
    /// stone, not a re-liven.
    #[test]
    #[serial_test::serial]
    fn close_grown_nothing_phase_reconciles_inside_an_already_terminal_mission() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(FREEFORM_CONFIG).unwrap();
        let mission_id = "grown-nothing-already-terminal";
        let real_phase_ids = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap();
        let p1 = real_phase_ids["p1"].clone();
        assert_eq!(phase_status_on_disk(mission_id, &p1), PhaseStatus::Planned, "starts Planned");

        // Flip the mission terminal on disk WITHOUT reconciling its phases —
        // the on-disk shape `terminate_mission`'s own reconcile-steps comment
        // anticipates: a mission that closed through another door while a
        // phase stayed Planned.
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

    /// (#1503) The reuse/reopen-by-derived-id path is gone: a mint against
    /// an id that already exists on disk — which should never happen in
    /// practice, since `mint_run_id` mints uniquely — bails loud rather
    /// than silently reopening a terminal mission or mutating live phase
    /// state. This replaces the pre-#1503 reopen-semantics regression test
    /// (`reopen_preserves_terminal_phase_status_and_restarts_only_
    /// abandoned_ones_lazily`), which asserted the removed reopen
    /// behavior — a SECOND `ensure_mission_and_phases` call against the
    /// same id used to reactivate a Finalized mission and restart only
    /// what reruns; now it errors instead, and the original (however
    /// terminal or mid-flight) record is left completely untouched.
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

        // A second mint against the SAME id must bail loud, never reopen.
        let err = ensure_mission_and_phases_with_provenance(mission_id, &config, None, None).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "a second mint against an existing id must bail loud, never reopen: {err}"
        );

        // The original terminal mission and its completed phase are
        // completely untouched by the failed second mint.
        assert_eq!(
            mission_status_on_disk(mission_id),
            MissionStatus::Finalized,
            "a bailed-out collision attempt must never mutate the existing record"
        );
        assert_eq!(phase_status_on_disk(mission_id, p1), PhaseStatus::Complete);
    }

    /// (#3087 review) The claim is zero bytes until `save_mission` lands. A
    /// failed save must not leave it behind.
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

    /// (#3087) Only `AlreadyExists` is a collision. A claim that fails for any
    /// other reason (here the mission directory refuses writes) reports that
    /// cause, never the collision message, which would send the operator to
    /// rename or remove a record that does not exist.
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

    /// (#3087 review) Two launches racing on ONE id: exactly one claims it,
    /// the other bails with the collision error, and the winner's record is
    /// intact. (The sequential collision test goes red when `create_new`
    /// becomes `create`; this one is the race itself.)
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

    /// (#1504) The strand-accumulation gap: `ensure_mission_and_phases_with_
    /// provenance`'s own `?` in `launch()` had NO reconcile — a partial mint
    /// (mission.json written, a later phase save fails) would strand a
    /// fresh, permanently-Active mission. Since #1503 mints a UNIQUE run id
    /// per launch, a repeated failing launch no longer converges onto one
    /// reused instance — each failure would strand its OWN mission absent
    /// this reconcile. Forces the failure deterministically (no OS-
    /// permission tricks, portable): pre-occupies the `phases/` subdir path
    /// with a plain file so `fs::create_dir_all` can't create a directory
    /// there, failing the very first `save_phase` call right after
    /// `save_mission` already succeeded — exactly the partial-mint shape.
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

        // Exactly what `launch()`'s error arm now does on this failure.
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

    // ── (#1406) Honest finalize: per-phase outcomes from step statuses ──

    /// A single-step `Task` bound to `phase_real_id`, whose one step is
    /// `step_id`: the minimal shape [`derive_phase_outcomes`] /
    /// [`build_envelope`] read.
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

    /// Seed an Active mission on disk with the named phases at the given
    /// statuses, so a finalize/reconcile test can assert the on-disk end
    /// state agrees with the envelope.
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
        // (#1406) The issue's exact scenario: a 3-phase gate-less generic
        // mission where phase 1 completes, phase 2's step errors, and phase 3
        // is never reached. The retired uniform mapping marked EVERY phase
        // Complete on the Degraded run (the bug); the honest derivation reads
        // each phase's OWN steps.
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
        // (#1877 item 4 — deferred, pinned) The generic scheduler graph
        // never produces a `RunOutcome` yet — see `build_envelope`'s own
        // doc for why (the `MissionOutcomeStatus::from_outcome` Error-gap,
        // not a "different shape" mismatch). `outcome` stays `None` even
        // on a Degraded run.
        assert!(env.outcome.is_none());

        let outcome = |pid: &str| env.phases.iter().find(|p| p.phase_id == pid).map(|p| p.outcome);
        assert_eq!(outcome(&rp1), Some(PhaseOutcomeKind::Complete), "p1's steps all completed → Complete");
        assert_eq!(outcome(&rp2), Some(PhaseOutcomeKind::Abandoned), "p2 has an errored step → Abandoned, never Complete");
        assert_eq!(outcome(&rp3), Some(PhaseOutcomeKind::Abandoned), "p3 never started → Abandoned, never Complete");
    }

    #[test]
    #[serial_test::serial]
    fn build_envelope_clean_run_completes_every_phase_unchanged() {
        // (#1406) A Clean run is unaffected by the per-phase derivation:
        // every phase's steps all completed, so every phase reads Complete,
        // identical to the retired uniform mapping's result for a clean run.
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
        // A `dispatch.map` where some items failed completes (downstream reads
        // its output) but is not a Clean run: every step Complete plus one
        // degraded reason is Degraded, with the reason in the warnings.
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
        // (F10, 5.0 dogfood) A review whose planning steps all errored grew no
        // unit, so nothing was reviewed; the deliver step still rendered an
        // (empty) review and completed. That read `degraded` and exited 0.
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
        // (F11, 5.0 dogfood) "3 step(s) complete, 0 errored" over a cut-off
        // crawl read as a clean run on the operator's own terminal.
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
        // (#1433 gate coverage) One phase, TWO steps in its task: one Complete,
        // one Planned. Not all-complete, none errored, at least one started →
        // phase_finalization's rule 4 (the non-terminal-leftover branch):
        // Abandoned with the "did not complete" reason, NOT Complete.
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

    // ─── phase_finalization (#2406) — table-driven, every combination ───

    #[test]
    fn phase_finalization_table_every_combination() {
        use crew::envelope::PhaseOutcomeKind;
        let s = scripted_step;
        // (status list, expected outcome, expected reason, human name) —
        // one row per reachable combination of terminal/non-terminal step
        // statuses a phase's own step slice can carry. #2406 changes ONLY
        // the "mixed Complete + Error/Abandoned, all terminal" rows
        // (marked below); every other row asserts the PRE-#2406 behavior
        // is unchanged (the inverted cases the brief asks for).
        //
        // `scripted_step` gives every step its own `task_id`, so each row
        // below is N single-step tasks — the grain `phase_finalization`
        // collapses to. The MULTI-step-task shapes (where the collapse is
        // what distinguishes this from raw step counting) are pinned
        // separately in
        // `phase_finalization_collapses_a_multi_step_task_before_the_mix_rule`.
        let cases: Vec<(Vec<NodeStatus>, PhaseOutcomeKind, Option<&str>, &str)> = vec![
            // all-complete → Complete (inverted case: unaffected by #2406)
            (vec![NodeStatus::Complete, NodeStatus::Complete], PhaseOutcomeKind::Complete, None, "all complete"),
            (vec![NodeStatus::Complete], PhaseOutcomeKind::Complete, None, "single complete"),
            // nothing complete, all errored → Abandoned (inverted case:
            // "nothing complete" stays Abandoned, unaffected by #2406)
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
            // nothing complete, all abandoned, no errors → Abandoned.
            //
            // SURPRISE, recorded rather than encoded silently: the REASON
            // on this row reads "steps left non-terminal", which is false
            // — every step here IS terminal. It falls out of the arm
            // ordering (nothing complete, nothing errored, something
            // started ⇒ the catch-all), is UNCHANGED by #2406, and is
            // cosmetic only (the OUTCOME, which is what drives the
            // lifecycle and the debrief, is correct). Pinned here so the
            // wording is on the record instead of being discovered again;
            // fixing it is a separate, behavior-free change.
            (
                vec![NodeStatus::Abandoned, NodeStatus::Abandoned],
                PhaseOutcomeKind::Abandoned,
                Some("phase did not complete (steps left non-terminal)"),
                "all abandoned",
            ),
            // nothing complete, a mix of errored + abandoned → Abandoned
            // (still "nothing complete", so the #2406 Degraded branch does
            // not apply — errored>0 wins per the unchanged rule)
            (
                vec![NodeStatus::Error, NodeStatus::Abandoned],
                PhaseOutcomeKind::Abandoned,
                Some("1 task(s) errored"),
                "errored + abandoned, nothing complete",
            ),
            // never started → Abandoned (unaffected by #2406)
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
            // leftover non-terminal, nothing errored → Abandoned (rule 4,
            // pinned separately above; repeated here for table completeness)
            (
                vec![NodeStatus::Complete, NodeStatus::Planned],
                PhaseOutcomeKind::Abandoned,
                Some("phase did not complete (steps left non-terminal)"),
                "complete + leftover planned",
            ),
            // ── NON-TERMINAL beside a BAD terminal — the gap the table's
            // own name used to claim to cover and did not. These are the
            // rows that guard #2406's new Degraded branch against firing on
            // a phase that is not over: without the branch's
            // `non_terminal == 0` guard, the first row below returns
            // Degraded, which routes to `phase_complete` and CLOSES a phase
            // still holding a Planned task. `derive_phase_outcomes` (unlike
            // `lazy_close_prior_phases`) does not guard terminality, so the
            // input is reachable.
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
            // ── #2406's fix: terminal, SOME complete + SOME error/abandoned ──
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
        // (#2406, post-review) The envelope and the mission-graph lens must
        // not describe the same phase with different words. They did: this
        // fn used to count RAW STEPS, while the lens counts TASKS
        // (`mission_graph.rs::derive_task_status` → `phase_task_rollup`),
        // so a mix living INSIDE ONE multi-step task was destroyed a level
        // too low on one side and not the other.
        //
        // Fixed by collapsing per task here, at the grain the issue itself
        // specifies ("1 of 12 unit tasks… task level keeps 'any Error
        // wins'"). Its TWIN on the display side is
        // `mission_graph.rs::phase_display_of_a_single_task_with_mixed_steps_agrees_with_the_envelope`;
        // the two fixtures and expectations are written to match.
        fn step_in_task(id: &str, task_id: &str, status: NodeStatus) -> crew::types::Step {
            let mut st = scripted_step(id, status);
            st.task_id = task_id.to_string();
            st
        }
        use crew::envelope::PhaseOutcomeKind;

        // ONE task, steps [Complete, Abandoned] — what a multi-step task
        // terminalized BETWEEN its steps leaves behind (`cascade_abandon`
        // skips a dependent only when `task_status(dep) != Planned`, and
        // `[Complete, Planned]` derives `Planned`, so the leftover step is
        // abandoned rather than stepped over — `scheduler.rs`). NOT the
        // `fail-probe` fixture, which an earlier version of this comment
        // wrongly cited: `s-fail` runs `exit 3`, so `t-fail` is
        // `[Error, Abandoned]` and collapses to `Abandoned` under the old
        // rule and the new one alike.
        //
        // The shape asserted here is a half-finished UNIT, not "real output
        // shipped, some of it did
        // not": the completed step was a STAGE of the one unit that did
        // not land. The lens says `abandoned`; so must the envelope. Before
        // this fix the envelope said `Degraded` (→ `phase_complete`, so
        // DISK said `complete`) — three words for one phase, and that
        // disagreement was NEW in #2406: pre-#2406 both sides said
        // `Abandoned`.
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

        // ONE task, steps [Complete, Error] → the task is Error, so the
        // phase is not a mix either. `PhaseOutcomeKind` has no `Error`
        // variant (documented, unchanged by #2406), so an all-errored
        // phase spells its terminal `Abandoned` — the display side's
        // `error` and this `Abandoned` are that ONE documented vocabulary
        // difference, exactly as they were before #2406, not a new
        // divergence.
        let steps = [
            step_in_task("s1", "t-one", NodeStatus::Complete),
            step_in_task("s2", "t-one", NodeStatus::Error),
        ];
        let refs: Vec<&crew::types::Step> = steps.iter().collect();
        let (outcome, reason) = phase_finalization(&refs);
        assert_eq!(outcome, PhaseOutcomeKind::Abandoned);
        assert_eq!(reason.as_deref(), Some("1 task(s) errored"), "one errored TASK, not two steps");

        // The collapse must not swallow #2406's actual fix: the SAME six
        // step statuses, split across TWO tasks (one clean, one failed),
        // are a genuine phase-level mix and still read Degraded.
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
        // (#2406) The issue's own exact envelope-level slice: 1 of 12 unit
        // tasks errored, 11 completed. The pre-#2406 rule mapped this
        // straight to Abandoned ("N step(s) errored") regardless of how
        // many other units in the phase completed — the debrief then called
        // a phase that shipped 11 real completions "abandoned". Fixed: the
        // phase reads Degraded, and the reason names both counts.
        //
        // `scripted_step` gives every step its OWN `task_id`, so these 12
        // steps are 12 independent tasks — which is what the issue's own
        // wording describes ("unit tasks") and the grain
        // `phase_finalization` collapses to.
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
        // (#2406) Same slice as the `phase_finalization` unit test above,
        // but through the REAL envelope-construction path
        // (`derive_phase_outcomes`, what `build_envelope` actually calls) —
        // proves the fix reaches the persisted `envelope.json`, not just
        // the private helper.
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
        // (#1433 gate coverage) A mixed config: p1 has a task (executed), p2 has
        // NONE (a freeform phase this launcher never drives). Only the executed
        // phase appears in the envelope's per-phase outcomes; the task-less
        // phase is omitted, never stamped with a finalize outcome it didn't run.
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
        // (#1433 follow-up, revised #1504) The pre-graph strand window: a `?`
        // before interpret ever produced tasks (a config-snapshot write
        // fault, an interpret fault). Reconcile runs with EMPTY tasks/steps —
        // nothing to flip, no per-phase outcomes to derive — so `envelope.
        // phases` is empty and `finalize_mission`'s own per-phase loop never
        // touches any of the three phases. Before #1504, that left the
        // mission Finalized with its phases stranded Planned — the exact
        // invariant violation #1504 targets, just one level up (mission↔phase
        // instead of phase↔step). `mission_close_with_reasoning`'s own #1504
        // reconcile now catches it: every non-terminal phase (and any step
        // it might contain) rolls to Abandoned as part of the SAME close
        // call, so a Finalized mission never persists with a live phase.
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
        // (#1406) End to end: build the honest envelope for the issue's
        // scenario and finalize it against seeded disk state, asserting the
        // mission Finalizes with p1 Complete, p2 terminal-not-complete, p3
        // Abandoned (no phase left Planned inside a Finalized mission), and
        // the persisted envelope.json agrees with the phase files.
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());

        // The lazy-start end state for the scenario: p1 finished (Running,
        // steps complete), p2's step errored (Running), p3 never started
        // (Planned).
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

        // Envelope-on-disk agrees with the phase files.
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
        // (#1406, F4) A scheduler-level Err mid-run leaves steps persisted as
        // Running and the mission Active forever. The reconcile flips the
        // still-Running step to Error, persists it, and finalizes the mission
        // to a terminal Error status with honest per-phase outcomes.
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3err";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());

        // p1 done (Running phase, step Complete), p2's step mid-dispatch
        // (Running) when the scheduler Err'd, p3 never reached (Planned).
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

        // The mid-run Running step flipped to Error, in memory AND on disk;
        // no step is stranded Running.
        assert_eq!(steps["p2-step"].status, NodeStatus::Error, "the Running step flips to Error in memory");
        assert_eq!(
            crew::lifecycle::load_step(mid, &rp2, "p2-step").unwrap().status,
            NodeStatus::Error,
            "the flip is persisted; no Running step survives the failure path"
        );

        // The mission reaches a terminal status with honest per-phase
        // outcomes (p1 completed before the failure; p2 interrupted; p3 never
        // reached).
        assert_eq!(mission_status_on_disk(mid), MissionStatus::Finalized, "the failed run is no longer stranded Active");
        assert_eq!(phase_status_on_disk(mid, &rp1), PhaseStatus::Complete);
        assert_eq!(phase_status_on_disk(mid, &rp2), PhaseStatus::Abandoned);
        assert_eq!(phase_status_on_disk(mid, &rp3), PhaseStatus::Abandoned);

        use crew::envelope::MissionOutcomeStatus;
        let persisted = crew::lifecycle::load_envelope(mid).unwrap().expect("envelope.json persisted");
        assert_eq!(persisted.status, MissionOutcomeStatus::Error, "a hard scheduler Err finalizes to Error status");
    }

    /// A step still running when an operator's signal reached the launcher's
    /// failure path was reconciled to Error and read "error" on every node
    /// view under a run whose row read aborted. It ends abandoned naming the
    /// stop (`Step::end_unfinished`, the scheduler's own decider), and the
    /// steps the run never reached name it too (the phase-exit sweep).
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
        assert!(
            persisted.warnings.iter().any(|w| w.contains("stopped by the operator (SIGTERM)")),
            "{:?}",
            persisted.warnings
        );
    }

    /// (F2, from #2374's review) The failure path's envelope must name the
    /// steps that NEVER RAN, same as the happy path. `p3-step` is
    /// `Planned` when the scheduler `Err`s — a step the config declared
    /// that no process ever touched — and it is the single most common
    /// thing a mission-level error leaves behind. Red-proved by dropping
    /// `abandoned_steps` from `reconcile_and_finalize_on_error`'s payload:
    /// the `as_array()` expect below fires with "no abandoned_steps key".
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
        // The other two buckets stay honest: the reconcile flipped the
        // Running step into `errored`, and nothing leaked between vectors.
        let ids = |k: &str| -> Vec<String> {
            payload[k].as_array().unwrap().iter().filter_map(|v| v.as_str()).map(String::from).collect()
        };
        assert_eq!(ids("completed_steps"), vec!["p1-step".to_string()], "{payload}");
        assert_eq!(ids("errored_steps"), vec!["p2-step".to_string()], "{payload}");
        // (F3, from #2379's review) The failure path WARNS about the steps
        // that never ran, the same sentence the happy path emits — not just
        // a payload key an operator reading `warnings` never sees. The
        // reconciled Running step counts as errored here (1), p3 never ran (1).
        assert!(
            persisted.warnings.iter().any(|w| w == "1 of 3 step(s) errored and 1 never ran (abandoned) during launch execution"),
            "the error-path envelope must carry the never-ran warning: {:?}",
            persisted.warnings
        );
    }

    /// (#2678) `reconcile_and_finalize_on_abort` — the `LaunchFinalizeGuard`
    /// Drop-path counterpart to `reconcile_and_finalize_on_error` — must
    /// render whatever the run actually did, loaded back from disk, rather
    /// than the empty step set every earlier revision of the abort writer
    /// passed unconditionally.
    ///
    /// **Mutation self-check for this test**: replacing the `for
    /// real_phase_id in real_phase_ids.values() { ... }` load loop inside
    /// `reconcile_and_finalize_on_abort` with the pre-fix `Vec::new()` /
    /// `BTreeMap::new()` (i.e. reverting to the old empty-set behavior)
    /// turns every assertion below RED: `completed_steps`/`errored_steps`/
    /// `abandoned_steps` all come back empty, and the phase outcomes all
    /// read `Abandoned` regardless of what actually ran. Verified by hand
    /// during development; the assertions here are the automated proof.
    #[test]
    #[serial_test::serial]
    fn reconcile_and_finalize_on_abort_renders_disk_state_not_an_empty_set() {
        let _guard = LaunchTestGuard::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let mid = "gen3abort";
        let real = derive_phase_ids(mid, &config);
        let (rp1, rp2, rp3) = (real["p1"].clone(), real["p2"].clone(), real["p3"].clone());

        // Same shape as the sibling `reconcile_and_finalize_on_error` tests
        // above (p1 done, p2 mid-dispatch when the abort fired, p3 never
        // reached) — but here the tasks/steps are PERSISTED to disk, never
        // passed in-memory, because that is the one thing the Drop-path
        // abort writer genuinely cannot do (see the function's own doc).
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

        // The mid-dispatch Running step flips to Error on disk, same as the
        // in-memory reconcile path — no step is stranded Running.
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

    /// Marks the wall-clock bound fired for one test and clears it on drop, so
    /// a failing assertion cannot leak the process-wide flag into the next test.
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

    /// (#2678) The reconcile path decides through `decide` when the bound
    /// fired: a run with real work done and one step cut off mid-flight reads
    /// `Degraded` (not the explicit `Error` its caller passed), with a reason
    /// that names the bound and claims nothing about findings. Red-proved by
    /// replacing `wall_clock_exceeded()` with `false` in `run_tally`: the
    /// status stays `Error`.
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

    /// Item 3: the reconcile path builds its tally the way the happy path does,
    /// so a run whose planning errored and grew nothing (F10) reads `Error`
    /// there too, even with the bound fired; without the loss it would not.
    #[test]
    #[serial_test::serial]
    fn the_reconcile_path_sees_the_same_growth_and_degraded_facts_as_the_happy_path() {
        let _guard = LaunchTestGuard::new();
        let _bound = BoundFired::new();
        let config: MissionConfig = serde_json::from_str(GEN3_CONFIG).unwrap();
        let real = derive_phase_ids("gen3lossrec", &config);
        let (rp1, rp2) = (real["p1"].clone(), real["p2"].clone());
        let tasks = [task_with_step(&rp1, "p1-step"), task_with_step(&rp2, "p2-step")];
        let build = |mid: &str, loss: RunLoss| {
            let real = derive_phase_ids(mid, &config);
            seed_mission_with_phases(mid, &[(&real["p1"], PhaseStatus::Running), (&real["p2"], PhaseStatus::Running)]);
            let tasks: Vec<_> = tasks.iter().cloned().map(|mut t| { t.phase_id = t.phase_id.replace("gen3lossrec", mid); t }).collect();
            let mut steps = BTreeMap::new();
            let mut interrupted = scripted_step("p1-step", NodeStatus::Error);
            interrupted.output = Some(format!("hosted dispatch {} (SIGTERM)", darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL));
            steps.insert("p1-step".to_string(), interrupted);
            steps.insert("p2-step".to_string(), scripted_step("p2-step", NodeStatus::Complete));
            let err = anyhow::anyhow!("scheduler stopped");
            reconcile_and_finalize_on_error_with_loss(mid, &config, &real, &tasks, &mut steps, &err, loss);
            crew::lifecycle::load_envelope(mid).unwrap().expect("envelope").status
        };
        use crew::envelope::{GrowthTally, MissionOutcomeStatus};
        let nothing_grown = GrowthTally { copies_grown: 0, producers_total: 1, producers_errored: 1 };
        assert_eq!(build("gen3lossa", RunLoss { degraded: 0, growth: nothing_grown }), MissionOutcomeStatus::Error);
        assert_eq!(build("gen3lossb", RunLoss::default()), MissionOutcomeStatus::Degraded);
    }

    /// Item 4: under the bound, a step that errored for a real reason keeps the
    /// run `Error` and keeps its real error text; only when the interrupt
    /// explains every error does the bound's reason replace it.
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
        let interrupt = format!("hosted dispatch {} (SIGTERM)", darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL);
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
        assert!(reason.contains("disk full") && !reason.contains("wall-clock bound"), "{reason}");

        // The same run where the interrupt explains every error: Degraded, bound named.
        steps.insert("p1-step".to_string(), scripted_step("p1-step", NodeStatus::Complete));
        let env = build_envelope(mid, &config, &real, &tasks, &steps, &[], Default::default());
        assert_eq!(env.status, MissionOutcomeStatus::Degraded, "{env:?}");
        assert!(env.reason.unwrap().contains("wall-clock bound"));
    }

    /// (F2, from #2374's review) The warning names only the halves that
    /// happened. Leading with "0 of 2 step(s) errored" on the COMMON
    /// abandoned-only case pointed the eye at a zero.
    /// A phase and a run an operator stopped say so: the phase's envelope
    /// reason read "1 task(s) errored" (or "steps left non-terminal" once the
    /// step was abandoned) and the run's warning said the step "never ran".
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

    // ── #1877, contract 8 — the run bookend, prescribed ──────────────────

    /// (#3125) A launch's `run.start` promises the run session's beat exactly
    /// when its emitter's first beat landed (`beats: true`), and says nothing
    /// when the hub refused it. A reader reads a promised beat gone as the run
    /// having ended, so the promise is the whole of the SIGKILL fix for a launch.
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
            // The action names the grain; nothing else has to.
            assert_eq!(rec.source, None);
        }
    }

    /// A run cut off by its own wall-clock bound closes `run.complete` with its
    /// `Degraded` status; the lifecycle rule (both executors) reads that
    /// spelling as degraded, as the run's row reads its envelope. A clean run
    /// does not.
    #[test]
    fn a_degraded_runs_close_payload_reads_degraded() {
        use crew::envelope::MissionOutcomeStatus as S;
        assert!(run_close_payload(S::Degraded, true).is_degraded());
        assert!(!run_close_payload(S::Clean, true).is_degraded());
        assert!(!run_close_payload(S::Error, false).is_degraded());
    }

    // ── #1877 QA must-fix 3 — the coder branch's terminal bookend must ──
    // key on `reached_gate`, not `outcome == Ok(0)`, and the record it
    // produces must be distinguishable from the `BookendGuard` Drop
    // backstop's generic abort record.
    //
    // RED PROVED (mutation per the QA finding): swapping this function's
    // `let reached_gate = !gate_outcome_reached_no_gate(outcome);` for
    // `let reached_gate = matches!(outcome, Ok(0));` (the literal
    // `reached_gate = success` mutation named in the finding) failed
    // `coder_branch_terminal_bookend_ok_2_qa_blockers_still_reaches_the_gate`
    // and `..._ok_3_qa_unavailable_still_reaches_the_gate` below: both
    // asserted the complete terminal and instead got the error one.

    #[test]
    fn coder_branch_terminal_bookend_ok_0_clean_reaches_the_gate() {
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(0), "coder-phase", &RunId::mission("m-1").unwrap());
        assert!(reached_gate);
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunComplete);
        assert!(matches!(rec.level, flow::Level::Info), "{:?}", rec.level);
        assert_eq!(rec.payload_json()["result_class"], serde_json::json!("ok"));
        assert_eq!(rec.payload_json()["gate"], serde_json::json!("coder-phase"));
    }

    #[test]
    fn coder_branch_terminal_bookend_ok_2_qa_blockers_still_reaches_the_gate() {
        // `coder_phase_gate_outcome`'s own table: QA found blocker(s)
        // leaves the phase Running at the sign-off gate — real work that
        // started and FINISHED, same as clean. Must close `run.complete`,
        // never `run.error`.
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(2), "coder-phase", &RunId::mission("m-2").unwrap());
        assert!(reached_gate, "Ok(2) (QA blockers) must still reach the gate");
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunComplete);
        assert!(matches!(rec.level, flow::Level::Info), "{:?}", rec.level);
    }

    #[test]
    fn coder_branch_terminal_bookend_ok_3_qa_unavailable_still_reaches_the_gate() {
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(3), "coder-phase", &RunId::mission("m-3").unwrap());
        assert!(reached_gate, "Ok(3) (QA unavailable) must still reach the gate");
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunComplete);
        assert!(matches!(rec.level, flow::Level::Info), "{:?}", rec.level);
    }

    #[test]
    fn coder_branch_terminal_bookend_ok_1_coder_dispatch_failure_never_reaches_the_gate() {
        let (reached_gate, rec) = coder_branch_terminal_bookend(&Ok(1), "coder-phase", &RunId::mission("m-4").unwrap());
        assert!(!reached_gate);
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunError);
        assert!(matches!(rec.level, flow::Level::Error), "{:?}", rec.level);
        assert_eq!(rec.payload_json()["result_class"], serde_json::json!("error"));
    }

    #[test]
    fn coder_branch_terminal_bookend_err_worktree_failure_never_reaches_the_gate() {
        let (reached_gate, rec) =
            coder_branch_terminal_bookend(&Err(anyhow!("worktree already exists")), "coder-phase", &RunId::mission("m-5").unwrap());
        assert!(!reached_gate);
        assert_eq!(rec.action, darkmux_flow::FlowAction::RunError);
        assert!(matches!(rec.level, flow::Level::Error), "{:?}", rec.level);
    }

    /// (#1877 QA must-fix 3) The explicit close's payload always carries
    /// `gate: "coder-phase"` and NEVER an `error` key — the opposite shape
    /// from the `BookendGuard` Drop backstop's generic abort record (see
    /// `launch`'s `bookend` construction: `on_abort` builds a payload with
    /// `"error": "run terminated before completion..."` and no
    /// `gate` key). Distinguishing the two shapes is what lets
    /// `launch_coder_phase_worktree_failure_still_closes_the_run_as_run_error`
    /// (below) prove the explicit close actually ran, not just that SOME
    /// `run.error` record landed.
    #[test]
    fn coder_branch_terminal_bookend_payload_never_carries_an_error_key() {
        let (_, rec) = coder_branch_terminal_bookend(&Err(anyhow!("boom")), "coder-phase", &RunId::mission("m-6").unwrap());
        let payload = rec.payload_json();
        assert!(
            payload.get("error").is_none(),
            "the explicit close's payload must not carry the Drop backstop's `error` key: {payload:?}"
        );
        assert_eq!(payload["gate"], serde_json::json!("coder-phase"));
    }

    /// (#1877 "Bookends fire on a panic") Mirrors `darkmux_flow::bookend`'s
    /// own `panic_while_armed_still_fires_the_abort_record` test, but
    /// exercises the construction `launch` uses (`run_bookend_record` +
    /// `BookendGuard::new`'s `on_abort` closure) rather than a synthetic
    /// fixture: THIS integration keeps the RAII guarantee.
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

    /// (#2413 M3) The retired per-dispatch process sampler had a standalone
    /// constructor call this file used to make, and its curve had a
    /// dedicated action string this file used to emit. One machine-scoped
    /// sampler now owns that emission (see `host_sampler_lock.rs`), and
    /// this file must never grow either back. A source tripwire, not a
    /// runtime assertion — nothing in this file's `launch_*` tests
    /// exercises the real 2s production sampler cadence (see the
    /// now-deleted backfill test's own doc for why a regression here would
    /// otherwise ship silently). Mirrors `dispatch_internal_tests.rs`'s own
    /// retired-action-string tripwire; the needles below are built from
    /// split pieces so this test's OWN source doesn't self-match.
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

    /// (#1877 requirement 1, "no opt-in") A Tier-1-only generic config, one
    /// with no role execution at all, still gets the run bookend pair.
    /// `MIXED_OUTCOME_CONFIG` (one completed step, one errored, `Degraded`,
    /// exit 0) is the shape an operator-authored `cmd` panel config produces
    /// on a partial run, and a Degraded-but-exit-0 run closes as
    /// `run.complete`: the bookend says whether the run finished, not the
    /// mission's verdict.
    ///
    /// RED PROVED: before #1877 this path wrote no whole-run bookend at all.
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

    /// (#1877 requirement 4/5 — "bookends fire on the coder branch's early
    /// return") `launch`'s coder-phase gate arm (`if let Some(handles) =
    /// &coder_handles { ... }`) returns EARLY — before `build_envelope`,
    /// before the gate-less generic finish — on a worktree-creation
    /// failure (`coder_phase_gate_outcome`'s documented "worktree step
    /// errored -> hard `Err`" row). An invalid `base` ref makes `git
    /// worktree add` fail immediately (verified: no worktree or branch is
    /// ever registered against this repo — see this test's own assertions),
    /// so this exercises the REAL early-return path, not a mock.
    ///
    /// This runs `git worktree add` against THIS repo (`coder_phase::
    /// repo_root()` resolves from the test process's own cwd), not a
    /// throwaway tempdir repo — deliberately: an invalid `base` ref is
    /// already verified to fail before git creates anything, and building
    /// an isolated fixture repo would mean the test itself mutating
    /// `std::env::set_current_dir`, which is process-wide and would race
    /// every OTHER test running concurrently in this binary — a strictly
    /// worse risk than the one it would avoid.
    ///
    /// RED PROVED: before #1877 this exact scenario wrote no whole-run
    /// bookend, the coder branch's early return had nothing to close.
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
        // (#1877 QA must-fix 3) `errors.len() == 1` alone can't tell the
        // explicit `bookend.close(...)` apart from the `BookendGuard` Drop
        // backstop — both emit exactly one `run.error` record. Only
        // the PAYLOAD shape distinguishes them: the explicit close stamps
        // `gate: "coder-phase"` (see `coder_branch_terminal_bookend`) and
        // carries no `error` key; the Drop backstop's `on_abort` closure
        // does the opposite (an `error` key naming "terminated before
        // completion", no `gate` key). Asserting `gate` here is what
        // proves this test exercises the explicit close this arc added —
        // not just "some `run.error` record landed" — which is exactly
        // what this test's own docstring claims but, before this
        // assertion, never actually checked.
        //
        // RED PROVED: deleting the `bookend.close(...)` call in `launch`'s
        // coder branch (leaving only the Drop backstop to fire on the
        // early `return outcome`) still left `starts.len() == 1` and
        // `errors.len() == 1` passing, but this `payload["gate"]`
        // assertion failed (`gate` absent) and `payload["error"]` was
        // present instead.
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

    // ── (#1877, the arc's acceptance test) coder-phase step records reach
    // the flow stream without touching `src/coder_phase.rs` ─────────────

    /// #1877's own issue: the scheduler produces a `StepRecord` per step for
    /// every mission (#1886), telemetry/bookends are prescribed for every
    /// mission (#1899), but nothing reads the records: `src/mission_
    /// launch.rs:848` binds `graph_result` and only ever inspects it for
    /// `Err`. This test is the arc's acceptance test named in that issue:
    /// `coder-phase` must demonstrably receive step records without a
    /// single line changing in `src/coder_phase.rs`.
    ///
    /// Why this can't go through `launch("coder-phase", ...)` the way the
    /// worktree-FAILURE test above does: a SUCCESSFUL worktree step would
    /// let the graph continue straight into the `mission.coder` step, which
    /// dispatches for real (LMStudio/Docker), not appropriate for a fast
    /// unit test, and not what this test needs to prove. What actually
    /// needs proving is narrower and mission-agnostic: does the SHARED
    /// scheduler machinery (`apply_step_terminal`, touched by this arc)
    /// emit the new record for a coder-phase-shaped step. So this drives
    /// `crew::scheduler::run_step_graph` directly against a ONE-step graph
    /// built from `coder_phase::MissionWorktreeStepKind`, the REAL,
    /// UNEDITED Tier-3 kind `coder_phase.rs` defines (#1352: coder-phase's
    /// bespoke kinds stay physically co-located with the mission module
    /// that owns them, never duplicated for a test), exercised against a
    /// real temp git repo. `git worktree add` genuinely runs; there is no
    /// mock and no dispatch, because this kind's `seat()` needs
    /// neither, proven directly by the panicking host factory below. This
    /// bypasses `launch()`'s own `register_coder_phase_kinds` (which needs
    /// a full `coder-phase` config plus a resolvable default profile,
    /// machinery orthogonal to what's under test here) but seeds the SAME
    /// `CoderPhaseContext` artifact shape production seeds, through the
    /// SAME `run_step_graph` caller-seed path production uses.
    ///
    /// Since the destination is the flow stream and the wiring lives
    /// entirely in `darkmux-crew`'s scheduler (never in `mission_launch.rs`
    /// or `coder_phase.rs`), this test proves the actual claim: the
    /// substrate reaches coder-phase by construction, not because this
    /// launcher was special-cased for it.
    ///
    /// **Proved failing first**: before `apply_step_terminal` called
    /// `emit(step_timing_record(...))`, the `timing` filter below found
    /// zero records and `assert_eq!(timing.len(), 1)` failed. Observed
    /// directly by temporarily reverting the `scheduler.rs` emission call
    /// and rerunning this exact test.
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

        // The in-memory summary already worked before this arc's final
        // wiring step (#1886 shipped it).
        assert_eq!(report.step_records.len(), 1);
        assert_eq!(report.step_records[0].kind, "mission.worktree");

        // The actual point of this test: the SAME data reached the
        // durable flow stream, live, under its own vocabulary, with no
        // change to `src/coder_phase.rs`.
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

        // The worktree kind's OWN pre-existing `"step result"` companion
        // (coder_phase.rs's `emit_step_result`, untouched by this arc)
        // still fires too, proving the two vocabularies coexist for the
        // SAME step without collision, which is the vocabulary decision
        // this arc had to make explicit rather than merge silently.
        let step_result: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| r.get("action").and_then(|v| v.as_str()) == Some("step.result"))
            .collect();
        assert_eq!(step_result.len(), 1, "the worktree kind's own step-result companion must still fire");
        assert_eq!(step_result[0]["payload"]["kind"], serde_json::json!("mission.worktree"));

        drop(guard);
    }
    // ─── (#2384) declared-but-inert inputs, over the SHIPPED configs ───

    /// The conformance test #2384 asks for, run against the real documents
    /// rather than a fixture: every input a shipped config declares must be
    /// referenced by a step (or a `grow.config` template), marked
    /// `ignored: true`, or read by this launcher itself
    /// (`LAUNCHER_CONSUMED_INPUTS`).
    ///
    /// **The expected set is a CEILING, not an equality.** Asserting a
    /// subset means this test goes green the moment an inert input is
    /// wired, ignored, or deleted, and red the moment a NEW inert knob is
    /// added to any shipped config, which is the regression this guards.
    ///
    /// `review` is no longer skipped (#2310 P4d — the funnel deletion):
    /// it used to route to the now-deleted dedicated review launcher
    /// before this check ran, so its inputs were that launcher's to
    /// account for. It now runs the same generic path as every other
    /// config, so it gets the same check as everything else. It used to
    /// also declare `mode`/`envelope_out` — CLI-surface-parity leftovers
    /// from the retired funnel launcher, marked `ignored: true` rather
    /// than excluded here — but nothing ever passed either one (verified
    /// against `.github/`, `src/`, `skills/`, `docs/`), so the
    /// post-#2431 fix loop deleted both from the document instead of
    /// carrying dead ignored-input ceremony forward; the empty `expected`
    /// set below stays true either way.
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
            for name in mission_config::unreferenced_inputs(&config, LAUNCHER_CONSUMED_INPUTS) {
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

    /// The launch-path half: the check runs on the UNPRUNED document, so a
    /// `--param rules=<one>` launch (which prunes every other rule's tasks)
    /// cannot make a referenced input look inert.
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

    // ─── #3631: a `rules=` name no task declares is refused, never pruned ───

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

    /// A rule whose task the document disables is still declared: naming it
    /// is not a typo, and its task is pruned as `disabled`, as before.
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

    // ─── #2595 review round 2: `--timeout`'s OMITTED half must not clobber
    //     the standing env/config/600 tier, and its EXPLICIT half must win
    //     outright ────────────────────────────────────────────────────────
    //
    // The help text (`src/cli.rs`) has always claimed `--timeout` sets
    // crawl's (and review's) per-unit dispatch timeout, alongside
    // coder-phase. `register_coder_phase_kinds` stamps the resolved value
    // onto the coder step's `Step.config`; nothing ever did the same for a
    // `dispatch.unit` step, because a unit `Step` doesn't exist statically —
    // it's grown from a plan at the phase boundary (#2300). A first pass at
    // this fix collapsed the flag to a `u32` (`.unwrap_or(600)`) BEFORE
    // reaching `stamp_unit_timeout`, so an omitted `--timeout` looked
    // identical to an explicit `--timeout 600` and silently overrode the
    // operator's own `config.runtime.inactivity_timeout_seconds`/env
    // setting on every default launch — these tests pin the corrected
    // `Option<u32>` shape: `None` touches nothing, `Some(n)` overwrites
    // unconditionally (never "fill only if absent"). Both `stamp_unit_
    // timeout` directly and one full pass through `grow_phase` are pinned
    // so a regression at the call site — forgetting to call it, calling it
    // against the wrong map, or re-collapsing the `Option` upstream — is
    // caught too.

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

    // ── the `None` arm (the flag was OMITTED) — must touch NOTHING ──

    #[test]
    fn stamp_unit_timeout_omitted_flag_leaves_an_absent_value_absent() {
        // (#2595 review round 2, MUST FIX 1, red-prove) This is the exact
        // reproduction of the reviewer's probe: a grown unit whose template
        // never named `timeout_seconds` must still have NO
        // `config.timeout_seconds` after an omitted-flag launch, so the
        // standing `env(DARKMUX_INACTIVITY_TIMEOUT_SECONDS)` / `config.
        // runtime.inactivity_timeout_seconds` / built-in-600 resolution
        // stays live downstream (`UnitStepConfig::from_step` ->
        // `DispatchOpts::timeout_override_seconds` ->
        // `effective_inactivity_timeout_seconds`). Before this fix, this
        // exact call used to write `Some(600)` here regardless.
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
        // The already-shipped config-file route (#2542/#2586): a
        // hand-authored crawl/review-shaped config can declare its own
        // per-rule `timeout_seconds`. An OMITTED `--timeout` must leave it
        // alone — this was already true before the review round, and stays
        // true (it's the `Some(n)` arm below that changes).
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
        // `procedural.noop`'s own `Default` shape — exercised here because
        // nothing guarantees a `dispatch.unit` step's config is already an
        // object before this stamp runs.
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

    // ── the `Some(n)` arm (the flag was EXPLICIT) — must OVERWRITE, always ──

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
        // The rest of the config a real grow would have merged in must
        // survive the stamp untouched.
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
        // (#2595 review round 2, MUST FIX 1) The behavior change: an
        // EXPLICIT `--timeout` now wins OUTRIGHT over a hand-authored
        // per-rule `timeout_seconds`, matching `effective_inactivity_
        // timeout_seconds`'s own `Some(n) => ... Cli` rule one layer down
        // — a direct operator override at the point of dispatch, not a
        // fallback that only fills a gap.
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
        // (#2595 review round 2, CONSIDER 7) `Step.config` is untyped — a
        // string/number/array/bool CAN reach here. Replacing the whole
        // value with `{"timeout_seconds": n}` would silently destroy
        // whatever it held; leaving it untouched instead means the step's
        // own parse fails loudly by name (`requires config.plan`) rather
        // than eating the malformed config quietly.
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
        // (#2595 review round 2, MUST FIX 4, vacuity mutation 1) A prior
        // round of this test declared only ONE non-`dispatch.unit` step
        // (`mission.coder`) — which is ALSO separately excluded by
        // `uses_coder_phase_kinds` upstream, so a mutant that replaced the
        // kind gate with "stamp every kind except the coder" left this
        // test green. A second, genuinely DISPATCHING non-unit kind
        // (`dispatch.internal`, whose own default is 3600s, not 600/900)
        // closes that gap: this is scoped to `dispatch.unit` ONLY, never to
        // `mission.coder` (which has its own stamping in
        // `register_coder_phase_kinds`) nor to any other dispatching kind
        // that has nothing to do with #2595.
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

    // (#2595 review round 2, MUST FIX 4, vacuity mutation 2) A prior round
    // of `grow_phase_stamps_the_resolved_timeout_onto_a_grown_crawl_unit_
    // step` declared exactly ONE grow template, so a mutant that scoped the
    // `stamp_unit_timeout` call to only the FIRST template's batch
    // (`if out.is_empty() { stamp_unit_timeout(...) }`) left that test
    // green too. This harness grows TWO templates from the SAME producer
    // and asserts the stamp lands on both batches, closing that gap. Both
    // the omitted-flag (`None`, nothing stamped, standing tier survives)
    // and explicit-flag (`Some(n)`, overwrite) arms are exercised through
    // the real `grow_phase` call site, not just the extracted helper above.
    type TwoTemplateCrawlPhaseFixture = (
        mission_config::PhaseConfig,
        BTreeMap<String, Vec<String>>,
        BTreeMap<String, crew::types::Task>,
        BTreeMap<String, crew::types::Step>,
    );

    fn two_template_crawl_phase_fixture() -> TwoTemplateCrawlPhaseFixture {
        let dir = TempDir::new().unwrap();
        // Leaked so the path outlives this fixture fn — the returned
        // `PhaseConfig` only holds the rendered path string, not the
        // `TempDir` guard, and this fixture is only ever used inside a
        // single test body where the process-lifetime leak is harmless.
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

    /// A grown copy whose grow keys break its kind's rule is refused when it
    /// is minted, naming the step, the key and the rule; the same graph with a
    /// legal value grows.
    #[test]
    fn grow_phase_refuses_a_grown_copy_whose_config_breaks_its_kinds_rule() {
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let declared_inputs = std::collections::BTreeSet::new();
        let collected = BTreeMap::new();
        for (draws, refused) in [(0, true), (2, false)] {
            let (mut phase, real_task_ids, tasks_by_id, steps) = two_template_crawl_phase_fixture();
            let grow = phase.tasks[0].grow.as_mut().unwrap();
            grow.config.as_object_mut().unwrap().insert("draws".to_string(), serde_json::json!(draws));
            let grown = grow_phase(&phase, "crawl-phase", &real_task_ids, &tasks_by_id, &steps, all_known, &declared_inputs, &collected, None);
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
        // (#2595 review round 2, MUST FIX 1, red-prove) The `None` arm's
        // full-path pin: an omitted `--timeout` must leave BOTH templates'
        // grown units with no `config.timeout_seconds` at all, so the
        // standing env/config/600 resolution governs each one downstream.
        let (phase, real_task_ids, tasks_by_id, steps) = two_template_crawl_phase_fixture();
        let all_known = &[darkmux_lab::crawl::unit_step::DISPATCH_UNIT_KIND];
        let declared_inputs = std::collections::BTreeSet::new();
        let collected = BTreeMap::new();

        let batches = grow_phase(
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

            // (#2595 review round 2, MUST FIX 1b provenance bridge) Feed
            // the grown step straight into the SAME parser the real
            // container-agentic dispatch path uses
            // (`crates/darkmux-lab/src/crawl/unit_step.rs::UnitStepConfig::
            // from_step`) to prove the absence survives all the way to the
            // one field `dispatch_internal::effective_inactivity_timeout_
            // seconds` reads (`DispatchOpts::timeout_override_seconds`,
            // `unit_step.rs:1496`). `dispatch_internal`'s own suite
            // (`resolved_runtime_bounds_inactivity_timeout_passes_
            // through_with_no_override` and
            // `effective_inactivity_timeout_seconds_cli_override_wins_
            // over_a_configured_env_value`) is what proves a `None` here
            // resolves to the env/config tier, not `"cli"` — this crate
            // cannot reach that private function directly, so the bridge
            // stops at the shared, public parse boundary.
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
        let grown = grow_phase(&phase, "crawl-phase", &real_task_ids, &tasks_by_id, &steps, all_known, &declared_inputs, &collected, None);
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
        let batches = grow_phase(&phase, "crawl-phase", &real_task_ids, &tasks_by_id, &steps, all_known, &Default::default(), &BTreeMap::new(), Some(900))
            .expect("an errored producer grows zero copies, never refuses the launch");
        assert_eq!(batches.len(), 2);
        for (event, grown_tasks, grown_steps, producer_error) in &batches {
            assert_eq!((event.phase.as_str(), event.from.as_str(), event.source.as_str()), ("crawl-phase", "plan-task", "plan-step"));
            assert_eq!((event.items, event.minted.len(), grown_tasks.len(), grown_steps.len()), (0, 0, 0, 0));
            let err = producer_error.as_ref().expect("the producer's failure is carried");
            assert_eq!((err.step_id.as_str(), err.status), ("plan-step", NodeStatus::Error));
        }
    }

    // (#2595 review round 2, CONSIDER 5) A hand-authored config can declare
    // a `dispatch.unit` step STATICALLY — no `grow` — and that step reaches
    // `mission_config::interpret`'s own returned map, never `grow_phase`'s.
    // These tests pin the exact composition `launch()` now runs at its own
    // call site (`interpret` -> `stamp_unit_timeout` on `all_steps`, before
    // that map's mint-time persist loop) without needing a real dispatch.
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

