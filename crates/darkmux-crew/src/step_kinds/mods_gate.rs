//! `mods.gate` (#2310 P4c-2b, fixed post-review in PR #2357) — the
//! create-mods confirmation gate. DESIGN.md "the changed files name the
//! test targets, which is what makes confirmation cheap enough to do per
//! finding": APPLY a mod's kit onto a scratch copy of the source checkout,
//! then run `config.test_command` (when the review declared one) against
//! THAT patched copy, and record the outcome onto every stored mod naming
//! `config.for_key` ([`mods::record_gate`]).
//!
//! **MUST FIX A (PR #2357 review, proven).** The first shipped version of
//! this kind ran `test_command` directly in the READ-ONLY source mirror,
//! never touching the mod's own kit at all — so `gate.passed` measured
//! "does the baseline tree's test suite pass", the SAME answer for every
//! mod regardless of what it proposed, and a wrong mod would have shipped
//! as a confirmed suggestion. [`gate_one_mod`] now: resolves the single
//! source checkout under `config.workdir` (the crawl's own `tree_root`,
//! whose only child is the materialized source — `resolve_single_source_dir`),
//! copies it to a scratch dir ([`copy_dir_recursive`] — never `git
//! worktree add`, which would need the mirror to be a real git checkout;
//! a plain copy works for any source and leaves the mirror provably
//! untouched, asserted by this module's own tests), `git apply --check`
//! then `git apply`s the mod's kit there, and only THEN runs
//! `test_command` — inside the PATCHED copy.
//!
//! **MUST FIX B (PR #2357 review, proven live).** The pre-fix `workdir`
//! was `tree_root` itself — one level ABOVE the actual checkout (the
//! crawl mounts `/workspace/<source>/...`; `tree_root` is the PARENT of
//! `<source>`) — so a real `npm test` found no `package.json` and every
//! gate silently measured "this command can't find its project", not
//! "does the test suite pass". Fixed by construction here: [`gate_one_mod`]
//! always runs `test_command` inside the RESOLVED source checkout (the
//! scratch copy's own root once MUST FIX A applies), never `tree_root`.
//! A genuine INFRASTRUCTURE failure (workdir missing, more than one
//! source checkout resolved, the scratch copy could not be made, the
//! command could not even be spawned) is a SKIP (`gate_skipped_reason`),
//! never `passed: false` — that distinction is the whole point of MUST
//! FIX B: an operator reading a mod's gate must be able to tell "the
//! change is bad" from "the gate itself couldn't run" at a glance.
//!
//! **Mission-agnostic by construction**, same discipline every other
//! `step_kinds::` Tier 1 kind in this crate follows: this reads/writes the
//! SHARED mod store (`crate::mods`) keyed by a finding key handed in
//! through config, never a review or crawl type.
//!
//! **Tier 1 (#1352).** A fixed procedure — apply a kit (or don't), run one
//! command (or don't), write one fact onto zero or more already-stored
//! records — config-driven, no caller-supplied strategy, no per-mission
//! control flow. Physically its own file (not folded into `builtins.rs`,
//! already ~4200 lines) for the same monolith-avoidance reason
//! `deliver_github_review.rs` states for itself.
//!
//! **Every non-"real gate ran" outcome is a named SKIP, never a fabricated
//! pass or fail:**
//! - no `test_command` configured → `"no test_command configured"`
//! - the mod's kit isn't a unified diff (or has none) → `"no applicable
//!   kit"` (only a `kit_kind == "unified-diff"` mod can be mechanically
//!   applied — see `deliver_github_review`'s own doc on why an opaque kit
//!   is never treated as a patch)
//! - `config.workdir` missing/unreadable, or it resolves to zero or more
//!   than one source checkout, or the scratch copy/command could not even
//!   be spawned → a workdir/infra reason naming what failed
//!
//! **(#2532) The sibling kind reading the same key disagrees on purpose.**
//! `procedural.shell` — which in `review.json`'s `create-mod` task reads the
//! very same grown `config.workdir` and runs BEFORE this kind — treats a
//! missing workdir as a step ERROR, not a skip. The two are not drifting:
//! a SKIP here is DATA about one mod, and exists precisely so a reader can
//! tell "the change is bad" from "the gate couldn't run"; a shell step
//! writes no verdict, so it has no honest success to report for a command
//! that never ran. The consequence is stated where the decision is
//! recorded (`builtins::resolve_shell_cwd`): that error means this gate
//! never runs, which is the loud signal, not a silent one.
//!
//! **(#3758) What is gated is what is suggested.** The kit is read with the
//! one parser delivery renders from (`crate::diff::parse_diff`). Each hunk's
//! old lines must be the checkout's lines at its `-N` (where delivery
//! anchors the suggestion), and its `+M` must be where `-N` and the earlier
//! hunks put it (git places a hunk by `+M`). The gate then applies those
//! parsed hunks re-serialized with their counts from the body
//! ([`canonical_patch`]), so the tree the test command runs in carries
//! exactly the change delivery suggests. A kit failing either start check is
//! refused (`passed: false`, `applied: false`), its reason naming the hunk
//! and the line to use ([`misplaced_hunk`]). So is a kit whose paths are not
//! plain and distinct ([`kit_paths_refusal`]), one delivery would map to
//! other paths ([`delivery_reads_other_paths`]), and, as the backstop for
//! any way git and the parser ever diverge, one where a file git wrote is
//! not byte for byte the parsed hunks applied in Rust ([`applied_differs`]).
//! Delivery checks `-N` again against the PR head before it posts.
//!
//! A kit that DOES apply and whose `test_command` DOES run is the only
//! path that ever produces a real `GateOutcome` — `passed: true` (the
//! patched checkout's own test run exited 0) or `passed: false` (kit
//! failed to apply, `reason: "kit did not apply"`; or it applied and the
//! patched checkout's test run exited nonzero). `deliver_github_review`'s
//! own render already tells "confirmed"/"failed"/"never gated" apart
//! (`GatedMod::gate_passed: Some(true)`/`Some(false)`/`None`), so an
//! honest skip reads correctly downstream with no special-casing there.
//!
//! **A nonzero test exit is DATA, not a step failure.** Unlike
//! `procedural.shell` (which bails the step on a nonzero exit), this kind
//! never fails the STEP over the command's own exit code, or over a kit
//! that failed to apply — either is exactly as valid an outcome as a
//! pass; only a genuine infrastructure problem (an unreadable mod store, a
//! malformed config) fails the step itself. A `test_command` that exceeds
//! `runtime.step_command_timeout_seconds` is likewise a named SKIP
//! (`"test_command exceeded <n>s"`, #2361 / swarm S4-4), never a
//! fabricated `passed: false`: a suite that hung says nothing about the
//! kit.
//!
//! # Trust boundary — a gate run EXECUTES model-authored code (S5-1)
//!
//! This is the one place in darkmux where a MODEL's product is not just
//! recorded but RUN. The gate applies a mod's kit — written by whatever
//! model the create-mods seat was staffed with — to a scratch copy and
//! then runs the operator's `test_command` inside that patched tree, as
//! the darkmux user, with that user's filesystem and network. A kit is
//! only a "small unified diff" by convention: one that edits
//! `package.json`'s `scripts`, a `Makefile`, `conftest.py`, `build.rs`,
//! `.cargo/config.toml`, or any file the test command loads is model code
//! that executes the moment the gate runs. `git apply --check` proves a
//! patch APPLIES; it says nothing about what the patched tree then does.
//!
//! What bounds the blast radius (#2973): the patch lands in a throwaway
//! copy (the source checkout is never patched), kit paths that escape the
//! checkout are refused before the apply, the command is killed at the
//! configured deadline, and by default it runs in a CONTAINER
//! (`gate_image`): the patched copy mounted at `/workspace` and nothing
//! else, `--network none`, `--cap-drop=ALL`, no new privileges, `sh` as the
//! entrypoint, removed when it exits (and removed by name if the deadline
//! kills its client). Running on the host takes an explicit
//! `gate_on_host: true`, and then nothing bounds the command's own
//! privileges, its network, or what it writes outside the scratch dir: treat
//! that on a machine holding credentials as the decision it is. A
//! `test_command` with neither set is refused, every mod recording why; an
//! operator who configures no `test_command` never executes anything (the
//! gate skips with `"no test_command configured"`).

use crate::mods::{self, GateOutcome, ModRecord};
use crate::step_config::{load_checked, non_blank, ConfigKind, ModsGateConfig};
use crate::step_kinds::registry::StepKindRegistry;
use crate::step_kinds::types::{CwdPolicy, SeatClaim, StepKind, StepOutcome, StepRunCtx};
use crate::types::{Step, Task};
use darkmux_types::session_id::SessionScope;
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const MODS_GATE_KIND: &str = ConfigKind::ModsGate.id();

/// What one `mods.gate` step reports as its own output — a small summary,
/// never the gated mods themselves (a reader wanting those reads the mod
/// store, the same discipline `dispatch.summary` uses for findings).
#[derive(Debug, Clone, Serialize)]
struct GateSummary {
    for_key: String,
    mods_seen: usize,
    mods_gated: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped_reason: Option<String>,
}

pub struct ModsGateStepKind;

impl StepKind for ModsGateStepKind {
    /// (#2394) [`SeatClaim::NoModel`] — this kind runs an operator-supplied `test_command` per mod; it
    /// dispatches nothing. Bounded by `runtime.dispatch_free_concurrency`
    /// and, per command, by `runtime.step_command_timeout_seconds` — never
    /// by an endpoint's concurrency limit.
    /// The `test_command` per mod is why the dispatch-free cap is a real
    /// number and not "unbounded": N of these at once is N test suites.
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
        MODS_GATE_KIND
    }

    fn display_name(&self) -> &'static str {
        "Gate"
    }

    /// (#1979) No model work, no dispatch session — same opt-out
    /// `deliver.github_review`/`procedural.shell` use.
    fn session_scope(&self) -> SessionScope {
        SessionScope::None
    }

    /// (#2577 audit) `CwdPolicy::NoAmbientDependency` (the trait default,
    /// stated explicitly here) — this kind's `git`/`sh -c` calls always
    /// run against `gate_one_mod`'s resolved `scratch_checkout`, itself
    /// derived from `config.workdir` (required; see `gate_one_mod`'s own
    /// doc), never the process's own ambient directory. A missing/
    /// unresolvable `config.workdir` is a named SKIP before any subprocess
    /// spawns at all.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(&self, step: &Step, _task: &Task, _input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
        let cfg: ModsGateConfig = load_checked(step, ConfigKind::ModsGate)?;
        let for_key = cfg.for_key.as_str();
        let test_command = non_blank(cfg.test_command);
        let test_command = test_command.as_deref();
        let workdir = cfg.workdir.as_deref();
        // The step's one read of `runtime.sandbox`: where the proposing
        // sandbox saw the tree (the kit's paths) and where the gate runs.
        let sandbox = darkmux_sandbox::selection().map(|s| s.kind);
        let kind = sandbox.as_ref().ok().copied();
        let placement = configured_gate_placement(non_blank(cfg.gate_image).as_deref(), cfg.gate_on_host.is_some_and(|f| f.0), sandbox);

        let root = mods::mods_dir();
        let all = mods::load_all_at(&root).context("loading the mod store")?;
        let targets = mods::mods_for(&all, for_key);

        // (#2310 P4c-2b PR #2357 review) The DOCUMENT-level skip reason
        // (no `test_command` at all) is computed once; a PER-MOD skip
        // reason (no applicable kit, workdir/infra trouble) is computed
        // per mod inside `gate_one_mod` instead — the two are different
        // questions and must not collapse into one summary field.
        let no_command_reason = document_skip_reason(test_command, &placement);
        // The source id is the name of the one checkout beneath the workdir —
        // the same resolution `gate_one_mod` applies the kit in. Recorded on
        // every mod this step gates that arrived without one, so the deliverer
        // can map container-coordinate kits the way the gate did.
        let resolved_source: Option<String> = workdir
            .and_then(|w| resolve_single_source_dir(Path::new(w)).ok())
            .and_then(|d| d.file_name().and_then(|n| n.to_str()).map(str::to_string));
        // (#3112 review) Where the proposing sandbox saw the workdir, recorded
        // beside the source so the deliverer maps a host-seen kit too.
        let tree_seen = gate_tree_seen(workdir, kind);
        let mut mods_gated = 0usize;
        for m in &targets {
            // A mutation self-check on this line is documented in this
            // module's own test module (`a_mod_already_gated_is_left_
            // untouched_on_a_second_pass`'s own doc) — it is a
            // performance optimization (skip the process spawn entirely),
            // never the correctness guard; `mods::record_gate`'s own
            // already-gated check is that guard.
            if m.gate.is_some() || m.gate_skipped_reason.is_some() {
                continue;
            }
            let (outcome, skip_reason) = match test_command {
                None => (None, no_command_reason.clone()),
                Some(cmd) => gate_one_mod(m, cmd, workdir, &placement, kind),
            };
            let res = mods::record_gate_with_source_root(&root, &m.key, outcome, skip_reason.as_deref(), resolved_source.as_deref(), tree_seen.as_deref())
                .with_context(|| format!("step `{}`: recording the gate for mod `{}`", step.id, m.key))?;
            if res == mods::Materialized::Created {
                mods_gated += 1;
            }
        }

        let summary =
            GateSummary { for_key: for_key.to_string(), mods_seen: targets.len(), mods_gated, skipped_reason: no_command_reason };
        Ok(StepOutcome {
            output: serde_json::to_string(&summary).context("serializing the gate summary")?,
            flow_records: Vec::new(),
            degraded: None,
        })
    }
}

/// Gate ONE mod against `command`, run inside a scratch copy of its
/// `for` finding's source checkout with the mod's own kit applied first —
/// MUST FIX A/B's whole point. Returns `(Some(outcome), None)` for a real
/// gate run (pass or fail), or `(None, Some(reason))` for an infra-level
/// skip. NEVER `(Some(outcome), Some(reason))` or `(None, None)` — exactly
/// one of the two is populated, always.
fn gate_one_mod(
    m: &ModRecord,
    command: &str,
    workdir: Option<&str>,
    placement: &Result<GatePlacement, String>,
    kind: Option<darkmux_sandbox::BackendKind>,
) -> (Option<GateOutcome>, Option<String>) {
    let placement = match placement {
        Ok(p) => p,
        Err(refused) => return (None, Some(refused.clone())),
    };
    match apply_kit_in_scratch(m, workdir, kind) {
        Err(reason) => (None, Some(reason)),
        Ok((_scratch, _, KitApplied::No(reason))) => (
            Some(GateOutcome {
                passed: false,
                command: command.to_string(),
                exit_code: None,
                applied: Some(false),
                reason: Some(reason),
            }),
            None,
        ),
        // (#2310 P4c-2b PR #2357 review MUST FIX B) `test_command` runs
        // INSIDE the checkout, never `workdir`/`tree_root` — the whole point
        // of the fix. A command that cannot even be SPAWNED (a missing
        // interpreter, a workdir that vanished) is an infra skip; a command
        // that runs and exits nonzero is a real, data `passed: false`.
        //
        // (#2361, swarm S4-4) BOUNDED, in its own process group, and
        // registered with the child registry — see
        // `crate::bounded_command`'s module doc for the three failures the
        // unbounded `.output()` here produced live. A command that outruns
        // `runtime.step_command_timeout_seconds` is a named SKIP, not a
        // `passed: false`: a suite that hung says nothing about the kit.
        Ok((_scratch, scratch_checkout, KitApplied::Yes)) => run_gate_command(placement, command, &scratch_checkout),
    }
}

/// Whether the mod's kit changed the scratch checkout. A kit that does not
/// apply is DATA about the mod (`passed: false`, `applied: false`), never
/// an infra skip; the reason says which way it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KitApplied {
    Yes,
    No(String),
}

/// [`gate_one_mod`]'s steps up to its `test_command`: the kit and the one
/// source checkout it applies to, a scratch copy of that checkout, the kit
/// as a patch file beside it, and the apply. `Err` is an infra-level skip
/// reason; the scratch dir is returned so it outlives the gate command.
/// `kind` is the step's read of the sandbox, where the kit's paths were seen.
fn apply_kit_in_scratch(
    m: &ModRecord,
    workdir: Option<&str>,
    kind: Option<darkmux_sandbox::BackendKind>,
) -> Result<(tempfile::TempDir, PathBuf, KitApplied), String> {
    let (source_dir, kit) = gate_inputs(m, workdir)?;
    let (scratch, scratch_checkout) = scratch_copy(&source_dir)?;
    let patch_path = write_kit_patch(scratch.path(), &source_dir, kit, kind)?;
    if let Some(refused) = delivery_reads_other_paths(m, &source_dir, workdir, kind, &patch_path) {
        return Ok((scratch, scratch_checkout, KitApplied::No(refused)));
    }
    let applied = apply_kit(scratch.path(), &scratch_checkout, &patch_path)?;
    Ok((scratch, scratch_checkout, applied))
}

/// (#3758) Why the kit is refused when delivery, mapping it by the record's
/// own source ([`mods::kit_in_repo_coords`], after this gate fills what the
/// record lacks), would read other file paths than the gate applies from
/// `patch_path`: the change would be tested on one file and suggested on
/// another, or nowhere.
fn delivery_reads_other_paths(
    m: &ModRecord,
    source_dir: &Path,
    workdir: Option<&str>,
    kind: Option<darkmux_sandbox::BackendKind>,
    patch_path: &Path,
) -> Option<String> {
    let mut recorded = m.clone();
    let resolved = source_dir.file_name().and_then(|n| n.to_str());
    mods::fill_gate_source(&mut recorded, resolved, gate_tree_seen(workdir, kind).as_deref());
    let delivered = mods::kit_in_repo_coords(&recorded).unwrap_or_default();
    let gated = std::fs::read_to_string(patch_path).unwrap_or_default();
    let paths = |kit: &str| crate::diff::parse_diff(kit).into_iter().map(|(path, _)| path).collect::<Vec<_>>();
    (paths(&delivered) != paths(&gated)).then(|| {
        "delivery would read this kit's file paths differently from the gate (the record names a source other than \
         the checkout it was gated in), so the gate did not apply it"
            .to_string()
    })
}

/// The mod's unified-diff kit and the one source checkout beneath
/// `workdir` it applies to, or why there is nothing to gate.
fn gate_inputs<'m>(m: &'m ModRecord, workdir: Option<&str>) -> Result<(PathBuf, &'m str), String> {
    if m.kit_kind.as_deref() != Some("unified-diff") {
        // (#2310 P4c-2b PR #2357 review MUST FIX A) Only a kit DECLARED as
        // a unified diff can be mechanically applied — same discipline
        // `deliver_github_review`'s own suggestion-block rendering
        // follows for the identical reason (an opaque kit is never
        // guessed at). A kit-less mod (attachments only) falls here too.
        return Err("no applicable kit".to_string());
    }
    let kit = m.kit.as_deref().ok_or("no applicable kit")?;
    let workdir = workdir.ok_or("no workdir configured")?;
    let source_dir = resolve_single_source_dir(Path::new(workdir))?;
    Ok((source_dir, kit))
}

/// A scratch dir holding a copy of `source_dir` at `<scratch>/checkout`,
/// detached from git.
fn scratch_copy(source_dir: &Path) -> Result<(tempfile::TempDir, PathBuf), String> {
    let scratch = new_scratch_dir().map_err(|e| format!("could not create a scratch dir: {e}"))?;
    let scratch_checkout = scratch.path().join("checkout");
    copy_dir_recursive(source_dir, &scratch_checkout).map_err(|e| format!("could not copy the source checkout: {e}"))?;
    // (#2361, swarm S5-6a) The copy must not carry the source's `.git`. A
    // materialized source is a LINKED WORKTREE, so its `.git` is a small
    // FILE (`gitdir: …/worktrees/<id>`) pointing back at the shared bare
    // mirror — copied verbatim, the scratch becomes a second live worktree
    // of that mirror, and a `test_command` that does any git write (`git
    // stash`, `git commit`, `git checkout`) mutates the mirror every other
    // unit in the run is reading from. Nothing here needs a repo: `git
    // apply` runs as a raw patch tool under `GIT_CEILING_DIRECTORIES`
    // (below), which is the mode this kind already wants.
    strip_git_dir(&scratch_checkout).map_err(|e| format!("could not detach the scratch copy from git: {e}"))?;
    Ok((scratch, scratch_checkout))
}

/// (#3112 review) Where the configured sandbox saw the gate's workdir (the
/// tree the proposing dispatch ran in), recorded on each gated mod.
fn gate_tree_seen(workdir: Option<&str>, kind: Option<darkmux_sandbox::BackendKind>) -> Option<String> {
    workdir.map(|w| darkmux_sandbox::seen_at(kind, Path::new(w), "/workspace"))
}

/// `kit` in the coordinates of the checkout `source_dir` (whose directory
/// name is the source id), its headers mapped off `/workspace/<source>/` or
/// the host-seen `<tree_seen>/<source>/` (#3112 review).
fn gate_kit_mapped(kit: &str, source_dir: &Path, tree_seen: &str) -> String {
    match source_dir.file_name().and_then(|n| n.to_str()) {
        Some(source_id) if !source_id.trim().is_empty() => mods::strip_kit_source_prefix_under(Some(tree_seen), source_id, kit),
        _ => kit.to_string(),
    }
}

/// `kit` written as `<scratch>/mod.patch`, in the coordinates of the
/// checkout copied from `source_dir`, and terminated.
fn write_kit_patch(scratch: &Path, source_dir: &Path, kit: &str, kind: Option<darkmux_sandbox::BackendKind>) -> Result<PathBuf, String> {
    // (live proof 2026-09-05) A create-mod dispatch carries no `context.source`,
    // so its kit reaches the store in container coordinates — `a/<source
    // id>/src/x.ts` — with nothing having mapped it (`create_from_emission`
    // maps only when the emission names a source). The gate has just resolved
    // the one source checkout beneath the workdir, and that directory's name
    // IS the source id, so map here; a kit already in repo coordinates is a
    // no-op for the `a/`/`b/`-marked headers (see `strip_kit_source_prefix`).
    // (#3112 review) Where the proposing sandbox saw the tree: the kit may
    // name its files under that root instead of `/workspace`.
    let tree_seen = darkmux_sandbox::seen_at(kind, source_dir.parent().unwrap_or(source_dir), "/workspace");
    let mapped_kit = gate_kit_mapped(kit, source_dir, &tree_seen);
    let kit = mapped_kit.as_str();
    let patch_path = scratch.join("mod.patch");
    // (#2387) Terminate the patch. A kit arrives as a JSON string, which
    // needs no trailing newline and rarely has one; `git apply` reads an
    // unterminated last hunk line as "corrupt patch" — three of four kits in
    // the first live review run failed here byte-for-byte applicable.
    let kit: std::borrow::Cow<str> = if kit.ends_with('\n') { kit.into() } else { format!("{kit}\n").into() };
    std::fs::write(&patch_path, kit.as_bytes())
        .map_err(|e| format!("could not write the mod's kit to a scratch file: {e}"))?;
    Ok(patch_path)
}

/// Apply `patch_path` to `scratch_checkout` as a raw patch tool, and say
/// whether the checkout changed. `Err` is an infra-level skip reason.
fn apply_kit(scratch: &Path, scratch_checkout: &Path, patch_path: &Path) -> Result<KitApplied, String> {
    // (#2310 P4c-2b PR #2357 round-2 review item 2, proven live) Without
    // `GIT_CEILING_DIRECTORIES`, `git apply` run from `scratch_checkout`
    // walks UP looking for a `.git` — if the scratch dir happens to sit
    // under an AMBIENT git repo (a real risk: `tempfile::TempDir::new()`
    // uses `$TMPDIR`, which is not always outside every repo on disk),
    // git resolves the patch against that ambient repo's root instead of
    // `scratch_checkout`, and `git apply`/`--check` reports SUCCESS while
    // touching nothing in the checkout at all — reproduced manually: the
    // exact same patch, same cwd, differs ONLY in this env var, and only
    // the ceiling'd run actually changes the file. Bounding repo discovery
    // AT `scratch` (one level above the checkout, where nothing
    // this kind ever writes a `.git`) means `git` finds no repo at all —
    // exactly the "operate as a raw patch tool" mode this kind needs.
    let ceiling = scratch.to_string_lossy().to_string();

    // `git apply --check` first — a dry run that never touches the
    // checkout, so a kit that fails to apply, or (#3758) whose hunks do not
    // sit where their headers say, is refused before anything is mutated.
    check_kit(scratch_checkout, patch_path, &ceiling).and_then(|checked| {
        checked.map_or_else(
            |refused| Ok(KitApplied::No(refused)),
            |expected| apply_checked(scratch_checkout, patch_path, &ceiling, &expected),
        )
    })
}

/// The real apply of a kit [`check_kit`] passed, between two snapshots of
/// the checkout, and what it means ([`applied_verdict`]). `Err` is an
/// infra-level skip (a snapshot could not be taken).
///
/// (#2310 P4c-2b PR #2357 round-2 review item 2) The snapshot BEFORE the
/// real apply is the backstop for the ambient-repo failure even when
/// `GIT_CEILING_DIRECTORIES` alone doesn't catch it (a future git version, a
/// different ambient-repo shape): `git apply` reporting exit 0 is not proof
/// the checkout changed; comparing the tree itself is.
fn apply_checked(checkout: &Path, patch_path: &Path, ceiling: &str, expected: &ExpectedFiles) -> Result<KitApplied, String> {
    let snapshot = |when: &str| {
        tree_snapshot(checkout).map_err(|_| format!("could not fingerprint the scratch checkout {when} applying"))
    };
    snapshot("before").and_then(|before| {
        if !git_apply(checkout, patch_path, ceiling) {
            // `--check` passed but the real apply failed anyway (rare — a
            // race on the scratch dir, a disk error) — same "kit did not
            // apply" data outcome, not a skip: the reviewer asked for the
            // kit's OWN applicability to be the signal, and this IS that.
            return Ok(KitApplied::No(KIT_DID_NOT_APPLY.to_string()));
        }
        snapshot("after").map(|after| applied_verdict(checkout, &before, &after, expected))
    })
}

/// `git apply` of `patch_path` in `checkout` as a raw patch tool (repo
/// discovery bounded at `ceiling`): whether it ran and exited 0.
fn git_apply(checkout: &Path, patch_path: &Path, ceiling: &str) -> bool {
    darkmux_types::host_git::HostGit::trusted(checkout)
        .command(&["apply", &patch_path.to_string_lossy()])
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// What an apply git reported as successful means, from the checkout's
/// snapshots `before` and `after` it.
fn applied_verdict(checkout: &Path, before: &TreeSnapshot, after: &TreeSnapshot, expected: &ExpectedFiles) -> KitApplied {
    if before == after {
        // (#2310 P4c-2b PR #2357 round-2 review item 2, proven live) The
        // exact reproduction: `git apply` exited 0 but the tree it
        // reported applying to is byte-identical to before. Never a
        // false `applied: true` — this IS "the kit did not apply",
        // stated with the precise reason a reader can act on.
        return KitApplied::No("apply reported success but changed nothing".to_string());
    }
    applied_refusal(checkout, before, after, expected).map_or(KitApplied::Yes, KitApplied::No)
}

/// (#3758) Why what git wrote is refused, or `None`: it must have changed
/// exactly the files the kit names, nothing else ([`changed_paths_refusal`]),
/// and each of them must hold, byte for byte, the kit's hunks applied as
/// delivery reads them ([`applied_differs`]). Any way git and the parser
/// ever diverge (a file system folding two of the kit's names into one
/// file, a git version) fails closed here.
fn applied_refusal(checkout: &Path, before: &TreeSnapshot, after: &TreeSnapshot, expected: &ExpectedFiles) -> Option<String> {
    changed_paths_refusal(before, after, expected).or_else(|| applied_differs(checkout, expected))
}

/// Each file the kit names, with the bytes it must hold once applied.
type ExpectedFiles = Vec<(String, Vec<u8>)>;

/// (#3758) Why the applied checkout is refused: a file whose bytes are not
/// the ones [`expected_files`] computed, or `None`.
fn applied_differs(checkout: &Path, expected: &ExpectedFiles) -> Option<String> {
    expected.iter().any(|(path, want)| std::fs::read(checkout.join(path)).ok().as_deref() != Some(want.as_slice())).then(|| {
        "git's result for a file the kit names differs from the kit's hunks applied as delivery reads them, so the \
         gate refused it"
            .to_string()
    })
}

/// (#3758) Every file `canonical` names, with its bytes in (the unpatched)
/// `checkout` after its parsed hunks are applied in Rust, or `None` when a
/// hunk falls outside its file.
fn expected_files(checkout: &Path, canonical: &str) -> Option<ExpectedFiles> {
    crate::diff::parse_diff(canonical)
        .into_iter()
        .map(|(path, hunks)| {
            let base = std::fs::read(checkout.join(&path)).unwrap_or_default();
            expected_after(&base, &hunks).map(|bytes| (path, bytes))
        })
        .collect()
}

/// `base` with `hunks` (in order, old-file coordinates) applied: each old
/// side's lines replaced by its new side's, every new line ending in `\n`.
fn expected_after(base: &[u8], hunks: &[crate::diff::Hunk]) -> Option<Vec<u8>> {
    let mut lines: Vec<Vec<u8>> = base.split_inclusive(|b| *b == b'\n').map(<[u8]>::to_vec).collect();
    let mut delta: i64 = 0;
    for h in hunks {
        let old_len = h.old_block.len();
        // A pure insertion goes AFTER its old line; a replacement starts AT it.
        let at = h.old_start as i64 - i64::from(old_len > 0) + delta;
        let at = usize::try_from(at).ok().filter(|at| at + old_len <= lines.len())?;
        lines.splice(at..at + old_len, h.new_block.iter().map(|l| format!("{l}\n").into_bytes()));
        delta += h.new_block.len() as i64 - old_len as i64;
    }
    Some(lines.concat())
}

/// A kit git refuses outright.
const KIT_DID_NOT_APPLY: &str = "kit did not apply";

/// (#3758) The kit at `patch_path`: its paths checked ([`kit_paths_refusal`]),
/// each hunk's old lines checked at its `-N` ([`misplaced_hunk`]), then
/// rewritten there as its canonical patch ([`canonical_patch`]), then `git
/// apply --check`ed in `scratch_checkout`: `Ok(Ok(expected))` when all hold,
/// with the bytes each file must hold once applied ([`expected_files`]),
/// `Ok(Err(why))` when the kit is refused, `Err` when git could not run or
/// the patch file could not be read or written (an infra skip).
fn check_kit(scratch_checkout: &Path, patch_path: &Path, ceiling: &str) -> Result<Result<ExpectedFiles, String>, String> {
    let kit = std::fs::read_to_string(patch_path).map_err(|e| format!("could not read the kit back: {e}"))?;
    if let Some(refused) = kit_paths_refusal(&kit) {
        return Ok(Err(refused));
    }
    // `-N` first: it is what delivery anchors on and what every later
    // start is derived from, so its refusal is the one that names the fix.
    if let Some(refused) = misplaced_hunk(scratch_checkout, &kit) {
        return Ok(Err(refused));
    }
    let canonical = match canonical_patch(scratch_checkout, &kit) {
        Ok(canonical) => canonical,
        Err(refused) => return Ok(Err(refused)),
    };
    std::fs::write(patch_path, &canonical).map_err(|e| format!("could not write the canonical patch: {e}"))?;
    // No `--recount` (it used to forgive a model's miscounted headers): the
    // canonical patch's counts ARE its body's, and with `--recount` a line
    // after the body (a closing fence) made git fall back to the header's
    // counts and apply less than delivery would suggest.
    let out = darkmux_types::host_git::HostGit::trusted(scratch_checkout)
        .command(&["apply", "--check", &patch_path.to_string_lossy()])
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .output()
        .map_err(|e| format!("could not run `git apply --check`: {e}"))?;
    if !out.status.success() {
        // (#2310 P4c-2b PR #2357 review MUST FIX A) A kit that does not
        // apply is DATA about the mod, not an infrastructure failure —
        // `passed: false`, `applied: false`, never a skip.
        return Ok(Err(KIT_DID_NOT_APPLY.to_string()));
    }
    Ok(expected_files(scratch_checkout, &canonical).ok_or_else(|| KIT_DID_NOT_APPLY.to_string()))
}

/// (#3758) Why the kit's file paths are refused: one that is not a plain
/// relative path (an empty, `.` or `..` part, so a `//`, a leading or
/// trailing `/`; or a `\`), or two sections naming one file as written or
/// by letter case, which git chains, or a case-insensitive file system
/// folds, into one file while each is checked alone.
fn kit_paths_refusal(kit: &str) -> Option<String> {
    let mut seen = std::collections::BTreeSet::new();
    for (path, _) in crate::diff::parse_diff(kit) {
        if path.contains('\\') || path.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
            return Some(
                "a file path in the kit is not a plain relative path (an empty, `.` or `..` part, or a `\\`), so the \
                 gate did not apply it"
                    .to_string(),
            );
        }
        if !seen.insert(path.to_lowercase()) {
            return Some(
                "two sections of the kit name the same file (as written or by letter case), so the gate did not apply it"
                    .to_string(),
            );
        }
    }
    None
}

/// (#3758) The kit as the gate applies it: every hunk the shared parser
/// (`crate::diff::parse_diff`, the one delivery renders from) reads, written
/// back out with its counts taken from its body, so the change git applies
/// and the test command runs against is exactly the change delivery
/// suggests. A model's miscounted header is forgiven here, as `--recount`
/// forgave it, and prose or a fence around the diff is dropped.
///
/// The starts are never rewritten. git places a hunk by its `+M`, delivery
/// anchors the suggestion at its `-N`, so a `+M` other than where `-N` and
/// the earlier hunks of the same file put it is refused (`Err`, naming both
/// lines), as is a hunk starting before the previous one ends, or a kit with
/// no hunk the parser reads. The reason carries numbers only: it is rendered
/// into the review body.
fn canonical_patch(checkout: &Path, kit: &str) -> Result<String, String> {
    let files = crate::diff::parse_diff(kit);
    if files.is_empty() {
        return Err("no hunk of the kit reads as a unified diff, so the gate has nothing to apply".to_string());
    }
    let mut out = String::new();
    let mut nth = 0usize;
    for (path, hunks) in &files {
        let old_side = if hunks.iter().all(|h| h.old_block.is_empty()) && read_in_checkout(checkout, path).is_none() {
            "/dev/null".to_string()
        } else {
            format!("a/{path}")
        };
        out.push_str(&format!("--- {old_side}\n+++ b/{path}\n"));
        let mut growth: i64 = 0;
        let mut next_free: u32 = 0;
        for h in hunks {
            nth += 1;
            out.push_str(&canonical_hunk(h, nth, growth, next_free)?);
            growth += h.new_block.len() as i64 - h.old_block.len() as i64;
            next_free = h.old_start.saturating_add((h.old_block.len() as u32).max(1));
        }
    }
    Ok(out)
}

/// The `nth` hunk of the kit, its file's earlier hunks having grown it by
/// `growth` lines and ended before old line `next_free`.
fn canonical_hunk(h: &crate::diff::Hunk, nth: usize, growth: i64, next_free: u32) -> Result<String, String> {
    let (old_len, new_len) = (h.old_block.len() as i64, h.new_block.len() as i64);
    if h.old_start < next_free {
        return Err(format!(
            "hunk {nth} of the kit starts at old line {}, before the hunk above it ends; the gate applies a file's hunks \
             in order, so it did not apply it",
            h.old_start
        ));
    }
    let new_start = canonical_new_start(h.old_start as i64, old_len, new_len) + growth;
    if new_start != h.new_start as i64 {
        return Err(format!(
            "hunk {nth} of the kit puts its new lines at line {} in its @@ header, but its old lines at line {} put them at \
             line {new_start}; git places a hunk by its new line, so the change tested would not be the one suggested, \
             and the gate did not apply it (set the header's +M to {new_start})",
            h.new_start, h.old_start
        ));
    }
    let mut text = format!("@@ -{},{old_len} +{new_start},{new_len} @@\n", h.old_start);
    h.body.iter().for_each(|line| {
        text.push_str(line);
        text.push('\n');
    });
    Ok(text)
}

/// Where a hunk's new lines start in a file no earlier hunk changed: at its
/// old start, or (unified-diff convention for an empty side) one past it
/// for a pure insertion and one before it for a pure deletion.
fn canonical_new_start(old_start: i64, old_len: i64, new_len: i64) -> i64 {
    match (old_len, new_len) {
        (0, _) => old_start + 1,
        (_, 0) => old_start - 1,
        _ => old_start,
    }
}

/// (#3758) Why the kit is refused when a hunk's old lines are not at its
/// header's `-N` in the (still unpatched) checkout, or `None`.
///
/// `git apply` places a hunk where its context matches, starting from its
/// `+N`, so it applies a kit whose `-N` is wrong without a word. Delivery
/// anchors a gate-passed hunk's one-click suggestion at `-N`
/// (`deliver_github_review::render_gated_mod`), so such a kit would post a
/// suggestion over lines it never touches. The check reads the kit through
/// the same parser delivery uses (`crate::diff`) and compares each hunk's
/// old side with the file directly. Refusing rather than re-anchoring keeps
/// the stored kit the one artifact every reader can trust. The reason is
/// built from numbers only, never the kit's text: it is rendered into the
/// review body.
fn misplaced_hunk(checkout: &Path, kit: &str) -> Option<String> {
    crate::diff::parse_diff(kit)
        .iter()
        .flat_map(|(path, hunks)| hunks.iter().map(move |h| (path, h)))
        .enumerate()
        .find_map(|(i, (path, h))| hunk_refusal(checkout, i + 1, path, h))
}

/// [`misplaced_hunk`] for the `nth` hunk of the kit, on `path`.
fn hunk_refusal(checkout: &Path, nth: usize, path: &str, h: &crate::diff::Hunk) -> Option<String> {
    if h.old_block.is_empty() {
        // A pure insertion replaces nothing, so delivery never anchors a
        // suggestion on it.
        return None;
    }
    let Some(text) = read_in_checkout(checkout, path) else {
        return Some(format!(
            "hunk {nth} of the kit names a file the gate could not read inside the checkout, so where it lands \
             cannot be checked; the gate did not apply it"
        ));
    };
    let lines: Vec<&str> = text.lines().collect();
    let line_at = |n: u32| n.checked_sub(1).and_then(|i| lines.get(i as usize)).copied();
    if crate::diff::old_side_at(h, h.old_start, line_at) {
        return None;
    }
    Some(not_at_header(nth, h.old_start, &crate::diff::old_side_starts(h, &lines)))
}

/// The refusal for a hunk whose header names old line `named` while its old
/// lines start at `found` (one line, none, or several).
fn not_at_header(nth: usize, named: u32, found: &[u32]) -> String {
    let where_ = match found {
        // Lines that are nowhere in the file: the kit does not apply at all.
        [] => return KIT_DID_NOT_APPLY.to_string(),
        [at] => format!("start at line {at}"),
        many => format!("match at {} places in the file, none at line {named}", many.len()),
    };
    format!(
        "hunk {nth} of the kit names old line {named} in its @@ header, but its context and removed lines {where_}: \
         a suggestion anchored at the header would replace the wrong lines, so the gate did not apply it \
         (set the header's -N to the line those lines start at)"
    )
}

/// `path` (a kit's repo-relative path) read inside `checkout`, or `None` when
/// it is not a plain relative path or cannot be read.
fn read_in_checkout(checkout: &Path, path: &str) -> Option<String> {
    let rel = Path::new(path);
    if !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
        return None;
    }
    let bytes = std::fs::read(checkout.join(rel)).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Why no mod in this step is run at all, or `None` when each is gated:
/// no `test_command`, or (#2973) a `test_command` with no place to run.
fn document_skip_reason(test_command: Option<&str>, placement: &Result<GatePlacement, String>) -> Option<String> {
    match (test_command, placement) {
        (None, _) => Some("no test_command configured".to_string()),
        (Some(_), Err(refused)) => Some(refused.clone()),
        (Some(_), Ok(_)) => None,
    }
}

/// Run a gate's `test_command` where `placement` says and read the result:
/// a finished run is a real outcome (pass or fail); a deadline, an
/// interrupt or a command that could not start is a named skip.
fn run_gate_command(placement: &GatePlacement, command: &str, scratch_checkout: &Path) -> (Option<GateOutcome>, Option<String>) {
    let ran = crate::contained_command::run(
        &placement.contained(),
        &gate_run(command, scratch_checkout),
        crate::bounded_command::configured_timeout(),
    );
    gate_result(command, scratch_checkout, ran, placement.kind())
}

/// (#3112) Why the gate never ran test_command, naming the sandbox it was to
/// run in (`kind`, its placement's; `None` on the host); Docker's likely
/// causes only under Docker.
fn not_run_reason(why: &str, kind: Option<darkmux_sandbox::BackendKind>) -> String {
    match kind {
        Some(darkmux_sandbox::BackendKind::Docker) => format!(
            "the gate did not run test_command in {} ({why}): the `gate_image` may be missing, Docker may be down, \
             or the scratch copy was not mounted (a remote Docker daemon)",
            darkmux_sandbox::placed_in(darkmux_sandbox::BackendKind::Docker)
        ),
        Some(other) => format!("the gate did not run test_command in {} ({why})", darkmux_sandbox::placed_in(other)),
        None => format!("the gate did not run test_command ({why})"),
    }
}

/// What one gate run means. (#2973 review) A container that never ran the
/// command (a missing image, a stopped daemon, or the mount check finding
/// the scratch copy unmounted) is a named skip, never a kit that "applied
/// and failed its tests". (#3355 review) Once it started, every exit is
/// the command's own, 125 included.
fn gate_result(
    command: &str,
    scratch_checkout: &Path,
    ran: Result<crate::bounded_command::Bounded, crate::contained_command::NotRun>,
    kind: Option<darkmux_sandbox::BackendKind>,
) -> (Option<GateOutcome>, Option<String>) {
    use crate::bounded_command::Bounded;
    let ran = match ran {
        Ok(ran) => ran,
        Err(why) => return (None, Some(not_run_reason(&why.to_string(), kind))),
    };
    match ran {
        Bounded::Finished { success, code, .. } => (
            Some(GateOutcome { passed: success, command: command.to_string(), exit_code: code, applied: Some(true), reason: None }),
            None,
        ),
        Bounded::TimedOut { seconds } => (None, Some(format!("test_command exceeded {seconds}s"))),
        Bounded::Interrupted => (None, Some("interrupted before test_command finished".to_string())),
        Bounded::SpawnFailed(e) => (None, Some(format!("could not run the gate command in {}: {e}", scratch_checkout.display()))),
    }
}


/// See [`crate::contained_command::SENTINEL`].
#[cfg(test)]
const GATE_SENTINEL: &str = crate::contained_command::SENTINEL;

/// See [`crate::contained_command::PID_LABEL`].
#[cfg(test)]
const GATE_PID_LABEL: &str = crate::contained_command::PID_LABEL;

/// (#2973) Where a gate's `test_command` runs. It executes model-written
/// code (a kit can edit `build.rs`, `package.json` scripts, a Makefile), so
/// it runs in a container unless the operator chose the host explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GatePlacement {
    /// In a sandbox of this backend (the step's one read), on this image
    /// (`host` on the host), the scratch copy its only mount, no network.
    Container(String, darkmux_sandbox::BackendKind),
    /// `sh -c` on this machine, as the darkmux user (`gate_on_host: true`).
    Host,
}

/// (#2973) The placement a gate config chose, or why it is refused. (#3112)
/// `sandbox` is the configured one: only Docker needs `gate_image`; a
/// Seatbelt sandbox runs this machine's toolchain (an image named for it is
/// not used, and [`gate_image_note`] says so).
fn gate_placement(
    image: Option<&str>,
    on_host: bool,
    sandbox: Result<darkmux_sandbox::BackendKind, String>,
) -> Result<GatePlacement, String> {
    match (image, on_host, sandbox) {
        (Some(_), true, _) => Err("set `gate_image` or `gate_on_host`, not both: one decides where the gate runs".to_string()),
        (None, true, _) => Ok(GatePlacement::Host),
        (_, false, Err(why)) => Err(format!("no sandbox can run the gate: {why}")),
        (image, false, Ok(darkmux_sandbox::BackendKind::Docker)) => docker_gate_placement(image),
        (Some(image), false, Ok(kind)) => crate::dispatch_internal::validate_image_ref(image)
            .map(|()| GatePlacement::Container(image.to_string(), kind))
            .map_err(|e| format!("`gate_image`: {e}")),
        (None, false, Ok(kind)) => Ok(GatePlacement::Container("host".to_string(), kind)),
    }
}

/// [`gate_placement`] under the step's read of the sandbox, saying on
/// stderr when it does not use the `gate_image` named ([`gate_image_note`]).
fn configured_gate_placement(
    image: Option<&str>,
    on_host: bool,
    sandbox: Result<darkmux_sandbox::BackendKind, String>,
) -> Result<GatePlacement, String> {
    if let Some(note) = gate_image_note(image.filter(|_| !on_host), sandbox.clone()) {
        eprintln!("{note}");
    }
    gate_placement(image, on_host, sandbox)
}

/// (#3112 review) The note for a `gate_image` the configured sandbox does
/// not use, or `None`.
fn gate_image_note(image: Option<&str>, sandbox: Result<darkmux_sandbox::BackendKind, String>) -> Option<String> {
    let image = image?;
    match sandbox {
        Ok(darkmux_sandbox::BackendKind::Docker) | Err(_) => None,
        Ok(other) => Some(format!(
            "mods.gate: `gate_image` `{image}` is not used: the `{}` sandbox runs this machine's own toolchain; \
             to run the gate in it, `darkmux config set runtime.sandbox docker`",
            darkmux_sandbox::setting_value(other)
        )),
    }
}

/// Under Docker: `gate_image` or `gate_on_host` decides.
fn docker_gate_placement(image: Option<&str>) -> Result<GatePlacement, String> {
    match image {
        // (#3177 review) The dispatch path's own image-ref check: empty, a
        // leading `-`, whitespace or control characters are refused.
        Some(image) => crate::dispatch_internal::validate_image_ref(image)
            .map(|()| GatePlacement::Container(image.to_string(), darkmux_sandbox::BackendKind::Docker))
            .map_err(|e| format!("`gate_image`: {e}")),
        None => Err("test_command runs model-written code, so the gate needs a place to run it, and \
            `runtime.sandbox` is `docker`, which needs an image: set `gate_image` to an image with the project's \
            toolchain (it runs there with no network and only the patched copy mounted), or `gate_on_host: true` \
            to run it on this machine as the darkmux user"
            .to_string()),
    }
}

/// The shape of one gate run: the scratch copy, no other mount, the image's
/// own user.
fn gate_run<'a>(command: &'a str, checkout: &'a Path) -> crate::contained_command::Run<'a> {
    crate::contained_command::Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command, tree: checkout, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-gate", env: &[] }
}

impl GatePlacement {
    fn contained(&self) -> crate::contained_command::Placement {
        match self {
            GatePlacement::Container(image, kind) => crate::contained_command::Placement::Container(image.clone(), *kind),
            GatePlacement::Host => crate::contained_command::Placement::Host,
        }
    }

    /// The sandbox the gate runs in; `None` on the host.
    fn kind(&self) -> Option<darkmux_sandbox::BackendKind> {
        match self {
            GatePlacement::Container(_, kind) => Some(*kind),
            GatePlacement::Host => None,
        }
    }
}

/// (#2973) `docker run` arguments for a gate in a container
/// ([`crate::contained_command::container_args`]).
#[cfg(test)]
fn gate_container_args(image: &str, name: &str, checkout: &Path, command: &str) -> Vec<String> {
    crate::contained_command::container_args(image, name, &gate_run(command, checkout))
}

/// Remove a copied `.git` — a FILE for a linked worktree, a directory for
/// a plain clone — so the scratch copy is a plain tree, related to no
/// repository. Absent is fine (a source that is not a checkout at all).
fn strip_git_dir(checkout: &Path) -> std::io::Result<()> {
    let dot_git = checkout.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&dot_git),
        Ok(_) => std::fs::remove_file(&dot_git),
        Err(_) => Ok(()),
    }
}

// (#2310 P4c-2b PR #2357 round-2 review item 2 self-QA) A THREAD-LOCAL
// test-only override for where the scratch dir lands — never a process
// env var (`$TMPDIR`). `cargo test`'s default harness spawns a dedicated
// OS thread per `#[test]` fn, so a thread-local is scoped to exactly the
// calling test with zero risk of leaking into a CONCURRENT, unrelated
// test — which mutating `$TMPDIR` (process-global) does NOT give you:
// the first version of the ambient-git-repo test below did exactly that
// and intermittently broke `workspace_spec::materialize`'s own git tests
// running in parallel, since only `#[serial_test::serial]`-tagged tests
// serialize against EACH OTHER, never against untagged ones.
thread_local! {
    static SCRATCH_BASE_OVERRIDE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Create the scratch dir `gate_one_mod` copies a source checkout into —
/// under the test-only per-thread override when one is set, `$TMPDIR`
/// (`tempfile::TempDir::new()`'s own default) otherwise.
fn new_scratch_dir() -> std::io::Result<tempfile::TempDir> {
    let base = SCRATCH_BASE_OVERRIDE.with(|cell| cell.borrow().clone());
    match base {
        Some(dir) => tempfile::Builder::new().prefix("darkmux-gate-").tempdir_in(dir),
        None => tempfile::TempDir::new(),
    }
}

/// The single directory `tree_root` (the crawl's own `tree_root` — the
/// PARENT of the materialized source, per `FindingRef::tree_root`'s own
/// doc) holds. A single-source workspace spec (the only shape review
/// supports today — `plan_diff_rule` itself refuses more than one source)
/// has exactly one. Zero or more than one is an infra-level refusal, never
/// a guess at which one is "the" source.
fn resolve_single_source_dir(tree_root: &Path) -> Result<PathBuf, String> {
    if !tree_root.is_dir() {
        return Err(format!("workdir {} does not exist", tree_root.display()));
    }
    let entries = std::fs::read_dir(tree_root).map_err(|e| format!("reading {}: {e}", tree_root.display()))?;
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        // (#2869) The entry's OWN type, not its target's: `Path::is_dir`
        // follows a link, so `tree_root/src -> <host dir>` (plantable by a
        // dispatch with a read-write workdir) used to resolve as the source
        // checkout and get copied. A symlinked candidate is refused
        // outright rather than skipped, so the refusal is loud.
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            if entry.path().is_dir() {
                return Err(format!(
                    "{} is a symlink to a directory; refusing to use a symlinked source checkout",
                    entry.path().display()
                ));
            }
            continue;
        }
        if ft.is_dir() {
            dirs.push(entry.path());
        }
    }
    match dirs.len() {
        1 => Ok(dirs.into_iter().next().expect("len checked == 1")),
        0 => Err(format!("no source checkout found under {}", tree_root.display())),
        n => Err(format!(
            "{n} source checkouts found under {} — cannot resolve a single one",
            tree_root.display()
        )),
    }
}

/// A plain recursive file copy (directories, regular files, and in-tree
/// relative symlinks; nothing is ever followed) — deliberately NOT
/// `git worktree add` (the reviewer's own alternative): a plain copy works
/// whether or not the mirror is a real git checkout, and leaves the
/// mirror's own `.git` (if any) untouched rather than sharing object
/// storage with a scratch worktree that gets deleted out from under it.
///
/// (#2361, swarm S5-6b) **Why a serial per-file copy is cheap enough:**
/// it is one `fs::copy` per file (~8k files/s measured) and what it copies
/// is a MATERIALIZED source tree — a worktree checked out by
/// `workspace_spec::materialize`, which holds tracked files only: no
/// `target/`, no `node_modules/`, no build output (the spec's own
/// `DEFAULT_EXCLUDE` names those, and nothing in the run ever builds
/// inside the mirror). A source whose checkout DID hold a build tree would
/// make this the gate's dominant cost, and the fix then is a
/// copy-on-write clone (`clonefile`/`FICLONE`), not more threads.
///
/// (#2869) The source checkout is the mission's workdir, which a dispatch
/// may have mounted read-write, so every entry here could have been placed
/// by a model. The copy is `contained_file::copy_tree_nofollow`: it walks
/// by directory fd (no directory is ever re-opened by path), never follows
/// a symlink, and copies only what `fstat` on the open fd calls a regular
/// file, keeping permission bits (a test script's executable bit is
/// load-bearing for `test_command`). Relative symlinks that stay inside the
/// checkout are recreated, since real repos commit them and `test_command`
/// should see them; links that could resolve outside the checkout
/// (absolute, climbing above it, or with any `..` after a name), FIFOs,
/// sockets and devices are skipped and named in one warning. A copy that
/// fails partway leaves nothing behind: the scratch directory is a
/// `TempDir` that `gate_one_mod` drops on its early return. On macOS the
/// file bytes are a copy-on-write clone, which answers the cost note above.
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<crate::contained_file::TreeCopyReport> {
    let report = crate::contained_file::copy_tree_nofollow(src, dst)?;
    if let Some(w) = skipped_entries_warning(src, &report) {
        eprintln!("{}", darkmux_types::style::warn(&w));
    }
    Ok(report)
}

/// The one warning naming what the scratch copy left out, or `None` when
/// it left nothing out.
fn skipped_entries_warning(src: &Path, report: &crate::contained_file::TreeCopyReport) -> Option<String> {
    if report.skipped.is_empty() {
        return None;
    }
    let listed: Vec<String> = report
        .skipped
        .iter()
        .take(10)
        .map(|(p, why)| format!("{} ({why})", p.display()))
        .collect();
    Some(format!(
        "mods.gate: {} entr{} of {} not copied into the scratch checkout: {}{}",
        report.skipped.len(),
        if report.skipped.len() == 1 { "y" } else { "ies" },
        src.display(),
        listed.join("; "),
        if report.skipped.len() > 10 { "; …" } else { "" }
    ))
}

/// Every non-directory entry under `dir`, by its `/`-joined path relative
/// to `dir`, with a digest of its kind and contents: a file's mode and
/// bytes, a link's target. (#2310 P4c-2b PR #2357 round-2 review item 2)
/// Two snapshots equal means `git apply` changed nothing, whatever its exit
/// code said; (#3758) where they differ is every path it changed.
fn tree_snapshot(dir: &Path) -> std::io::Result<TreeSnapshot> {
    let mut out = TreeSnapshot::new();
    snapshot_into(dir, dir, &mut out)?;
    Ok(out)
}

type TreeSnapshot = BTreeMap<String, blake3::Hash>;

fn snapshot_into(root: &Path, dir: &Path, out: &mut TreeSnapshot) -> std::io::Result<()> {
    std::fs::read_dir(dir)
        .and_then(|mut entries| entries.try_for_each(|entry| entry.and_then(|entry| snapshot_entry(root, &entry, out))))
}

/// One entry of [`snapshot_into`]'s walk: a directory is walked, anything
/// else recorded by its key and digest.
fn snapshot_entry(root: &Path, entry: &std::fs::DirEntry, out: &mut TreeSnapshot) -> std::io::Result<()> {
    entry.file_type().and_then(|file_type| {
        if file_type.is_dir() {
            return snapshot_into(root, &entry.path(), out);
        }
        entry_digest(entry, file_type).map(|digest| {
            out.insert(snapshot_key(root, &entry.path()), digest);
        })
    })
}

/// `path`'s components below `root`, `/`-joined.
fn snapshot_key(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// A non-directory entry's kind and contents, hashed: a link's target, a
/// file's mode and bytes, and for a FIFO or device only its kind (a FIFO
/// would block a read).
fn entry_digest(entry: &std::fs::DirEntry, file_type: std::fs::FileType) -> std::io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    if file_type.is_symlink() {
        hasher.update(b"link\0").update(std::fs::read_link(entry.path())?.to_string_lossy().as_bytes());
    } else if file_type.is_file() {
        hasher.update(b"file\0").update(&file_mode(&entry.metadata()?).to_le_bytes()).update(&std::fs::read(entry.path())?);
    } else {
        hasher.update(b"other\0");
    }
    Ok(hasher.finalize())
}

/// A file's permission bits (just read-only where there are no modes).
fn file_mode(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        u32::from(meta.permissions().readonly())
    }
}

/// (#3758) Why the applied checkout is refused: the paths whose entry
/// differs between `before` and `after` are not exactly the files the kit
/// names (`expected`), so git changed a file the kit does not name (or left
/// one it names untouched). The reason carries counts only.
fn changed_paths_refusal(before: &TreeSnapshot, after: &TreeSnapshot, expected: &ExpectedFiles) -> Option<String> {
    let changed: BTreeSet<&str> =
        before.keys().chain(after.keys()).filter(|p| before.get(*p) != after.get(*p)).map(String::as_str).collect();
    let named: BTreeSet<&str> = expected.iter().map(|(path, _)| path.as_str()).collect();
    (changed != named).then(|| {
        format!(
            "git changed {} path(s) in the checkout, {} of them among the {} file(s) the kit names; the files changed must \
             be exactly the files the kit names, so the gate refused it",
            changed.len(),
            changed.intersection(&named).count(),
            named.len()
        )
    })
}

/// Register `mods.gate` — same opt-in shape
/// `deliver_github_review::register_deliver_kind`/`records_gather::
/// register_records_gather_kind` use.
pub fn register_mods_gate_kind(registry: &StepKindRegistry) -> Result<()> {
    registry.register(Arc::new(ModsGateStepKind)).context("registering mods.gate")
}

#[cfg(test)]
mod tests {
    // ── #2973: the gate's test command runs in a container by default ──

    /// A configured `test_command` runs model-written code, so it never
    /// runs on the host by default: an image puts it in a container, an
    /// explicit `gate_on_host` is the only way onto the host, and neither
    /// (or both) is refused with the fix named.
    #[test]
    fn the_gate_runs_in_a_container_unless_the_host_is_chosen_explicitly() {
        let gate_placement = |image, on_host| gate_placement(image, on_host, Ok(darkmux_sandbox::BackendKind::Docker));
        assert_eq!(gate_placement(Some("rust:1-slim"), false), Ok(GatePlacement::Container("rust:1-slim".into(), darkmux_sandbox::BackendKind::Docker)));
        assert_eq!(gate_placement(None, true), Ok(GatePlacement::Host));
        let neither = gate_placement(None, false).unwrap_err();
        assert!(neither.contains("gate_image") && neither.contains("gate_on_host"), "{neither}");
        assert!(neither.contains("`runtime.sandbox` is `docker`"), "the image is Docker's need: {neither}");
        let both = gate_placement(Some("rust:1-slim"), true).unwrap_err();
        assert!(both.contains("not both"), "{both}");
        assert!(gate_placement(Some("--privileged"), false).unwrap_err().contains("`--privileged`"));
        for bad in ["rust:1 slim", "rust:1\nslim", "rust\u{7}"] {
            assert!(gate_placement(Some(bad), false).unwrap_err().starts_with("`gate_image`:"), "{bad:?}");
        }
    }

    /// (#3112 review) Under Seatbelt the gate needs no image: it runs in the
    /// sandbox on this machine's toolchain. A `gate_image` it cannot use is
    /// named, never silently dropped. A refused sandbox refuses the gate.
    #[test]
    fn under_seatbelt_the_gate_needs_no_image_and_names_one_it_cannot_use() {
        use darkmux_sandbox::BackendKind;
        assert_eq!(gate_placement(None, false, Ok(BackendKind::Seatbelt)), Ok(GatePlacement::Container("host".into(), BackendKind::Seatbelt)));
        assert_eq!(gate_placement(Some("rust:1-slim"), false, Ok(BackendKind::Seatbelt)), Ok(GatePlacement::Container("rust:1-slim".into(), BackendKind::Seatbelt)));
        let note = gate_image_note(Some("rust:1-slim"), Ok(BackendKind::Seatbelt)).expect("named");
        assert!(note.contains("`rust:1-slim`") && note.contains("darkmux config set runtime.sandbox docker"), "{note}");
        assert_eq!(gate_image_note(Some("rust:1-slim"), Ok(BackendKind::Docker)), None);
        assert_eq!(gate_image_note(None, Ok(BackendKind::Seatbelt)), None);
        let refused = gate_placement(None, false, Err("`x` is not a valid sandbox".into())).unwrap_err();
        assert!(refused.contains("`x` is not a valid sandbox"), "{refused}");
        assert_eq!(gate_placement(None, true, Err("x".into())), Ok(GatePlacement::Host), "the host needs no sandbox");
    }

    /// The container sees the patched scratch copy and nothing else: no
    /// network, no capabilities, no new privileges, the command last.
    #[test]
    fn the_gate_container_mounts_only_the_scratch_copy_with_no_network() {
        let args = gate_container_args("rust:1-slim", "darkmux-gate-1", Path::new("/tmp/s/checkout"), "cargo test");
        let joined = args.join(" ");
        for want in ["run", "--rm", "--name darkmux-gate-1", "--network none", "--cap-drop=ALL", "--security-opt=no-new-privileges",
            "-v /tmp/s/checkout:/workspace", "-w /workspace"] {
            assert!(joined.contains(want), "missing `{want}` in: {joined}");
        }
        // The scratch copy, and the mount check beside it, read-only.
        assert_eq!(args.iter().filter(|a| *a == "-v").count(), 2, "the copy and the mount check only: {joined}");
        assert!(joined.contains(&format!("-v /tmp/s/{GATE_SENTINEL}-darkmux-gate-1:/darkmux-gate:ro")), "{joined}");
        assert!(joined.contains("--entrypoint sh -- rust:1-slim -c"), "{joined}");
        // (#2973 review) The coder container's own limits, tini as PID 1, and
        // the owner pid as a label so an orphan can be reaped.
        for want in ["--pids-limit=512", "--memory=4g", "--init", &format!("--label darkmux.gate.pid={}", std::process::id())] {
            assert!(joined.contains(want), "missing `{want}` in: {joined}");
        }
        // The script refuses to run the command unless the patched copy is
        // actually mounted (a remote daemon mounts an empty directory).
        let script = args.last().unwrap();
        assert!(script.starts_with(&format!("test -f '/darkmux-gate/{GATE_SENTINEL}' || {{")), "{script}");
        assert!(script.ends_with("\ncargo test"), "{script}");
    }

    /// (#3112) The gate's whole `docker run` argv, pinned before isolation
    /// became a seam: moving it behind the sandbox backend must not change
    /// one byte. One deliberate change since: the mount check's path is one
    /// quoted word (#3846).
    #[test]
    fn the_gate_container_argv_is_byte_for_byte_pinned() {
        let args = gate_container_args("rust:1-slim", "darkmux-gate-1", Path::new("/tmp/s/checkout"), "cargo test");
        let label = format!("darkmux.gate.pid={}", std::process::id());
        let script = "test -f '/darkmux-gate/.darkmux-gate' || { echo 'the tree was not mounted: the Docker daemon cannot see the \
                      host path' >&2; exit 125; }\necho 'darkmux-contained: started'\ncargo test";
        let want = ["run", "--rm", "--init", "--name", "darkmux-gate-1", "--network", "none", "--cap-drop=ALL",
            "--security-opt=no-new-privileges", "--pids-limit=512", "--memory=4g", "--label", &label,
            "-v", "/tmp/s/checkout:/workspace", "-v", "/tmp/s/.darkmux-gate-darkmux-gate-1:/darkmux-gate:ro",
            "-w", "/workspace", "--entrypoint", "sh", "--", "rust:1-slim", "-c", script];
        assert_eq!(args, want.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    }

    /// (#3177 review) The step itself, with a `test_command` and no place
    /// to run it: the summary carries the refusal and every mod records it.
    #[test]
    fn a_step_with_a_test_command_and_no_placement_records_the_refusal_on_every_mod() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let kit = one_line_kit("wrong", "right");
        for key in ["mod-r1", "mod-r2"] {
            mods::materialize(mods_dir.path(), &a_mod_kit(key, "sess-r/1", &kit, Some("unified-diff"))).unwrap();
        }
        let out = ModsGateStepKind
            .run(
                &step(json!({"for_key": "sess-r/1", "test_command": "touch /tmp/darkmux-gate-should-not-run",
                    "workdir": tree_root.to_string_lossy()})),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();
        let summary: serde_json::Value = serde_json::from_str(&out.output).unwrap();
        assert!(summary["skipped_reason"].as_str().unwrap().contains("gate_image"), "{summary}");
        for key in ["mod-r1", "mod-r2"] {
            let rec = mods::load_at(mods_dir.path(), key).unwrap().unwrap();
            assert!(rec.gate.is_none(), "nothing ran: {rec:?}");
            assert!(rec.gate_skipped_reason.as_deref().is_some_and(|r| r.contains("gate_on_host")), "{rec:?}");
        }
    }

    /// (#3177 review) A gate container past the deadline is removed, not
    /// left running behind its killed client. Needs Docker and a local
    /// `darkmux-runtime:latest`, so it is ignored in the default run.
    #[test]
    #[ignore = "needs Docker and a local darkmux-runtime:latest image"]
    #[serial_test::serial] // sets DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS
    fn a_gate_container_past_the_deadline_is_removed() {
        let prev = std::env::var("DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS").ok();
        unsafe { std::env::set_var("DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS", "3") };
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let m = a_mod_kit("mod-slow", "sess-s/1", &one_line_kit("wrong", "right"), Some("unified-diff"));
        let (outcome, reason) = gate_one_mod(&m, "sleep 300", Some(&tree_root.to_string_lossy()),
            &Ok(GatePlacement::Container("darkmux-runtime:latest".into(), darkmux_sandbox::BackendKind::Docker)), Some(darkmux_sandbox::BackendKind::Docker));
        unsafe {
            match prev { Some(v) => std::env::set_var("DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS", v), None => std::env::remove_var("DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS") }
        }
        assert!(outcome.is_none() && reason.as_deref().is_some_and(|r| r.contains("exceeded 3s")), "{outcome:?} {reason:?}");
        let ps = std::process::Command::new("docker")
            .args(["ps", "-a", "--filter", &format!("label={GATE_PID_LABEL}={}", std::process::id()), "-q"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&ps.stdout).trim().is_empty(), "a gate container outlived its deadline");
    }

    /// (#2973 review, PROVEN) A container that never ran the command (a
    /// missing image, a stopped daemon, the copy not mounted) is a named
    /// skip, never "applied, tests failed". (#3355 review) Once the command
    /// ran, its exit 125 is its own: a failed kit.
    #[test]
    fn a_container_that_never_ran_the_command_is_a_skip_not_a_failed_kit() {
        let never = crate::contained_command::NotRun("Unable to find image".into());
        let (outcome, reason) = gate_result("true", Path::new("/w"), Err(never), Some(darkmux_sandbox::BackendKind::Docker));
        assert!(outcome.is_none(), "{outcome:?}");
        assert!(reason.unwrap().contains("Unable to find image"));
        let (own, _) = gate_result("true", Path::new("/w"),
            Ok(crate::bounded_command::Bounded::Finished { success: false, code: Some(125), stdout: Vec::new(), stderr: Vec::new() }), Some(darkmux_sandbox::BackendKind::Docker));
        assert!(own.is_some_and(|o| !o.passed && o.exit_code == Some(125)), "the command's own exit 125 fails the kit");
    }

    /// (#3112 review) A refused `runtime.sandbox` (the step's one read) is
    /// a named skip that says why, never a gate run in Docker by default.
    #[test]
    fn a_refused_sandbox_skips_the_gate_naming_why() {
        // The step's one read refused: no placement, so every mod is skipped
        // with that refusal, and nothing runs in Docker by default.
        let refused = gate_placement(None, false, Err("`runtime.sandbox` is `podman`".into()));
        let reason = document_skip_reason(Some("true"), &refused).unwrap_or_default();
        assert!(reason.contains("podman") && reason.contains("runtime.sandbox"), "{reason}");
        assert!(!reason.contains("Docker may be down"), "{reason}");
    }

    /// (#3112) A gate that never ran names the configured sandbox; Docker's
    /// causes are named only under Docker.
    #[test]
    fn a_gate_that_never_ran_names_the_configured_sandbox() {
        use darkmux_sandbox::BackendKind;
        let docker = not_run_reason("no image", Some(BackendKind::Docker));
        assert!(docker.contains("a Docker container (`runtime.sandbox` is `docker`)"), "{docker}");
        assert!(docker.contains("Docker may be down"), "{docker}");
        let seatbelt = not_run_reason("sandbox-exec: no such file", Some(BackendKind::Seatbelt));
        assert!(seatbelt.contains("the `seatbelt` sandbox (`runtime.sandbox`)"), "{seatbelt}");
        assert!(!seatbelt.contains("Docker") && !seatbelt.contains("gate_image"), "{seatbelt}");
        assert!(seatbelt.contains("sandbox-exec: no such file"), "{seatbelt}");
    }

    /// (#2973 review) An orphan is a gate container whose owner process is
    /// gone; a live owner's container is left alone.
    #[test]
    fn only_gate_containers_whose_owner_is_gone_are_reaped() {
        let listed = vec![("darkmux-gate-1-0".to_string(), Some(111)), ("darkmux-gate-2-0".to_string(), Some(222)), ("x".to_string(), None)];
        let orphans = crate::contained_command::orphaned_containers(&listed, |pid| pid == 222);
        assert_eq!(orphans, vec!["darkmux-gate-1-0".to_string()]);
    }

    /// A unified-diff mod with no kit text, or with no workdir to find its
    /// source in, is an infra skip naming why, and nothing is copied or run.
    #[test]
    fn a_mod_with_no_kit_text_or_no_workdir_is_skipped_naming_why() {
        let mut kitless = a_mod_kit("mod-kitless", "kitless/1", "--- a/x\n+++ b/x\n", Some("unified-diff"));
        kitless.kit = None;
        let (outcome, reason) = gate_one_mod(&kitless, "touch /tmp/should-not-run", Some("/nonexistent"), &Ok(GatePlacement::Host), Some(darkmux_sandbox::BackendKind::Docker));
        assert!(outcome.is_none());
        assert_eq!(reason.as_deref(), Some("no applicable kit"));
        let m = a_mod_kit("mod-nowhere", "nowhere/1", "--- a/x\n+++ b/x\n", Some("unified-diff"));
        let (outcome, reason) = gate_one_mod(&m, "touch /tmp/should-not-run", None, &Ok(GatePlacement::Host), Some(darkmux_sandbox::BackendKind::Docker));
        assert!(outcome.is_none());
        assert_eq!(reason.as_deref(), Some("no workdir configured"));
    }

    /// The kit is written beside the scratch checkout in the checkout's own
    /// coordinates (the source id stripped from container paths) and ends
    /// in a newline, so `git apply` never reads its last line as corrupt.
    #[test]
    fn the_kit_patch_is_mapped_to_the_checkout_and_terminated() {
        let scratch = TempDir::new().unwrap();
        let source = scratch.path().join("src1");
        let kit = "--- a/src1/x.txt\n+++ b/src1/x.txt\n@@ -1 +1 @@\n-old\n+new";
        let path = write_kit_patch(scratch.path(), &source, kit, Some(darkmux_sandbox::BackendKind::Docker)).unwrap();
        assert_eq!(path, scratch.path().join("mod.patch"));
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written, "--- a/x.txt\n+++ b/x.txt\n@@ -1 +1 @@\n-old\n+new\n");
        let missing = write_kit_patch(&scratch.path().join("no-such-dir"), &source, kit, Some(darkmux_sandbox::BackendKind::Docker)).unwrap_err();
        assert!(missing.contains("could not write the mod's kit"), "{missing}");
    }

    /// (#3112 review) A kit proposed in a sandbox on the host names its files
    /// under the tree's host-seen root; the gate maps it to the checkout just
    /// as it maps a `/workspace` one.
    #[test]
    fn a_host_seen_kit_is_mapped_to_the_checkout_like_a_container_one() {
        let source = Path::new("/any/tree/src1");
        let docker = gate_kit_mapped("--- /workspace/src1/x.txt\n+++ /workspace/src1/x.txt\n", source, "/workspace");
        let host = gate_kit_mapped("--- /Users/op/tree/src1/x.txt\n+++ /Users/op/tree/src1/x.txt\n", source, "/Users/op/tree");
        assert_eq!(docker, "--- x.txt\n+++ x.txt\n");
        assert_eq!(host, docker);
    }

    /// (#3112 review) The production wiring, through the step's one read: under
    /// `DARKMUX_SANDBOX=seatbelt` (on a Mac) the gate maps a kit written
    /// under the tree's own path and records that path; under Docker (a test
    /// build's default) it maps `/workspace` and records none.
    #[test]
    #[serial_test::serial]
    fn the_gate_follows_the_selected_sandbox() {
        let tree = tempfile::TempDir::new().unwrap();
        let source = tree.path().join("src1");
        std::fs::create_dir_all(&source).unwrap();
        let scratch = tempfile::TempDir::new().unwrap();
        let docker_kit = "--- /workspace/src1/x.txt\n+++ /workspace/src1/x.txt\n";
        let path = write_kit_patch(scratch.path(), &source, docker_kit, Some(darkmux_sandbox::BackendKind::Docker)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "--- x.txt\n+++ x.txt\n");
        let w = tree.path().display().to_string();
        assert_eq!(gate_tree_seen(Some(&w), Some(darkmux_sandbox::BackendKind::Docker)).as_deref(), Some("/workspace"));
        let src = include_str!("mods_gate.rs");
        assert!(src.contains("let tree_seen = gate_tree_seen(workdir, kind);"));
        let real = tree.path().canonicalize().unwrap().display().to_string();
        let host_kit = format!("--- {real}/src1/x.txt\n+++ {real}/src1/x.txt\n");
        let seatbelt = Some(darkmux_sandbox::BackendKind::Seatbelt);
        let mapped = write_kit_patch(scratch.path(), &source, &host_kit, seatbelt).map(|p| std::fs::read_to_string(p).unwrap());
        assert_eq!(mapped.unwrap(), "--- x.txt\n+++ x.txt\n");
        assert_eq!(gate_tree_seen(Some(&w), seatbelt).as_deref(), Some(real.as_str()));
    }

    /// With a `test_command` but no placement chosen, every mod records the
    /// refusal as its skip reason and nothing is spawned.
    #[test]
    fn a_test_command_with_no_placement_runs_nothing_and_says_why() {
        let m = a_mod_kit("mod-refused", "refused/1", "--- a/x\n+++ b/x\n", Some("unified-diff"));
        let (outcome, reason) = gate_one_mod(&m, "touch /tmp/should-not-run", Some("/nonexistent"), &gate_placement(None, false, Ok(darkmux_sandbox::BackendKind::Docker)), Some(darkmux_sandbox::BackendKind::Docker));
        assert!(outcome.is_none());
        assert!(reason.unwrap().contains("gate_image"), "the skip names the fix");
    }

    use super::*;
    use crate::mods::{ForFinding, ModContext, ModRecord};
    use crate::types::{NodeStatus, Task};
    use serde_json::json;
    use tempfile::TempDir;

    /// Scopes `DARKMUX_MODS_DIR` for one test and restores the prior value
    /// on drop — including on panic/assert failure (unlike a manual
    /// `remove_var` at the end of a test body, which a failed assertion
    /// skips), the same RAII discipline `records_gather::tests::HomeGuard`
    /// uses for `DARKMUX_HOME`.
    struct ModsDirGuard(Option<String>);
    impl ModsDirGuard {
        fn set(p: &std::path::Path) -> Self {
            let prior = std::env::var("DARKMUX_MODS_DIR").ok();
            std::env::set_var("DARKMUX_MODS_DIR", p);
            Self(prior)
        }
    }
    impl Drop for ModsDirGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("DARKMUX_MODS_DIR", v),
                None => std::env::remove_var("DARKMUX_MODS_DIR"),
            }
        }
    }

    fn a_mod(key: &str, for_key: &str) -> ModRecord {
        a_mod_kit(key, for_key, "kit text", None)
    }

    /// (#2310 P4c-2b PR #2357 review) `kit_kind`-parameterized — MUST FIX
    /// A only gates a mod whose kit is DECLARED `"unified-diff"`.
    fn a_mod_kit(key: &str, for_key: &str, kit: &str, kit_kind: Option<&str>) -> ModRecord {
        ModRecord {
            key: key.to_string(),
            ts: "2026-09-05T00:00:01Z".to_string(),
            by: "coder".to_string(),
            r#for: vec![for_key.to_string()],
            kit: Some(kit.to_string()),
            kit_looks_json: false,
            kit_kind: kit_kind.map(str::to_string),
            attachments: Vec::new(),
            context: ModContext {
                findings: vec![ForFinding {
                    key: for_key.to_string(),
                    mission_id: None,
                    context: None,
                    emitted: None,
                    missing: false,
                }],
            },
            warnings: Vec::new(),
            mission_id: None,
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

    /// A `tree_root/<source_id>/answer.txt` fixture — the SAME two-level
    /// shape a real crawl unit's `tree_root` (the PARENT of the source
    /// checkout) has. `content` is the file's baseline (pre-kit) text.
    /// Returns `(tree_root_holder, tree_root_path)`; the caller passes
    /// `tree_root_path` as `config.workdir`, exactly what `review.json`
    /// wires from `{{item.tree_root}}`.
    fn fixture_tree(content: &str) -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let tree_root = tmp.path().join("tree");
        let source_dir = tree_root.join("app");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("answer.txt"), content).unwrap();
        (tmp, tree_root)
    }

    /// A unified diff changing `answer.txt`'s ONE line from `from` to `to`.
    fn one_line_kit(from: &str, to: &str) -> String {
        format!(
            "diff --git a/answer.txt b/answer.txt\n--- a/answer.txt\n+++ b/answer.txt\n@@ -1 +1 @@\n-{from}\n+{to}\n"
        )
    }

    fn step(config: serde_json::Value) -> Step {
        Step {
            id: "gate-step".into(),
            task_id: "create-mod-1".into(),
            kind: MODS_GATE_KIND.into(),
            gate: None,
            status: NodeStatus::Planned,
            config,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    fn task() -> Task {
        Task {
            repo_root: None,
            branch: None,
            id: "create-mod-1".into(),
            phase_id: "p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["create-mod-step".into(), "gate-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
            run_on: crate::types::default_run_on(),
        }
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn no_test_command_configured_records_a_skip_reason_on_every_matching_mod() {
        let tmp = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(tmp.path());
        mods::materialize(tmp.path(), &a_mod("mod-1", "sess-a/1")).unwrap();

        let outcome = ModsGateStepKind
            .run(&step(json!({ "for_key": "sess-a/1" })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let summary: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(summary["mods_seen"], 1);
        assert_eq!(summary["skipped_reason"], "no test_command configured");

        let rec = mods::load_at(tmp.path(), "mod-1").unwrap().unwrap();
        assert!(rec.gate.is_none());
        assert_eq!(rec.gate_skipped_reason.as_deref(), Some("no test_command configured"));
    }

    /// (#2310 P4c-2b PR #2357 review MUST FIX A/B, proven) The reviewer's
    /// live probe, reproduced: a planted FAILING test in `answer.txt`
    /// (`grep -q right answer.txt` fails against baseline `wrong`), a mod
    /// whose kit fixes it. Before the fix, `test_command` ran directly in
    /// `tree_root` (one level above the checkout, MUST FIX B) with no kit
    /// ever applied (MUST FIX A) — so this would have measured the
    /// UNPATCHED baseline (a guaranteed fail, or a "no such file" infra
    /// error) regardless of the kit's content. After the fix: `passed:
    /// true`, `applied: Some(true)`, and the checkout used is a SCRATCH
    /// copy — the fixture's own `answer.txt` (the mirror) is unchanged.
    /// (#2973) The real container path: the patched copy is visible at
    /// `/workspace`, the network is down, and the host's home is not there.
    /// Needs Docker and a local `darkmux-runtime:latest`, so it is ignored in
    /// the default run: `cargo nextest run -p darkmux-crew --run-ignored all
    /// -E 'test(a_container_gate_sees_the_patched_copy_and_nothing_else)'`.
    #[test]
    #[ignore = "needs Docker and a local darkmux-runtime:latest image"]
    fn a_container_gate_sees_the_patched_copy_and_nothing_else() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let kit = one_line_kit("wrong", "right");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-ctr", "sess-c/1", &kit, Some("unified-diff"))).unwrap();
        let home = std::env::var("HOME").unwrap();
        let command = format!(
            "grep -q right answer.txt && ! wget -q -T 3 -O /dev/null http://example.com && [ ! -e '{home}' ] && [ \"$(pwd)\" = /workspace ]"
        );
        ModsGateStepKind
            .run(
                &step(json!({"for_key": "sess-c/1", "gate_image": "darkmux-runtime:latest", "test_command": command,
                    "workdir": tree_root.to_string_lossy()})),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();
        let rec = mods::load_at(mods_dir.path(), "mod-ctr").unwrap().unwrap();
        let gate = rec.gate.as_ref().unwrap_or_else(|| panic!("expected a real gate outcome: {rec:?}"));
        assert!(gate.passed, "patched file visible, no network, no host home, cwd /workspace: {gate:?}");
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_kit_that_fixes_a_planted_failing_test_gates_passed() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let mirror_file = tree_root.join("app/answer.txt");
        let before = std::fs::read_to_string(&mirror_file).unwrap();

        let kit = one_line_kit("wrong", "right");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-fix", "sess-a/1", &kit, Some("unified-diff"))).unwrap();

        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/1",
                    "gate_on_host": true, "test_command": "grep -q right answer.txt",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        let rec = mods::load_at(mods_dir.path(), "mod-fix").unwrap().unwrap();
        let gate = rec.gate.as_ref().unwrap_or_else(|| panic!("expected a real gate outcome: {rec:?}"));
        assert!(gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(true));
        assert!(rec.gate_skipped_reason.is_none());

        // (MUST FIX A) the mirror is provably untouched — the gate ran
        // against a SCRATCH copy, never the source checkout itself.
        assert_eq!(std::fs::read_to_string(&mirror_file).unwrap(), before, "the source mirror must never be modified");
    }

    /// (#2361, swarm S4-4, proven live) A `test_command` that never
    /// returns is BOUNDED. Before the fix this ran `sh -c … .output()`
    /// with no deadline and no registered child: the step never returned,
    /// the mission stayed Active, and a SIGTERM did nothing until the
    /// command did. The bound is data about the RUN, not about the kit —
    /// a named skip, never a fabricated `passed: false`.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR + the timeout env var
    fn a_test_command_past_the_deadline_is_killed_and_skipped_with_the_reason() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let kit = one_line_kit("wrong", "right");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-hang", "sess-a/1", &kit, Some("unified-diff"))).unwrap();

        let k = "DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "2") };
        let started = std::time::Instant::now();
        let outcome = ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/1",
                    "gate_on_host": true, "test_command": "sleep 300",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();
        let elapsed = started.elapsed();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert!(elapsed < std::time::Duration::from_secs(20), "the gate must return at its bound, took {elapsed:?}");
        let summary: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(summary["mods_seen"], 1);

        let rec = mods::load_at(mods_dir.path(), "mod-hang").unwrap().unwrap();
        assert!(rec.gate.is_none(), "a hung command says nothing about the kit: {rec:?}");
        assert_eq!(rec.gate_skipped_reason.as_deref(), Some("test_command exceeded 2s"));
    }

    /// (S5-6a) The scratch copy carries NO `.git`. A materialized source
    /// is a linked worktree, so its `.git` is a FILE pointing at the
    /// shared bare mirror's worktree dir — copied verbatim, the scratch
    /// becomes a live second worktree of that mirror and a `test_command`
    /// doing any git write (`git stash`, `git commit`) mutates the mirror
    /// every other unit is reading. `git apply` needs no repo (this kind
    /// already runs it as a raw patch tool under
    /// `GIT_CEILING_DIRECTORIES`), so removing it costs nothing.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn the_scratch_copy_carries_no_git_and_the_kit_still_applies() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        // The exact shape a linked worktree has: `.git` is a FILE.
        std::fs::write(tree_root.join("app/.git"), "gitdir: /nowhere/.git/worktrees/app\n").unwrap();
        let kit = one_line_kit("wrong", "right");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-nogit", "sess-a/1", &kit, Some("unified-diff"))).unwrap();

        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/1",
                    // Passes only if the kit applied AND `.git` is gone.
                    "gate_on_host": true, "test_command": "grep -q right answer.txt && ! test -e .git",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        let rec = mods::load_at(mods_dir.path(), "mod-nogit").unwrap().unwrap();
        let gate = rec.gate.as_ref().unwrap_or_else(|| panic!("expected a real gate outcome: {rec:?}"));
        assert!(gate.passed, "the kit must apply with no `.git` in the scratch: {gate:?}");
        assert_eq!(gate.applied, Some(true));
        // The source checkout keeps its own `.git` — only the COPY is stripped.
        assert!(tree_root.join("app/.git").exists(), "the source checkout must be left exactly as it was");
    }

    /// (S5-6a, the consequence stated as a test) A `test_command` that
    /// does a git WRITE must not reach the shared mirror. With the
    /// worktree's `.git` copied into the scratch, the scratch IS a live
    /// second worktree of that mirror: a `git commit` inside it moves the
    /// worktree's HEAD in the mirror's own `.git/worktrees/<id>/` and
    /// writes objects into the mirror every other unit in the run is
    /// reading. Asserted against the real thing — a real `git worktree`,
    /// the real HEAD, the real worktree list.
    /// (#2387, live proof 2026-09-05) Three of four kits the coder wrote ended
    /// on the last hunk line with NO trailing newline — a JSON string does
    /// not need one, and a model does not think to add one. `git apply`
    /// reports that as "corrupt patch at line N" (N = the last line), which
    /// the gate recorded as "kit did not apply" — for kits that apply
    /// byte-for-byte once terminated. The gate owns the one place a kit
    /// reaches `git apply`, so it terminates the file there.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_kit_without_a_trailing_newline_still_applies() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let kit = one_line_kit("wrong", "right");
        let unterminated = kit.trim_end_matches('\n').to_string();
        assert!(!unterminated.ends_with('\n'), "the fixture must exercise the unterminated shape");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-nonl", "sess-a/1", &unterminated, Some("unified-diff")))
            .unwrap();

        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/1",
                    "gate_on_host": true, "test_command": "grep -q right answer.txt",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        let rec = mods::load_at(mods_dir.path(), "mod-nonl").unwrap().unwrap();
        let gate = rec.gate.as_ref().unwrap_or_else(|| panic!("expected a real gate outcome: {rec:?}"));
        assert_eq!(gate.applied, Some(true), "an unterminated kit must still apply: {gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// Runs one kit through the gate against the standard fixture and returns
    /// the recorded gate outcome. Shared by the kit-shape tests below (live
    /// proof 2026-09-05): each one is a shape a real coder seat wrote for a
    /// correct change that `git apply` refused verbatim.
    fn gate_kit(key: &str, kit: &str) -> GateOutcome {
        gate_kit_on(key, kit, "wrong\n")
    }

    /// [`gate_kit`] against an `answer.txt` holding `content`.
    fn gate_kit_on(key: &str, kit: &str, content: &str) -> GateOutcome {
        gate_kit_with(key, kit, content, "grep -q right answer.txt").0
    }

    /// [`gate_kit_on`] with its own `test_command`, returning the record too.
    fn gate_kit_with(key: &str, kit: &str, content: &str, command: &str) -> (GateOutcome, ModRecord) {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree(content);
        mods::materialize(mods_dir.path(), &a_mod_kit(key, "sess-a/1", kit, Some("unified-diff"))).unwrap();
        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/1",
                    "gate_on_host": true, "test_command": command,
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();
        let rec = mods::load_at(mods_dir.path(), key).unwrap().unwrap();
        let gate = rec.gate.clone().unwrap_or_else(|| panic!("expected a real gate outcome: {rec:?}"));
        (gate, rec)
    }

    /// (#3758) Gate `kit` against `answer.txt` = `base`, keeping the text the
    /// gate tested, then render the gated record as delivery does, against a
    /// PR that adds `base`. Returns the gate, the tested text (`None` when
    /// the test command never ran) and the inline comments.
    fn gate_then_deliver(key: &str, kit: &str, base: &str) -> (GateOutcome, Option<String>, Vec<crate::step_kinds::deliver_github_review::GithubReviewComment>) {
        use crate::step_kinds::deliver_github_review::{render_github_review, DeliverScope, GatedMod};
        let out = TempDir::new().unwrap();
        let tested = out.path().join("tested.txt");
        let (gate, rec) = gate_kit_with(key, kit, base, &format!("cp answer.txt '{}'", tested.display()));
        let mut pr = format!("--- /dev/null\n+++ b/answer.txt\n@@ -0,0 +1,{} @@\n", base.lines().count());
        base.lines().for_each(|l| pr.push_str(&format!("+{l}\n")));
        let finding = crate::findings::FindingRecord {
            key: "sess-a/1".to_string(),
            execution: "sess-a".to_string(),
            seq: 1,
            ts: "2026-09-04T00:00:00Z".to_string(),
            tool_name: "create_finding".to_string(),
            proposer: crate::findings::Proposer { handle: "reviewer".to_string(), model: "test".to_string(), machine_id: None },
            mission_id: None,
            phase_id: None,
            step_id: None,
            context: Some(crate::ctx(json!({}))),
            emitted: json!({ "file": "answer.txt", "line": 2, "pattern": "t", "evidence": "wrong", "why": "is wrong" }),
            source: None,
            schema_version: crate::findings::FINDING_SCHEMA_VERSION.to_string(),
            extras: Default::default(),
        };
        let gated = GatedMod { record: rec, gate_passed: Some(gate.passed) };
        let scope = DeliverScope { rules_run: vec!["r1".into()], hunks_covered: 1, hunks_total: 1, ..Default::default() };
        let outcome = render_github_review(&[finding], &[gated], &pr, &scope, None, &BTreeMap::new(), &BTreeMap::new());
        let comments = outcome.review.map(|r| r.comments).unwrap_or_default();
        (gate, std::fs::read_to_string(&tested).ok(), comments)
    }

    /// `base` with each one-click suggestion in `comments` committed, the way
    /// GitHub's "Commit suggestion" would.
    fn commit_suggestions(base: &str, comments: &[crate::step_kinds::deliver_github_review::GithubReviewComment]) -> String {
        let mut lines: Vec<String> = base.lines().map(str::to_string).collect();
        for c in comments.iter().rev() {
            let block = c.body.split_once("```suggestion\n").unwrap().1;
            let block = &block[..block.rfind("\n```").unwrap()];
            let start = c.start_line.unwrap_or(c.line) as usize;
            lines.splice(start - 1..c.line as usize, block.lines().map(str::to_string));
        }
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    /// (#3758 re-review, PROVEN) The same three lines at 1-3 and 7-9. git
    /// places a hunk by its `+M`, so `@@ -7,3 +1,3 @@` was applied (and
    /// tested) at 1-3 while delivery suggested 7-9. Refused: its `+M` is not
    /// where its `-N` puts it.
    #[test]
    #[serial_test::serial]
    fn a_kit_whose_new_start_points_at_a_duplicate_block_is_refused_and_never_suggested() {
        let base = "x\nwrong\ny\na\nb\nc\nx\nwrong\ny\n";
        let kit = "--- a/answer.txt\n+++ b/answer.txt\n@@ -7,3 +1,3 @@\n x\n-wrong\n+right\n y\n";
        let (gate, _tested, comments) = gate_then_deliver("mod-dup", kit, base);
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        let reason = gate.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("line 1") && reason.contains("line 7"), "{reason}");
        assert!(comments.iter().all(|c| !c.body.contains("```suggestion")), "never suggested: {comments:?}");
    }

    /// The control: with both starts at 7 the change tested is lines 7-9,
    /// and the suggestion committed onto the base IS the tested text.
    #[test]
    #[serial_test::serial]
    fn a_kit_at_the_second_of_two_duplicate_blocks_is_tested_and_suggested_there() {
        let base = "x\nwrong\ny\na\nb\nc\nx\nwrong\ny\n";
        let kit = "--- a/answer.txt\n+++ b/answer.txt\n@@ -7,3 +7,3 @@\n x\n-wrong\n+right\n y\n";
        let (gate, tested, comments) = gate_then_deliver("mod-dup-ok", kit, base);
        assert!(gate.passed, "{gate:?}");
        assert_eq!(tested.as_deref(), Some("x\nwrong\ny\na\nb\nc\nx\nright\ny\n"));
        assert_eq!(comments.len(), 1, "{comments:?}");
        assert_eq!(commit_suggestions(base, &comments), tested.unwrap());
    }

    /// (#3758 re-review, PROVEN) Under `--recount`, a fence after the hunk
    /// made git fall back to the header's counts (3/3) and apply only
    /// `wrong` -> `right`, while delivery read the body to the fence and
    /// suggested `z` -> `EVIL` too. What is tested must be what is suggested.
    #[test]
    #[serial_test::serial]
    fn a_fenced_kit_s_whole_body_is_what_is_tested_and_what_is_suggested() {
        let base = "a\nb\nc\nx\nwrong\ny\nz\nw\n";
        let kit = "```diff\n--- a/answer.txt\n+++ b/answer.txt\n@@ -4,3 +4,3 @@\n x\n-wrong\n+right\n y\n-z\n+EVIL\n w\n```\n";
        let (gate, tested, comments) = gate_then_deliver("mod-evil", kit, base);
        assert!(gate.passed, "{gate:?}");
        let tested = tested.expect("the test command ran");
        assert_eq!(comments.len(), 1, "{comments:?}");
        assert_eq!(commit_suggestions(base, &comments), tested, "the suggestion is exactly the change the gate tested");
    }


    /// The coder explains the change in prose and puts the diff in a
    /// ```diff fence — the shape 3 of 3 pass-3 kits had. The kit is stored
    /// verbatim (the record is the artifact); the gate applies the DIFF.
    #[test]
    #[serial_test::serial]
    fn a_kit_wrapped_in_prose_and_a_diff_fence_applies() {
        let kit = format!(
            "Replace the wrong answer with the right one.\n\nFile: answer.txt\n\n```diff\n{}```\n\nThat is the whole change.\n",
            one_line_kit("wrong", "right")
        );
        let gate = gate_kit("mod-fenced", &kit);
        assert_eq!(gate.applied, Some(true), "the diff inside the fence must apply: {gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// A create-mod dispatch carries no `context.source`, so the kit reaches
    /// the store in container coordinates (`a/app/answer.txt`, the source id
    /// as a path prefix) with nothing having mapped it. The gate knows the
    /// source checkout it resolved, so it maps at apply time.
    #[test]
    #[serial_test::serial]
    fn a_kit_in_container_coordinates_is_mapped_at_the_gate() {
        let kit = one_line_kit("wrong", "right").replace("a/answer.txt", "a/app/answer.txt").replace("b/answer.txt", "b/app/answer.txt");
        assert!(kit.contains("--- a/app/answer.txt"), "{kit}");
        let gate = gate_kit("mod-container", &kit);
        assert_eq!(gate.applied, Some(true), "the source-prefixed kit must apply: {gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// Models miscount hunk headers (`@@ -1,7 +1,5 @@` over an 8/9-line body);
    /// git calls that "corrupt patch". The body is right and the canonical patch
    /// applies it; a kit whose CONTEXT is wrong still fails honestly.
    #[test]
    #[serial_test::serial]
    fn a_kit_with_miscounted_hunk_headers_still_applies() {
        let kit = one_line_kit("wrong", "right").replace("@@ -1 +1 @@", "@@ -1,3 +1,4 @@");
        let gate = gate_kit("mod-recount", &kit);
        assert_eq!(gate.applied, Some(true), "a miscounted header must not sink a correct body: {gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// (#3758) Six lines; the line the kits below change is line 5.
    const OFFSET_FIXTURE: &str = "a\nb\nc\nx\nwrong\ny\n";

    /// A kit replacing `wrong` (with `x` above and `y` below as context),
    /// its hunk header naming `old_start`.
    fn context_kit_at(old_start: u32) -> String {
        format!("--- a/answer.txt\n+++ b/answer.txt\n@@ -{old_start},3 +{old_start},3 @@\n x\n-wrong\n+right\n y\n")
    }

    /// (#3758, proven by the 2026-12-07 swarm) git applies a hunk wherever
    /// its context matches, so a kit whose header names line 2 for lines that
    /// sit at 4-6 applies ("succeeded at 4 (offset 2 lines)"). Delivery
    /// anchors the one-click suggestion at the HEADER's line, so a pass here
    /// posted a suggestion replacing lines 2-4. The gate refuses it, naming
    /// both lines.
    #[test]
    #[serial_test::serial]
    fn a_kit_whose_hunk_header_is_off_by_a_few_lines_is_refused_naming_where_it_applies() {
        let gate = gate_kit_on("mod-offset", &context_kit_at(2), OFFSET_FIXTURE);
        assert!(!gate.passed, "a hunk away from its header must never gate passed: {gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        let reason = gate.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("line 4") && reason.contains("line 2"), "the reason names both lines: {reason}");
    }

    /// The header-too-late direction (git reports a negative offset).
    #[test]
    #[serial_test::serial]
    fn a_kit_whose_hunk_header_is_too_late_is_refused_too() {
        let gate = gate_kit_on("mod-offset-late", &context_kit_at(6), OFFSET_FIXTURE);
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        let reason = gate.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("line 4") && reason.contains("line 6"), "{reason}");
    }

    /// The reason's three shapes, and the paths the gate will not read.
    #[test]
    fn a_misplaced_hunk_s_reason_names_its_lines_and_unsafe_paths_are_refused() {
        assert!(not_at_header(2, 12, &[10]).starts_with("hunk 2 of the kit names old line 12 in its @@ header, but its context and removed lines start at line 10:"));
        assert_eq!(not_at_header(1, 3, &[]), KIT_DID_NOT_APPLY);
        assert!(not_at_header(1, 3, &[5, 9]).contains("match at 2 places in the file, none at line 3"));
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("answer.txt"), OFFSET_FIXTURE).unwrap();
        assert_eq!(read_in_checkout(dir.path(), "answer.txt").as_deref(), Some(OFFSET_FIXTURE));
        for unsafe_path in ["/etc/hosts", "../answer.txt", "./answer.txt"] {
            assert_eq!(read_in_checkout(dir.path(), unsafe_path), None, "{unsafe_path}");
        }
        let kit = context_kit_at(4).replace("answer.txt", "missing.txt");
        assert!(misplaced_hunk(dir.path(), &kit).is_some_and(|why| why.contains("could not read")));
        // A pure insertion replaces nothing, so nothing is checked.
        let insertion = "--- a/answer.txt\n+++ b/answer.txt\n@@ -40,0 +41,1 @@\n+added\n";
        assert_eq!(misplaced_hunk(dir.path(), insertion), None);
    }

    /// (#3758 review, PROVEN) git positions a hunk by its NEW-side `+N`, so a
    /// kit whose `-N` is wrong and `+N` right applies with no offset at all;
    /// delivery anchors on `-N`. The gate checks `-N` against the file itself.
    #[test]
    #[serial_test::serial]
    fn a_kit_whose_old_start_is_wrong_but_new_start_is_right_is_refused() {
        let kit = "--- a/answer.txt\n+++ b/answer.txt\n@@ -2,3 +4,3 @@\n x\n-wrong\n+right\n y\n";
        let gate = gate_kit_on("mod-old-wrong", kit, OFFSET_FIXTURE);
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        let reason = gate.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("line 2") && reason.contains("line 4"), "{reason}");
    }

    /// (#3758 re-review) git places a hunk by its `+M`, so a `+M` that is not
    /// where the hunk's `-N` puts it is refused, naming both: the change
    /// tested could otherwise land somewhere other than the suggestion.
    #[test]
    #[serial_test::serial]
    fn a_kit_whose_new_start_disagrees_with_its_old_start_is_refused() {
        let kit = "--- a/answer.txt\n+++ b/answer.txt\n@@ -4,3 +2,3 @@\n x\n-wrong\n+right\n y\n";
        let gate = gate_kit_on("mod-new-wrong", kit, OFFSET_FIXTURE);
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        let reason = gate.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("line 2") && reason.contains("line 4"), "{reason}");
    }

    /// Fifteen lines; hunk 1 below grows lines 1-3 by two, hunk 2 changes
    /// old lines 10-12 (new lines 12-14).
    const TWO_HUNK_FIXTURE: &str = "a\nold\nb\nc4\nc5\nc6\nc7\nc8\nc9\np\nwrong\nq\nt13\nt14\nt15\n";

    fn two_hunk_kit(second: &str) -> String {
        format!(
            "--- a/answer.txt\n+++ b/answer.txt\n@@ -1,3 +1,5 @@\n a\n-old\n+new1\n+new2\n+new3\n b\n{second}\n p\n-wrong\n+right\n q\n"
        )
    }

    /// (#3758 review, PROVEN bypass) A second hunk whose `-N` was moved by
    /// the first hunk's growth (`-12,3 +12,3`) applies with no offset, since
    /// git reads `+12`; its old lines really start at 10.
    #[test]
    #[serial_test::serial]
    fn a_later_hunk_whose_old_start_carries_an_earlier_hunk_s_growth_is_refused() {
        let gate = gate_kit_on("mod-two-wrong", &two_hunk_kit("@@ -12,3 +12,3 @@"), TWO_HUNK_FIXTURE);
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        let reason = gate.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("hunk 2") && reason.contains("line 12") && reason.contains("line 10"), "{reason}");
    }

    #[test]
    #[serial_test::serial]
    fn a_later_hunk_with_both_starts_right_passes() {
        let gate = gate_kit_on("mod-two-right", &two_hunk_kit("@@ -10,3 +12,3 @@"), TWO_HUNK_FIXTURE);
        assert_eq!(gate.applied, Some(true), "{gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// (#3758) A pure insertion replaces nothing and is not checked; the kit
    /// still applies and passes.
    #[test]
    #[serial_test::serial]
    fn a_pure_insertion_kit_is_not_refused() {
        let kit = "--- a/answer.txt\n+++ b/answer.txt\n@@ -6,0 +7,1 @@\n+right\n";
        let gate = gate_kit_on("mod-insert", kit, OFFSET_FIXTURE);
        assert_eq!(gate.applied, Some(true), "{gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// (#3758) A kit adding a new file has no old lines and no file to read;
    /// it is not refused.
    #[test]
    #[serial_test::serial]
    fn a_kit_adding_a_new_file_is_not_refused() {
        let kit = "--- /dev/null\n+++ b/fresh.txt\n@@ -0,0 +1,1 @@\n+new\n";
        let gate = gate_kit_on("mod-new-file", kit, "right\n");
        assert_eq!(gate.applied, Some(true), "{gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// (#3758) The canonical patch: counts from the body, a new file's old
    /// side as `/dev/null`, and the refusals for a kit with no readable hunk
    /// or a hunk that starts before the one above it ends.
    #[test]
    fn the_canonical_patch_takes_counts_from_the_body_and_refuses_disorder() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("answer.txt"), TWO_HUNK_FIXTURE).unwrap();
        let kit = "prose\n--- a/answer.txt\n+++ b/answer.txt\n@@ -10,9 +10,1 @@\n p\n-wrong\n+right\n q\n```\n";
        assert_eq!(
            canonical_patch(dir.path(), kit).unwrap(),
            "--- a/answer.txt\n+++ b/answer.txt\n@@ -10,3 +10,3 @@\n p\n-wrong\n+right\n q\n"
        );
        let fresh = "--- /dev/null\n+++ b/fresh.txt\n@@ -0,0 +1,1 @@\n+new\n";
        assert_eq!(canonical_patch(dir.path(), fresh).unwrap(), fresh);
        assert!(canonical_patch(dir.path(), "no diff here").unwrap_err().contains("no hunk of the kit"));
        let disorder = "--- a/answer.txt\n+++ b/answer.txt\n@@ -10,3 +10,3 @@\n p\n-wrong\n+right\n q\n@@ -11,1 +11,1 @@\n-wrong\n+right\n";
        assert!(canonical_patch(dir.path(), disorder).unwrap_err().starts_with("hunk 2 of the kit starts at old line 11, before"));
        assert_eq!((canonical_new_start(5, 0, 2), canonical_new_start(5, 1, 0), canonical_new_start(5, 3, 3)), (6, 4, 5));
    }

    /// (#3758) A pure deletion with no context (git takes one only at the
    /// end of a file): its `+M` is the line before.
    #[test]
    #[serial_test::serial]
    fn a_pure_deletion_kit_at_the_end_of_a_file_applies() {
        let kit = "--- a/answer.txt\n+++ b/answer.txt\n@@ -6,1 +5,0 @@\n-y\n";
        let (gate, _) = gate_kit_with("mod-delete", kit, OFFSET_FIXTURE, "! grep -qx y answer.txt");
        assert_eq!(gate.applied, Some(true), "{gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    /// (#3758, third review) Gate `kit` on `app/<rel>` = `base` for a mod
    /// whose recorded source is `source`, keep the file the gate tested, then
    /// render the record as delivery does against a PR adding `base` at `rel`.
    /// Returns the gate, the tested text and the one-click suggestions.
    fn gate_then_deliver_at(
        rel: &str,
        kit: &str,
        base: &str,
        source: Option<&str>,
    ) -> (GateOutcome, Option<String>, Vec<crate::step_kinds::deliver_github_review::GithubReviewComment>) {
        use crate::step_kinds::deliver_github_review::{render_github_review, DeliverScope, GatedMod};
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let tmp = TempDir::new().unwrap();
        let tree_root = tmp.path().join("tree");
        let file = tree_root.join("app").join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, base).unwrap();
        let out = TempDir::new().unwrap();
        let tested = out.path().join("tested.txt");
        let mut m = a_mod_kit("probe", "sess-a/1", kit, Some("unified-diff"));
        m.source = source.map(str::to_string);
        mods::materialize(mods_dir.path(), &m).unwrap();
        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/1", "gate_on_host": true,
                    "test_command": format!("cp '{rel}' '{}'", tested.display()),
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();
        let rec = mods::load_at(mods_dir.path(), "probe").unwrap().unwrap();
        let gate = rec.gate.clone().unwrap_or_else(|| panic!("no gate: {rec:?}"));
        let mut pr = format!("--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{} @@\n", base.lines().count());
        base.lines().for_each(|l| pr.push_str(&format!("+{l}\n")));
        let finding = crate::findings::FindingRecord {
            key: "sess-a/1".to_string(),
            execution: "sess-a".to_string(),
            seq: 1,
            ts: "2026-09-04T00:00:00Z".to_string(),
            tool_name: "create_finding".to_string(),
            proposer: crate::findings::Proposer { handle: "reviewer".to_string(), model: "test".to_string(), machine_id: None },
            mission_id: None,
            phase_id: None,
            step_id: None,
            context: Some(crate::ctx(json!({}))),
            emitted: json!({ "file": rel, "line": 2, "pattern": "t", "evidence": "wrong", "why": "is wrong" }),
            source: None,
            schema_version: crate::findings::FINDING_SCHEMA_VERSION.to_string(),
            extras: Default::default(),
        };
        let gated = GatedMod { record: rec, gate_passed: Some(gate.passed) };
        let scope = DeliverScope { rules_run: vec!["r1".into()], hunks_covered: 1, hunks_total: 1, ..Default::default() };
        let outcome = render_github_review(&[finding], &[gated], &pr, &scope, None, &BTreeMap::new(), &BTreeMap::new());
        let suggestions = outcome.review.map(|r| r.comments).unwrap_or_default().into_iter().filter(|c| c.body.contains("```suggestion\n")).collect();
        (gate, std::fs::read_to_string(&tested).ok(), suggestions)
    }

    const R3_BASE: &str = "h\na\nb\nx\nwrong\ny\nz\n";
    const R3_B_HUNK: &str = "@@ -4,3 +4,3 @@\n x\n-wrong\n+right\n y\n";
    const R3_A_HUNK: &str = "@@ -1,2 +1,5 @@\n h\n+x\n+wrong\n+y\n a\n";

    /// Refused, naming why, and never suggested.
    fn assert_refused_unsuggested(
        probe: (GateOutcome, Option<String>, Vec<crate::step_kinds::deliver_github_review::GithubReviewComment>),
        why: &str,
    ) {
        let (gate, _tested, suggestions) = probe;
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        assert!(gate.reason.as_deref().unwrap_or_default().contains(why), "{gate:?}");
        assert!(suggestions.is_empty(), "{suggestions:?}");
    }

    /// (#3758 third review, PROVEN) `sub//answer.txt` and `sub/answer.txt`
    /// are one file to git, which chains both sections onto it, while each
    /// was checked alone: the tested file was not the suggestion's result.
    #[test]
    #[serial_test::serial]
    fn a_kit_naming_one_file_two_ways_is_refused() {
        let kit = format!("--- a/sub//answer.txt\n+++ b/sub//answer.txt\n{R3_A_HUNK}--- a/sub/answer.txt\n+++ b/sub/answer.txt\n{R3_B_HUNK}");
        assert_refused_unsuggested(gate_then_deliver_at("sub/answer.txt", &kit, R3_BASE, None), "not a plain relative path");
    }

    /// (#3758 third review, PROVEN on APFS) `answer.txt` then `Answer.txt`:
    /// on a case-insensitive file system git writes the second over the
    /// first, so the tested file never held `right` while it was suggested.
    /// Refused on every file system, in either order.
    #[test]
    #[serial_test::serial]
    fn a_kit_naming_one_file_in_two_cases_is_refused() {
        for kit in [
            format!("--- a/answer.txt\n+++ b/answer.txt\n{R3_B_HUNK}--- a/Answer.txt\n+++ b/Answer.txt\n{R3_A_HUNK}"),
            format!("--- a/Answer.txt\n+++ b/Answer.txt\n{R3_A_HUNK}--- a/answer.txt\n+++ b/answer.txt\n{R3_B_HUNK}"),
        ] {
            assert_refused_unsuggested(gate_then_deliver_at("answer.txt", &kit, R3_BASE, None), "the same file");
        }
    }

    /// (#3758 third review) Delivery maps a kit's paths by the record's own
    /// source; the gate by the checkout it resolved. A record naming another
    /// source would be tested on one file and suggested on another (or none).
    #[test]
    #[serial_test::serial]
    fn a_kit_delivery_would_map_differently_from_the_gate_is_refused() {
        let kit = format!("--- a/app/answer.txt\n+++ b/app/answer.txt\n{R3_B_HUNK}");
        assert_refused_unsuggested(gate_then_deliver_at("answer.txt", &kit, R3_BASE, Some("other")), "delivery would read");
        // The control: the record's source IS the checkout's.
        let (gate, tested, suggestions) = gate_then_deliver_at("answer.txt", &kit, R3_BASE, Some("app"));
        assert!(gate.passed, "{gate:?}");
        assert_eq!(commit_suggestions(R3_BASE, &suggestions), tested.unwrap());
    }

    /// (#3758) The byte-for-byte backstop: two sections naming `café.txt`,
    /// one NFC and one NFD. They differ by case-folding, so the path check
    /// passes them, but a normalization-insensitive file system (APFS) makes
    /// them one file, which git chains: what it writes is not the kit's hunks
    /// applied as delivery reads them, so the gate refuses it. (Elsewhere the
    /// NFD file does not exist and the kit is refused earlier.) Never
    /// suggested either way.
    #[test]
    #[serial_test::serial]
    fn a_kit_whose_names_one_file_system_folds_together_is_refused() {
        let (nfc, nfd) = ("caf\u{e9}.txt", "cafe\u{301}.txt");
        let kit = format!("--- a/{nfc}\n+++ b/{nfc}\n{R3_B_HUNK}--- a/{nfd}\n+++ b/{nfd}\n{R3_A_HUNK}");
        let (gate, _tested, suggestions) = gate_then_deliver_at(nfc, &kit, R3_BASE, None);
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        assert!(suggestions.is_empty(), "{suggestions:?}");
    }

    /// (#3758) The paths a kit may name, and the bytes a file must hold.
    #[test]
    fn kit_paths_are_plain_and_distinct_and_expected_bytes_follow_the_hunks() {
        for bad in ["sub//a.txt", "/a.txt", "a.txt/", "./a.txt", "sub/../a.txt", "sub\\a.txt"] {
            let kit = format!("--- a/{bad}\n+++ b/{bad}\n@@ -1 +1 @@\n-x\n+y\n");
            assert!(kit_paths_refusal(&kit).is_some_and(|why| why.contains("plain relative")), "{bad}");
        }
        let two = "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-x\n+y\n--- a/A.TXT\n+++ b/A.TXT\n@@ -1 +1 @@\n-x\n+y\n";
        assert!(kit_paths_refusal(two).is_some_and(|why| why.contains("the same file")));
        assert_eq!(kit_paths_refusal("--- a/sub/a.txt\n+++ b/sub/a.txt\n@@ -1 +1 @@\n-x\n+y\n"), None);

        let hunks = &crate::diff::parse_diff(&two_hunk_kit("@@ -10,3 +12,3 @@"))[0].1;
        let want = "a\nnew1\nnew2\nnew3\nb\nc4\nc5\nc6\nc7\nc8\nc9\np\nright\nq\nt13\nt14\nt15\n";
        assert_eq!(expected_after(TWO_HUNK_FIXTURE.as_bytes(), hunks).as_deref(), Some(want.as_bytes()));
        let insert = &crate::diff::parse_diff("--- a/x\n+++ b/x\n@@ -2,0 +3,1 @@\n+ins\n")[0].1;
        assert_eq!(expected_after(b"a\nb\nc", insert).as_deref(), Some(&b"a\nb\nins\nc"[..]), "after line 2; the last line keeps its bytes");
        let fresh = &crate::diff::parse_diff("--- /dev/null\n+++ b/x\n@@ -0,0 +1,1 @@\n+new\n")[0].1;
        assert_eq!(expected_after(b"", fresh).as_deref(), Some(&b"new\n"[..]));
        let beyond = &crate::diff::parse_diff("--- a/x\n+++ b/x\n@@ -9,1 +9,1 @@\n-x\n+y\n")[0].1;
        assert_eq!(expected_after(b"a\n", beyond), None);

        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "y\n").unwrap();
        assert_eq!(applied_differs(dir.path(), &vec![("a.txt".to_string(), b"y\n".to_vec())]), None);
        assert!(applied_differs(dir.path(), &vec![("a.txt".to_string(), b"y".to_vec())]).is_some());
        assert!(applied_differs(dir.path(), &vec![("gone.txt".to_string(), Vec::new())]).is_some());
    }

    /// (#3758) The files git changed must be exactly the files the kit names:
    /// a snapshot diff sees an extra file, a deleted one, a mode change and a
    /// new link, and a named file left unchanged.
    #[test]
    fn the_files_git_changed_must_be_exactly_the_files_the_kit_names() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.txt"), "a\n").unwrap();
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        let named = vec![("sub/a.txt".to_string(), b"A\n".to_vec())];
        let before = tree_snapshot(root).unwrap();
        assert_eq!(before.keys().collect::<Vec<_>>(), ["b.txt", "sub/a.txt"]);
        assert!(applied_refusal(root, &before, &before, &named).is_some(), "a named file left unchanged");
        std::fs::write(root.join("sub/a.txt"), "A\n").unwrap();
        let after = tree_snapshot(root).unwrap();
        assert_eq!(applied_refusal(root, &before, &after, &named), None, "exactly the named file");
        let refused_after = |change: &dyn Fn()| {
            change();
            let why = applied_refusal(root, &before, &tree_snapshot(root).unwrap(), &named);
            assert!(why.as_deref().is_some_and(|w| w.contains("exactly the files the kit names")), "{why:?}");
        };
        // git writing a file the kit does not name.
        refused_after(&|| std::fs::write(root.join("extra.txt"), "x").unwrap());
        std::fs::remove_file(root.join("extra.txt")).unwrap();
        refused_after(&|| std::fs::remove_file(root.join("b.txt")).unwrap());
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            refused_after(&|| std::fs::set_permissions(root.join("b.txt"), std::fs::Permissions::from_mode(0o755)).unwrap());
            std::fs::set_permissions(root.join("b.txt"), std::fs::Permissions::from_mode(0o644)).unwrap();
            refused_after(&|| std::os::unix::fs::symlink("b.txt", root.join("link")).unwrap());
        }
    }

    /// [`applied_verdict`]: an apply that changed nothing, one that changed
    /// exactly the named file as its hunks say, and one that also wrote a file
    /// the kit does not name.
    #[test]
    fn an_apply_is_judged_by_what_it_changed() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        let named = vec![("a.txt".to_string(), b"A\n".to_vec())];
        let before = tree_snapshot(root).unwrap();
        assert_eq!(
            applied_verdict(root, &before, &before, &named),
            KitApplied::No("apply reported success but changed nothing".to_string())
        );
        std::fs::write(root.join("a.txt"), "A\n").unwrap();
        assert_eq!(applied_verdict(root, &before, &tree_snapshot(root).unwrap(), &named), KitApplied::Yes);
        std::fs::write(root.join("extra.txt"), "x").unwrap();
        assert!(matches!(applied_verdict(root, &before, &tree_snapshot(root).unwrap(), &named), KitApplied::No(_)));
    }

    /// [`apply_checked`]: when the real `git apply` fails after `--check`
    /// passed (simulated by a patch that does not apply), the kit did not
    /// apply, and nothing in the checkout changed.
    #[test]
    fn a_real_apply_that_fails_is_a_kit_that_did_not_apply() {
        let scratch = TempDir::new().unwrap();
        let checkout = scratch.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("a.txt"), "a\n").unwrap();
        let patch = scratch.path().join("mod.patch");
        std::fs::write(&patch, "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-not here\n+b\n").unwrap();
        let named = vec![("a.txt".to_string(), b"b\n".to_vec())];
        let ceiling = scratch.path().to_string_lossy().to_string();
        assert_eq!(apply_checked(&checkout, &patch, &ceiling, &named), Ok(KitApplied::No(KIT_DID_NOT_APPLY.to_string())));
        assert_eq!(std::fs::read_to_string(checkout.join("a.txt")).unwrap(), "a\n");
        std::fs::write(&patch, "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-a\n+b\n").unwrap();
        assert_eq!(apply_checked(&checkout, &patch, &ceiling, &named), Ok(KitApplied::Yes), "the control applies");
    }

    /// The control: the same kit with its header on the right line passes.
    #[test]
    #[serial_test::serial]
    fn a_kit_whose_hunk_header_names_its_lines_still_passes() {
        let gate = gate_kit_on("mod-exact", &context_kit_at(4), OFFSET_FIXTURE);
        assert_eq!(gate.applied, Some(true), "{gate:?}");
        assert!(gate.passed, "{gate:?}");
    }

    #[test]
    #[serial_test::serial]
    fn a_kit_whose_context_does_not_match_still_fails_honestly() {
        let kit = one_line_kit("something-else", "right");
        let gate = gate_kit("mod-badctx", &kit);
        assert_eq!(gate.applied, Some(false), "{gate:?}");
        assert_eq!(gate.reason.as_deref(), Some("kit did not apply"));
    }

    /// The gate resolved the source checkout to apply the kit; a mod that
    /// arrived with no `source` (every create-mod dispatch) gets that id
    /// recorded, so the deliverer can map the kit the same way the gate did.
    #[test]
    #[serial_test::serial]
    fn the_gate_records_the_source_id_it_resolved_on_a_sourceless_mod() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let kit = one_line_kit("wrong", "right").replace("a/answer.txt", "a/app/answer.txt").replace("b/answer.txt", "b/app/answer.txt");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-src", "sess-a/1", &kit, Some("unified-diff"))).unwrap();
        ModsGateStepKind
            .run(
                &step(json!({ "for_key": "sess-a/1", "gate_on_host": true, "test_command": "true", "workdir": tree_root.to_string_lossy() })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();
        let rec = mods::load_at(mods_dir.path(), "mod-src").unwrap().unwrap();
        assert_eq!(rec.source.as_deref(), Some("app"), "the resolved source id must be recorded: {rec:?}");
        assert_eq!(rec.gate.as_ref().map(|g| g.applied), Some(Some(true)));
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_gate_command_doing_git_writes_cannot_reach_the_shared_mirror() {
        fn git(cwd: &Path, args: &[&str]) -> std::process::Output {
            std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .output()
                .expect("git must be available")
        }
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let home = TempDir::new().unwrap();
        // A real repo, and a real linked worktree at <tree_root>/app —
        // exactly the shape `workspace_spec::materialize` produces.
        let repo = home.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("answer.txt"), "wrong\n").unwrap();
        git(&repo, &["add", "answer.txt"]);
        git(&repo, &["-c", "user.email=t@e", "-c", "user.name=t", "commit", "-q", "-m", "seed"]);
        let tree_root = home.path().join("tree");
        std::fs::create_dir_all(&tree_root).unwrap();
        let checkout = tree_root.join("app");
        git(&repo, &["worktree", "add", "-q", "--detach", &checkout.to_string_lossy()]);
        assert!(checkout.join(".git").is_file(), "a linked worktree's `.git` is a FILE");

        let head_before = git(&checkout, &["rev-parse", "HEAD"]).stdout;
        let worktrees_before = git(&repo, &["worktree", "list"]).stdout;
        let log_before = git(&repo, &["log", "--oneline", "--all"]).stdout;

        let kit = one_line_kit("wrong", "right");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-git", "sess-a/1", &kit, Some("unified-diff"))).unwrap();
        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/1",
                    // The hostile shape: a kit's test target that commits.
                    "gate_on_host": true, "test_command": "git -c user.email=t@e -c user.name=t commit -q -am pwned; true",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]).stdout, head_before, "the worktree's HEAD moved");
        assert_eq!(git(&repo, &["worktree", "list"]).stdout, worktrees_before, "the mirror's worktree list changed");
        assert_eq!(git(&repo, &["log", "--oneline", "--all"]).stdout, log_before, "a commit reached the mirror");
        assert_eq!(
            std::fs::read_to_string(checkout.join("answer.txt")).unwrap(),
            "wrong\n",
            "the checkout itself must be untouched"
        );
    }

    /// (#2310 P4c-2b PR #2357 review MUST FIX A, proven) The inverse
    /// probe: baseline PASSES, the mod's kit BREAKS it. A wrong mod must
    /// not read as confirmed.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_kit_that_breaks_a_planted_passing_test_gates_failed() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("right\n");
        let kit = one_line_kit("right", "wrong");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-break", "sess-a/2", &kit, Some("unified-diff"))).unwrap();

        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/2",
                    "gate_on_host": true, "test_command": "grep -q right answer.txt",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        let rec = mods::load_at(mods_dir.path(), "mod-break").unwrap().unwrap();
        let gate = rec.gate.as_ref().unwrap();
        assert!(!gate.passed, "{gate:?}");
        assert_eq!(gate.applied, Some(true), "the kit DID apply — it just made the test fail");
        assert!(gate.reason.is_none(), "an ordinary test-exit failure carries no `reason`: {gate:?}");
    }

    /// (#2310 P4c-2b PR #2357 review MUST FIX A, proven) A kit that does
    /// not apply at all — `passed: false`, `applied: false`, `reason:
    /// "kit did not apply"` — a DATA outcome, never a skip and never a
    /// step error.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_non_applying_kit_gates_failed_with_the_reason() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("right\n");
        // Names lines that do not exist in `answer.txt` at all.
        let bogus_kit = one_line_kit("this text is not in the file", "neither is this");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-bogus", "sess-a/3", &bogus_kit, Some("unified-diff")))
            .unwrap();

        let result = ModsGateStepKind.run(
            &step(json!({
                "for_key": "sess-a/3",
                "gate_on_host": true, "test_command": "grep -q right answer.txt",
                "workdir": tree_root.to_string_lossy(),
            })),
            &task(),
            &BTreeMap::new(),
            &crate::step_kinds::StepRunCtx::for_test(),
        );
        assert!(result.is_ok(), "a non-applying kit is DATA, never a step failure: {result:?}");

        let rec = mods::load_at(mods_dir.path(), "mod-bogus").unwrap().unwrap();
        let gate = rec.gate.as_ref().unwrap();
        assert!(!gate.passed);
        assert_eq!(gate.applied, Some(false));
        assert_eq!(gate.reason.as_deref(), Some("kit did not apply"));
        assert!(rec.gate_skipped_reason.is_none(), "a non-applying kit is a GATE outcome, never a skip: {rec:?}");
    }

    /// (#2310 P4c-2b PR #2357 review) A mod whose kit isn't declared a
    /// unified diff has nothing this kind can mechanically apply — a
    /// named skip, never a fabricated pass/fail.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_kit_kind_that_is_not_unified_diff_is_skipped_as_no_applicable_kit() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let (_fixture, tree_root) = fixture_tree("right\n");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-opaque", "sess-a/4", "just apply this by hand", None))
            .unwrap();

        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/4",
                    "gate_on_host": true, "test_command": "grep -q right answer.txt",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        let rec = mods::load_at(mods_dir.path(), "mod-opaque").unwrap().unwrap();
        assert!(rec.gate.is_none());
        assert_eq!(rec.gate_skipped_reason.as_deref(), Some("no applicable kit"));
    }

    /// (#2310 P4c-2b PR #2357 review MUST FIX B, proven) An infra-level
    /// failure — `workdir` naming a directory that does not exist —
    /// records a SKIP, never `passed: false`.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_missing_workdir_is_skipped_never_passed_false() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());
        let kit = one_line_kit("wrong", "right");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-nowd", "sess-a/5", &kit, Some("unified-diff"))).unwrap();

        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/5",
                    "gate_on_host": true, "test_command": "grep -q right answer.txt",
                    "workdir": "/definitely/does/not/exist/anywhere",
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        let rec = mods::load_at(mods_dir.path(), "mod-nowd").unwrap().unwrap();
        assert!(rec.gate.is_none(), "a missing workdir must never fabricate a passed:false outcome: {rec:?}");
        assert!(rec.gate_skipped_reason.as_deref().unwrap().contains("does not exist"), "{rec:?}");
    }

    /// Scopes the thread-local `SCRATCH_BASE_OVERRIDE` (never `$TMPDIR` —
    /// see that thread-local's own doc for why a process env var would
    /// race an UNRELATED, concurrently-running test) so a test can force
    /// `gate_one_mod`'s scratch dir to be created inside a throwaway git
    /// repo. Safe without any `#[serial_test::serial]` at all: each
    /// `#[test]` fn gets its own OS thread from `cargo test`'s default
    /// harness, so this thread-local can never leak into another test.
    struct ScratchBaseGuard;
    impl ScratchBaseGuard {
        fn set(p: &std::path::Path) -> Self {
            SCRATCH_BASE_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(p.to_path_buf()));
            Self
        }
    }
    impl Drop for ScratchBaseGuard {
        fn drop(&mut self) {
            SCRATCH_BASE_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
        }
    }

    /// (#2310 P4c-2b PR #2357 round-2 review item 2, proven live) Manual
    /// repro: the SAME `git apply <patch>` invocation, same cwd, run once
    /// with no env override and once with `GIT_CEILING_DIRECTORIES` set —
    /// both exit 0, but ONLY the ceiling'd run actually changes the file.
    /// Without `GIT_CEILING_DIRECTORIES` (and now the fingerprint
    /// backstop), a scratch checkout nested inside an ambient git repo
    /// (a REAL risk: `tempfile::TempDir::new()` uses `$TMPDIR`, not
    /// guaranteed to sit outside every repo on disk) would report
    /// `applied: true` while the checkout was never actually patched —
    /// the exact false-positive this test forces by pointing the scratch
    /// dir's base at a throwaway `git init`'d directory.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_scratch_dir_inside_an_ambient_git_repo_still_gates_on_a_real_change() {
        let mods_dir = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(mods_dir.path());

        let ambient_repo = TempDir::new().unwrap();
        let init = std::process::Command::new("git").current_dir(ambient_repo.path()).args(["init", "-q"]).output();
        if init.as_ref().map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("skipping: `git init` unavailable in this environment");
            return;
        }
        // Force `gate_one_mod`'s own scratch dir to be created INSIDE the
        // ambient repo for this test only (thread-local — see the guard's
        // own doc for why this is safe against concurrent tests).
        let _scratch_base_guard = ScratchBaseGuard::set(ambient_repo.path());

        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let kit = one_line_kit("wrong", "right");
        mods::materialize(mods_dir.path(), &a_mod_kit("mod-ambient", "sess-a/9", &kit, Some("unified-diff"))).unwrap();

        ModsGateStepKind
            .run(
                &step(json!({
                    "for_key": "sess-a/9",
                    "gate_on_host": true, "test_command": "grep -q right answer.txt",
                    "workdir": tree_root.to_string_lossy(),
                })),
                &task(),
                &BTreeMap::new(),
                &crate::step_kinds::StepRunCtx::for_test(),
            )
            .unwrap();

        let rec = mods::load_at(mods_dir.path(), "mod-ambient").unwrap().unwrap();
        let gate = rec.gate.as_ref().unwrap_or_else(|| panic!("expected a real gate outcome: {rec:?}"));
        assert!(gate.passed, "the checkout must have been genuinely patched and tested: {gate:?}");
        assert_eq!(gate.applied, Some(true));
        assert!(gate.reason.is_none(), "{gate:?}");
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_mod_already_gated_is_left_untouched_on_a_second_pass() {
        let tmp = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(tmp.path());
        mods::materialize(tmp.path(), &a_mod("mod-4", "sess-a/4")).unwrap();
        mods::record_gate(
            tmp.path(),
            "mod-4",
            Some(GateOutcome { passed: true, command: "original".into(), exit_code: Some(0), applied: Some(true), reason: None }),
            None,
        )
        .unwrap();

        let outcome = ModsGateStepKind
            .run(&step(json!({ "for_key": "sess-a/4", "gate_on_host": true, "test_command": "false" })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        let summary: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(summary["mods_gated"], 0, "already gated — the second pass changes nothing");

        let rec = mods::load_at(tmp.path(), "mod-4").unwrap().unwrap();
        assert_eq!(rec.gate.as_ref().unwrap().command, "original", "the original gate result survives untouched");
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn no_matching_mods_is_not_an_error() {
        let tmp = TempDir::new().unwrap();
        let _guard = ModsDirGuard::set(tmp.path());
        let outcome =
            ModsGateStepKind.run(&step(json!({ "for_key": "sess-a/nope" })), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let summary: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(summary["mods_seen"], 0);
        assert_eq!(summary["mods_gated"], 0);
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn a_missing_for_key_is_refused_by_name() {
        let err = ModsGateStepKind.run(&step(json!({})), &task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("for_key"), "{err}");
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_MODS_DIR, a process-global
    fn the_kind_registers_via_its_own_dedicated_function() {
        let registry = StepKindRegistry::new();
        register_mods_gate_kind(&registry).unwrap();
        assert!(registry.ids().iter().any(|id| id == MODS_GATE_KIND));
    }

    // ── (#2869) the scratch copy of a model-writable source checkout ──

    #[test]
    fn copy_dir_recursive_does_not_follow_a_symlink_to_a_host_file() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        let secret = tmp.path().join("host-secret.txt");
        std::fs::write(&secret, "HOST-SECRET-2869").unwrap();
        std::os::unix::fs::symlink(&secret, src.join("sub/leak.txt")).unwrap();
        std::fs::write(src.join("sub/real.txt"), "real").unwrap();
        let dst = tmp.path().join("dst");

        copy_dir_recursive(&src, &dst).unwrap();

        assert_eq!(std::fs::read_to_string(dst.join("sub/real.txt")).unwrap(), "real");
        assert!(
            std::fs::symlink_metadata(dst.join("sub/leak.txt")).is_err(),
            "the symlinked host file was copied into the scratch checkout"
        );
    }

    #[test]
    fn copy_dir_recursive_keeps_the_executable_bit_and_skips_a_fifo() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(src.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let fifo = std::ffi::CString::new(src.join("pipe").to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let dst = tmp.path().join("dst");

        copy_dir_recursive(&src, &dst).unwrap();

        let mode = std::fs::metadata(dst.join("run.sh")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "the executable bit was lost: {mode:o}");
        assert!(!dst.join("pipe").exists());
    }

    // ── (#2869 fix pass) directory-level symlinks and mid-walk swaps ──

    /// A tree root whose single "source checkout" is a symlink to a host
    /// directory. Resolved through the link, the gate would copy the host
    /// directory into its scratch checkout and run `test_command` over it.
    #[test]
    fn resolve_single_source_dir_refuses_a_symlinked_source_dir() {
        let tmp = TempDir::new().unwrap();
        let tree_root = tmp.path().join("tree");
        std::fs::create_dir_all(&tree_root).unwrap();
        let host = tmp.path().join("host-dir");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("secret.txt"), "HOST").unwrap();
        std::os::unix::fs::symlink(&host, tree_root.join("src")).unwrap();

        let err = resolve_single_source_dir(&tree_root)
            .expect_err("a symlinked source checkout must be refused, not resolved through");
        assert!(err.contains("symlink"), "{err}");
    }

    #[test]
    fn copy_dir_recursive_does_not_descend_a_symlinked_subdirectory() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let host = tmp.path().join("host-dir");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("secret.txt"), "HOST").unwrap();
        std::os::unix::fs::symlink(&host, src.join("sub")).unwrap();
        let dst = tmp.path().join("dst");

        copy_dir_recursive(&src, &dst).unwrap();

        assert!(!dst.join("sub/secret.txt").exists(), "the host directory was copied");
        assert!(std::fs::symlink_metadata(dst.join("sub")).is_err(), "an absolute link is skipped");
    }

    /// `sub` is listed as a real directory, then swapped for a link to a
    /// host directory before the walk descends into it.
    #[test]
    fn copy_dir_recursive_refuses_a_subdirectory_swapped_after_listing() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/f.txt"), "REAL").unwrap();
        let host = tmp.path().join("host-dir");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("f.txt"), "HOST").unwrap();
        let dst = tmp.path().join("dst");
        let (src_c, host_c) = (src.clone(), host.clone());
        crate::contained_file::set_after_list_hook(Some(Box::new(move |dir: &Path| {
            if dir == src_c.as_path() {
                std::fs::rename(src_c.join("sub"), src_c.join("sub.moved")).unwrap();
                std::os::unix::fs::symlink(&host_c, src_c.join("sub")).unwrap();
            }
        })));
        let r = copy_dir_recursive(&src, &dst);
        crate::contained_file::set_after_list_hook(None);
        r.unwrap();

        let got = std::fs::read_to_string(dst.join("sub/f.txt")).unwrap_or_default();
        assert_ne!(got, "HOST", "the walk followed a directory swapped in after listing");
    }

    /// `sub` is opened and listed, then (while its files are being copied)
    /// renamed away and replaced with a link to a host directory holding a
    /// file of the same name. A walk that re-opens `src/sub/f.txt` by path
    /// reads the host file; one that holds `sub`'s fd reads the original.
    #[test]
    fn copy_dir_recursive_holds_the_parent_fd_when_it_is_swapped_mid_walk() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/f.txt"), "REAL").unwrap();
        let host = tmp.path().join("host-dir");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("f.txt"), "HOST").unwrap();
        let dst = tmp.path().join("dst");
        let (src_c, host_c) = (src.clone(), host.clone());
        crate::contained_file::set_after_list_hook(Some(Box::new(move |dir: &Path| {
            if dir.ends_with("sub") {
                std::fs::rename(src_c.join("sub"), src_c.join("sub.moved")).unwrap();
                std::os::unix::fs::symlink(&host_c, src_c.join("sub")).unwrap();
            }
        })));
        let r = copy_dir_recursive(&src, &dst);
        crate::contained_file::set_after_list_hook(None);
        r.unwrap();

        let got = std::fs::read_to_string(dst.join("sub/f.txt")).unwrap_or_default();
        assert_ne!(got, "HOST", "a parent was re-opened by path after it was swapped");
        assert_eq!(got, "REAL");
    }

    /// Committed relative links that stay inside the checkout (`node_modules
    /// /.bin/x -> ../x/bin.js`, a docs link) are recreated so `test_command`
    /// sees them; absolute and escaping links are skipped.
    #[test]
    fn copy_dir_recursive_recreates_relative_in_tree_links_and_skips_escaping_ones() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("lib")).unwrap();
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("lib/tool.sh"), "tool").unwrap();
        std::os::unix::fs::symlink("../lib/tool.sh", src.join("bin/tool")).unwrap();
        std::os::unix::fs::symlink("lib", src.join("lib-alias")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", src.join("abs")).unwrap();
        std::os::unix::fs::symlink("../../outside", src.join("bin/escape")).unwrap();
        let dst = tmp.path().join("dst");

        copy_dir_recursive(&src, &dst).unwrap();

        assert_eq!(
            std::fs::read_link(dst.join("bin/tool")).unwrap(),
            Path::new("../lib/tool.sh"),
            "an in-tree relative link must be recreated verbatim"
        );
        assert_eq!(std::fs::read_to_string(dst.join("bin/tool")).unwrap(), "tool");
        assert_eq!(std::fs::read_link(dst.join("lib-alias")).unwrap(), Path::new("lib"));
        assert!(std::fs::symlink_metadata(dst.join("abs")).is_err(), "absolute link recreated");
        assert!(std::fs::symlink_metadata(dst.join("bin/escape")).is_err(), "escaping link recreated");
    }

    #[test]
    fn skipped_entries_warning_names_every_skipped_link() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("ok.txt"), "ok").unwrap();
        let dst = tmp.path().join("dst");
        let clean = copy_dir_recursive(&src, &dst).unwrap();
        assert_eq!(skipped_entries_warning(&src, &clean), None, "nothing skipped, no warning");

        std::os::unix::fs::symlink("/etc/hosts", src.join("abs")).unwrap();
        std::os::unix::fs::symlink("../../outside", src.join("escape")).unwrap();
        let dst2 = tmp.path().join("dst2");
        let report = copy_dir_recursive(&src, &dst2).unwrap();
        let w = skipped_entries_warning(&src, &report).expect("skips must be warned");
        assert!(w.contains("2 entries") && w.contains("abs") && w.contains("escape"), "{w}");
    }

    /// (#2869 review 3) A scratch copy that fails partway (here, a source
    /// nested past the tree-copy depth cap) leaves no partial tree behind:
    /// the gate reports an infra skip and its scratch directory is gone.
    #[test]
    fn a_scratch_copy_that_fails_partway_leaves_nothing_behind() {
        let base = TempDir::new().unwrap();
        let _scratch_base_guard = ScratchBaseGuard::set(base.path());
        let (_fixture, tree_root) = fixture_tree("wrong\n");
        let mut deep = tree_root.join("app");
        for _ in 0..(crate::contained_file::MAX_TREE_DEPTH + 2) {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("f.txt"), "x").unwrap();
        let m = a_mod_kit("mod-deep", "sess-a/1", &one_line_kit("wrong", "right"), Some("unified-diff"));

        let (outcome, reason) = gate_one_mod(&m, "true", Some(&tree_root.to_string_lossy()), &Ok(GatePlacement::Host), Some(darkmux_sandbox::BackendKind::Docker));

        assert!(outcome.is_none(), "{outcome:?}");
        let reason = reason.expect("an infra skip reason");
        assert!(reason.contains("could not copy the source checkout"), "{reason}");
        let left: Vec<_> = std::fs::read_dir(base.path()).unwrap().collect();
        assert!(left.is_empty(), "a partial scratch copy was left behind: {left:?}");
    }
}
