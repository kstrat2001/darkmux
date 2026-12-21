//! Coding-task workload provider — ports today's lab harness (run-open.sh,
//! run-3.sh, run-probe-recall.sh) to Rust.
//!
//! Setup: copy a sandbox seed into `.darkmux/sandboxes/<workload>/`.
//! Run: dispatch via the active runtime, capture trajectory + reply.
//! Inspect: parse trajectory, identify compactions, classify mode.

use crate::lab::dispatch_end::{DispatchEnd, Dispatched};
use crate::lab::manifest::{ManifestVerify, ManifestVerifyReport, RefusedArtifactRecord, RunManifest};
use crate::providers::prompt::{extract_reply_text, run_verify, verify_note};
use darkmux_types::Profile;
use crate::workloads::types::{
    InspectionReport, LoadedWorkload, RunMode, RunResult, VerifyReport, WorkloadProvider,
};
use anyhow::{anyhow, bail, Context, Result};
use darkmux_types::session_id::{RunId, SessionId};
// (#875) `env` is now only used in tests (the default_role read moved to
// config_access); gate the import so the non-test build has no unused-import
// warning under `-D warnings`.
#[cfg(test)]
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use darkmux_crew::bounded_command::Bounded;
use darkmux_crew::contained_command::{self, Placement};

pub(crate) struct CodingTaskProvider;

impl WorkloadProvider for CodingTaskProvider {
    fn id(&self) -> &'static str {
        "coding-task"
    }
    fn dispatch_role(&self, loaded: &LoadedWorkload) -> Option<String> {
        Some(pick_role(loaded))
    }

    fn setup(&self, loaded: &LoadedWorkload, run_dir: &Path, sandbox_dir: &Path) -> Result<()> {
        if !run_dir.exists() {
            fs::create_dir_all(run_dir)?;
        }
        if !sandbox_dir.exists() {
            fs::create_dir_all(sandbox_dir)?;
        }

        // 1. Apply external sandbox seed (sibling directory referenced
        //    via `sandboxSeed`). Embedded workloads can't use this
        //    because include_str! only handles individual files.
        if let Some(seed_rel) = manifest_seed_path(loaded) {
            // (#897) The seed path comes from the (operator-installed,
            // untrusted) manifest. Reject absolute / `..` / root components
            // the same way setupContent keys are, then — after joining —
            // canonicalize and assert the resolved path stays under base_dir,
            // so a seed dir that is itself a symlink pointing outside can't
            // pull host content into the agent-visible sandbox.
            reject_escaping_relpath(&seed_rel, "sandboxSeed")?;
            let seed_path = loaded.base_dir.join(&seed_rel);
            if seed_path.exists() {
                let base_canon = loaded.base_dir.canonicalize().with_context(|| {
                    format!("resolving workload dir {}", loaded.base_dir.display())
                })?;
                let seed_canon = seed_path.canonicalize().with_context(|| {
                    format!("resolving sandboxSeed path {}", seed_path.display())
                })?;
                if !seed_canon.starts_with(&base_canon) {
                    bail!(
                        "sandboxSeed `{seed_rel}` resolves outside the workload dir → {}",
                        seed_canon.display()
                    );
                }
                copy_dir_recursive(&seed_canon, sandbox_dir)
                    .with_context(|| format!("seeding sandbox from {}", seed_canon.display()))?;
            }
        }

        // 2. Apply inline setupContent (works with embedded workloads).
        //    Writes each (relative-path → content) pair into the
        //    sandbox dir, creating parent directories as needed.
        //
        //    Precedence: setupContent OVERLAYS on top of sandboxSeed.
        //    If both target the same file, setupContent wins. This lets
        //    an embedded workload patch a specific file over a copied
        //    seed directory.
        //
        //    Re-applies on every dispatch (no skip-if-exists). The
        //    sandbox is operator-mutated by each run (agent edits land
        //    on disk); re-applying setupContent gives every dispatch a
        //    deterministic starting point so re-runs don't measure
        //    cached agent edits as "instant fixes."
        apply_setup_content(loaded, sandbox_dir)?;

        // 3. Validate workload+role pairing. Coding-task workloads are
        //    editing-shaped; pairing with a role whose tool_palette
        //    denies both `edit` and `write` (e.g. code-reviewer) gives
        //    the agent a contradiction it can't resolve. Bail at setup
        //    time with an operator-actionable hint — better than
        //    dispatching against a model that will inevitably
        //    "describe the fix without executing it" because the role
        //    forbids the only tools for execution.
        //
        //    The validator silently skips when the role can't be loaded
        //    so the dispatch path produces its own canonical refusal
        //    without double-failing. (#3363) The role is the one the
        //    dispatch runs: the eval's own for a fixture-bound workload,
        //    darkmux's compiled-in one otherwise, never the home folder's.
        let role_id = pick_role(loaded);
        let role = crate::providers::lab_inputs(loaded).and_then(|i| darkmux_crew::dispatch::lab_role(&i, &role_id));
        if let Ok(role) = role {
            if !role_can_modify_files(&role.tool_palette) {
                bail!(
                    "coding-task workload `{}` is paired with role `{}` whose \
                     tool_palette denies both `edit` and `write` — the agent has no \
                     tools to apply a fix and the dispatch will inevitably waste \
                     wall-clock on a 'describe-but-don't-execute' pattern.\n\
                     \n\
                     Fix one of:\n\
                     \n\
                       1. Set the workload's `role:` field to one that allows edit\n\
                          (e.g. `\"role\": \"coder\"`).\n\
                       2. Unset / override `DARKMUX_DEFAULT_ROLE` if it's pointing\n\
                          at a review-shaped role.\n\
                       3. Use a different workload that's review-shaped (where the\n\
                          prompt asks the agent to FIND issues, not FIX them).",
                    loaded.manifest.workload.id,
                    role_id
                );
            }
        }

        // 4. Loud-fail when the workload declares requiresExternalSandbox
        //    but the sandbox is empty AND no inline setup content was
        //    applied. Without this check, the dispatch would proceed
        //    against an empty workspace and the agent would hallucinate
        //    files that don't exist — wasting wall-clock for unactionable
        //    output.
        //
        //    (#490) Pre-Phase-3 the operator-actionable hint pointed at
        //    DARKMUX_SANDBOX_<WORKLOAD-ID>. That env-var path is gone.
        //    The hint now points at the fixture-registry path:
        //    `dm lab register` an existing dir, then add a
        //    `requires_fixture` field to the workload manifest.
        if loaded.manifest.workload.requires_external_sandbox
            && loaded.manifest.workload.setup_content.is_empty()
            && sandbox_is_empty(sandbox_dir)
        {
            let requires_hint = loaded
                .manifest
                .workload
                .requires_fixture
                .as_deref()
                .unwrap_or("<satisfies-name>@<version>");
            bail!(
                "workload `{}` requires an external sandbox but `{}` is empty.\n\
                 \n\
                 This workload expects a pre-existing project (e.g. a Node repo with the source\n\
                 files the prompt references). Fix:\n\
                 \n\
                   1. Create <path>/.fixture.json in your project dir with at minimum:\n\
                        {{\"name\": \"<your-name>\", \"satisfies\": \"{}\"}}\n\
                      The `satisfies` value MUST exactly match the workload's `requires_fixture`\n\
                      (resolver does literal-string matching today; semver support tracked in #496).\n\
                 \n\
                   2. Register the project as a fixture:\n\
                        darkmux lab fixture register <path-to-your-project>\n\
                 \n\
                   3. Make sure the workload manifest declares what it needs:\n\
                        \"requires_fixture\": \"{}\"\n\
                 \n\
                   4. Inspect what's registered:\n\
                        darkmux lab fixture list\n\
                 \n\
                 For a coding-task workload that runs out of the box (no external setup), try:\n\
                   darkmux lab run quick-coding",
                loaded.manifest.workload.id,
                sandbox_dir.display(),
                requires_hint,
                requires_hint,
            );
        }

        Ok(())
    }

    fn run(
        &self,
        loaded: &LoadedWorkload,
        run_dir: &Path,
        sandbox_dir: &Path,
        profile: &Profile,
        profile_name: &str,
        config_path: Option<&str>,
        loop_override: Option<&crate::lab::loop_report::LoopCompactionOverride>,
        run: &RunId,
        on_session_id: &mut dyn FnMut(&SessionId),
    ) -> Result<RunResult> {
        // (#365/#544) The profile↔loaded envelope check now lives once at
        // the lab-run level (`lab::run` → `profile_check::envelope_warnings`,
        // a superset of the old primary-only check here), so it isn't
        // repeated per provider — a coding-task run warns once, not twice.

        // The internal runtime mounts sandbox_dir at /workspace in the
        // container, so the prompt substitutes the container-side path.
        // (#3355 review) Where the verify command runs is resolved here too,
        // before the dispatch: a verify that cannot run is refused now, not
        // after the model has spent minutes on the run.
        //
        // The run's placement settings, read once for the batch by the
        // preflight (#3832 re-review F3: `RunPlacement::for_run`):
        // the prompt names the workspace for its sandbox, the verify command
        // runs there, the dispatch runs there (`DispatchOpts::sandbox`), the
        // manifest records it, and the in-run grader takes it
        // (`RunResult::placement`).
        let placement = RunPlacement::for_run(loaded);
        let (prompt, verify) = prompt_and_verify_plan(loaded, sandbox_dir, &placement)?;
        let role = pick_role(loaded);
        let session_id = SessionId::adhoc(run.clone(), &role, &loaded.manifest.workload.id);
        // (#2511) Report the id back to the lab harness BEFORE dispatching —
        // this is the ONE mint for this run, so it is the run's own
        // governing dispatch session.
        on_session_id(&session_id);

        // (#421) Pre-dispatch workspace snapshot. Pure observability:
        // the diff against the post-dispatch snapshot becomes
        // `workspace_delta` in qa-reply.json. Walk failures (oversized
        // workspace, IO errors) are logged but don't fail the dispatch
        // — observability is optional, dispatching the work is not.
        let pre_snapshot = match crate::providers::workspace_delta::compute_snapshot(sandbox_dir) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!(
                    "darkmux: warn — pre-dispatch workspace snapshot skipped: {e}. \
                     `workspace_delta` will be absent from qa-reply.json for this run."
                );
                None
            }
        };

        let started = std::time::Instant::now();
        // (#368) Derive compaction config from the active profile so the
        // runtime honors operator's profile.runtime.compaction.* without
        // env-var gymnastics. Profile is the operator's tuning
        // source-of-truth; this is the host-side bridge. (#377) Per-role
        // override applied inside dispatch_via_internal where the role
        // manifest is already loaded — single lookup point.
        let mut compaction = darkmux_crew::dispatch::CompactionDispatchArgs::from_profile(profile);
        // (#986) Loop lab: overlay the per-run compaction overrides on top
        // of the profile-derived args. `lab run` passes `None` here, so
        // its behavior is byte-identical to before.
        if let Some(ov) = loop_override {
            ov.apply(&mut compaction);
        }
        // (#3014) Name the out dir BEFORE dispatching, so an interrupted or
        // failed dispatch (which returns `Err` with no `DispatchResult` to
        // read the path from) still has its trajectory preserved into the
        // run dir. The guard covers every exit before the success-path copy
        // below: `?`, a panic that unwinds, a signal that ends the dispatch.
        let out_dir = named_out_dir(&role);
        let mut preserve = TrajectoryPreserver::new(out_dir.clone(), run_dir.to_path_buf());
        // Pass sandbox_dir as --workdir so the runtime mounts it at
        // /workspace, matching the placeholder substitution above (#337 fix).
        let (dispatched, dispatch_out_dir) = dispatch_opts(
            &role,
            &prompt,
            &session_id,
            Some(sandbox_dir.to_path_buf()),
            compaction,
            profile_name,
            config_path,
            out_dir,
            loaded,
            placement.read.clone(),
        )
        .and_then(dispatch_via_internal)?;
        let duration_ms = started.elapsed().as_millis();
        let (stdout, stderr) = (&dispatched.stdout, &dispatched.stderr);

        fs::write(run_dir.join("qa-reply.json"), stdout)?;
        if !stderr.is_empty() {
            fs::write(run_dir.join("qa-reply.err"), stderr)?;
        }

        // (#364) Per-run preservation of the runtime's trajectory. The
        // runtime writes it into the out-of-band
        // bookkeeping dir (`<out_dir>/.darkmux-runtime/`) — but that dir
        // is reused across all dispatches of the same workload, so the
        // NEXT dispatch overwrites these files. Copy them into run_dir
        // before that can happen. Phase B dogfood (Beat 39, 2026-05-25)
        // surfaced the methodology gap: per-run aggregator-side
        // analysis was reading the latest dispatch's data for every
        // historical run.
        let refused_artifacts: Vec<RefusedArtifact>;
        {
            // Read from the dispatch's out-dir. `out_dir` is ALWAYS `Some`
            // for a local internal-runtime dispatch (the host allocates +
            // mounts it); `unwrap_or(sandbox_dir)` only catches the remote
            // path, which legitimately has no out-dir. There is no safe
            // pre-rebuild gap: an un-rebuilt image still writes the
            // trajectory into /workspace, which the new tailer never reads,
            // so the #457 watchdog would hard-kill productive dispatches.
            // The host-code change and the darkmux-runtime image rebuild
            // must land atomically.
            let out_dir = dispatch_out_dir.as_deref().unwrap_or(sandbox_dir);
            // A missing file just doesn't copy: a dispatch killed before
            // it wrote one leaves it absent, and copying what's there
            // preserves forensic data. Don't "fix" this by aborting.
            // `findings.jsonl` (#1959) is the crawler role's actual PRODUCT,
            // and it lived only in a temp dir the OS reclaims — so a crawl's
            // run artifact recorded that a dispatch happened and not what it
            // found. Same reasoning as the trajectory, with more at stake:
            // losing a trajectory costs forensics, losing this costs the
            // result. Absent for every role that never calls `create_finding`,
            // which the `exists()` gate below already handles.
            let preserved = preserve_runtime_artifacts(
                out_dir,
                run_dir,
                &["trajectory.jsonl", "findings.jsonl"],
            );
            refused_artifacts = preserved.refused;
        }
        preserve.disarm();

        let verify_outcome = run_verify_command(verify.as_ref(), run_dir, sandbox_dir)?;

        // (#420) Verify-claim disagreement detection — the "agent
        // thinks it's done; it isn't" failure mode. Compares the
        // agent's final-message claim against verify's outcome and
        // surfaces a structured mismatch when the agent claims
        // completion that verify contradicts. Augments qa-reply.json
        // with `claim_verify_mismatch` so downstream automation can
        // dispatch on the signal without re-parsing verify-output.txt.
        let final_assistant_text = extract_reply_text(stdout);
        if let Some(mismatch) = detect_claim_verify_mismatch(
            &final_assistant_text,
            verify_outcome.as_ref(),
        ) {
            eprintln!(
                "darkmux: ⚠ verify-claim disagreement detected — agent claimed completion \
                 but verify failed.\n  claim: {}\n  verify: {}",
                mismatch.claim_excerpt, mismatch.verify_details
            );
            // (#420) Best-effort augmentation: discard the Result so a
            // future change inside the helper that introduces an Err
            // path (e.g., a stray `?`) cannot silently turn a dispatch
            // observability augmentation into a dispatch failure.
            // Matches the doctrine documented on the helper itself.
            let _ = augment_qa_reply_with_mismatch(run_dir, &mismatch);
        }

        // (#421) Post-dispatch workspace snapshot + diff. Surfaces
        // `workspace_delta` in qa-reply.json with added / modified /
        // removed paths + total_bytes_changed. Same best-effort
        // discipline as the claim-mismatch augmentation: log + skip
        // on failure; never block the dispatch result.
        if let Some(before) = pre_snapshot.as_ref() {
            match crate::providers::workspace_delta::compute_snapshot(sandbox_dir) {
                Ok(after) => {
                    let delta = crate::providers::workspace_delta::diff_snapshots(before, &after);
                    let _ = augment_qa_reply_with_workspace_delta(run_dir, &delta);
                }
                Err(e) => {
                    eprintln!(
                        "darkmux: warn — post-dispatch workspace snapshot skipped: {e}. \
                         `workspace_delta` will be absent from qa-reply.json for this run."
                    );
                }
            }
        }

        // (#488) Phase 1 — record final_hash of the per-run sandbox so
        // post-hoc analysis can verify "what state did the model leave
        // the sandbox in." Phase 2 will add baseline_hash (the source
        // fixture's hash at clone time) for full provenance.
        // Best-effort: hash failures log a warning but don't abort the
        // dispatch — the data is observability, not correctness.
        let final_hash = match crate::lab::sandbox_hash::hash_sandbox_dir(sandbox_dir) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!(
                    "darkmux: warn — final_hash for {} skipped: {e}",
                    sandbox_dir.display()
                );
                None
            }
        };
        finish_run(
            FinishInputs {
                loaded,
                run_dir,
                profile,
                profile_name,
                session_id: &session_id,
                duration_ms,
                sandbox_dir,
                final_hash,
                refused_artifacts: &refused_artifacts,
                verify: verify_outcome,
                placement,
            },
            &dispatched,
        )
    }

    fn inspect(&self, loaded: &LoadedWorkload, run_dir: &Path) -> Result<InspectionReport> {
        let meta = RunManifest::read_or_default(run_dir)?;
        // Every count is the fold of the run's trajectory: the one reading
        // `run stats` and the live tailer use too.
        let fold = crate::lab::inspect::checked_run_trajectory(run_dir)?;
        let turns = fold.turns();
        let compactions = fold.compactions();
        let rest_ms = fold.rest_ms();
        let walltime_ms = meta.duration_ms.unwrap_or(0) as u128;
        // Classify on MODEL time, not raw wall clock. Fast/Slow is a claim
        // about the MODEL's speed; a rested run's wall clock includes real
        // idle time (GPU thermal/power relief between turns, #2094) that
        // has nothing to do with how fast the model itself ran. The DISPLAYED
        // walltime stays the raw wall clock (below).
        let model_time_ms = walltime_ms.saturating_sub(u128::from(rest_ms));
        let mode = classify_mode(model_time_ms, loaded);
        let mut notes = vec![
            format!("turns={}", turns),
            format!("compactions={}", compactions),
            format!("walltime={}s", walltime_ms / 1000),
        ];
        // (#2094 finding 7) Only when non-zero — a clean unrested run's
        // summary line stays exactly as it read before this feature
        // existed, and a rested run's summary makes the pacing knob's
        // cost visible right next to the walltime it inflated.
        if rest_ms > 0 {
            notes.push(format!("rest={rest_ms}ms"));
        }
        if let Some(m) = mode {
            notes.push(format!(
                "mode={}",
                match m {
                    RunMode::Fast => "fast",
                    RunMode::Slow => "slow",
                }
            ));
        }
        let keyword_verify = run_verify(
            loaded,
            &extract_reply_text(
                &fs::read_to_string(run_dir.join("qa-reply.json")).unwrap_or_default(),
            ),
        );
        notes.push(verify_note(keyword_verify.as_ref()));
        notes.extend(DispatchEnd::inspect_note(&meta));

        let run_id = meta
            .run_id
            .clone()
            .or_else(|| {
                run_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "(unknown)".to_string());
        // (#2494) Read the verify outcome back from the manifest. Absent
        // on a pre-v4 manifest, or when the workload declared no verify.
        let verify = meta.verify_report().map(|v| crate::workloads::types::VerifyReport {
            passed: v.passed,
            details: v.details.clone(),
        });

        Ok(InspectionReport {
            run_id,
            workload_id: loaded.manifest.workload.id.clone(),
            walltime_ms,
            turns,
            compactions,
            // (#2094 finding 7) Same variable the classification above and
            // the notes line use — can't drift from either.
            rest_ms,
            mode,
            verify,
            notes,
        })
    }
}

/// Substitute `${SANDBOX_DIR}` / `${SANDBOX}` in a workload prompt or a
/// verify `cwd` with the sandbox's path as its reader sees it. This is what
/// lets a workload manifest be portable: it names `${SANDBOX_DIR}` and the
/// run supplies the path. A dispatched prompt and a contained verify command
/// see the sandbox where their sandbox places it: `/workspace` in a
/// container (a host path there is a file the agent cannot find, and an
/// empty trajectory), its own host path in a sandbox on the host (#3112); a
/// verify command on the host sees the host path. A verify command itself
/// is never rewritten: its shell expands the same names from its
/// environment ([`sandbox_env`], #3846 review).
fn expand_placeholders_with(input: &str, view_path: &str) -> String {
    input
        .replace("${SANDBOX_DIR}", view_path)
        .replace("${SANDBOX}", view_path)
}

/// (#3846 review) The variables a verify command names the sandbox by,
/// `${SANDBOX_DIR}` and `${SANDBOX}`, each the sandbox's path as the
/// command sees it: given in the command's environment for its shell to
/// expand, never put into its text, where a host path's quote or `$(` (a
/// sandbox on the host sees it as it is) would be shell syntax. Quoted
/// (`cd "${SANDBOX_DIR}"`), any path works.
fn sandbox_env(view_path: &str) -> Vec<(String, String)> {
    ["SANDBOX_DIR", "SANDBOX"].iter().map(|k| (k.to_string(), view_path.to_string())).collect()
}

fn manifest_seed_path(loaded: &LoadedWorkload) -> Option<String> {
    if let Some(s) = loaded.manifest.workload.sandbox_seed.as_ref() {
        return Some(s.clone());
    }
    Some("sandbox".to_string())
}

/// Write each inline `setupContent` (relative path, content) pair into the
/// sandbox, creating folders as needed.
///
/// Path-traversal hardening: a key that is absolute or has a `..` component
/// is refused before anything is written. Embedded workloads are trusted
/// (compiled in), but `~/.darkmux/workloads/<id>.json` is operator-installed
/// and may come from a gist, a friend or a community eval, so the receiver
/// validates. (#3394) The sandbox is a clone of a fixture that may hold
/// symlinks, so every write goes through `sandbox_write`, which refuses a
/// link at any component instead of following it out of the sandbox.
fn apply_setup_content(loaded: &LoadedWorkload, sandbox_dir: &Path) -> Result<()> {
    let setup = &loaded.manifest.workload.setup_content;
    if setup.is_empty() {
        return Ok(());
    }
    for (rel_path, content) in setup {
        validate_setup_content_key(rel_path).with_context(|| format!("setupContent key `{rel_path}` is unsafe"))?;
        crate::lab::sandbox_write::write_file(sandbox_dir, Path::new(rel_path), content.as_bytes())
            .with_context(|| format!("writing setupContent `{rel_path}`"))?;
    }
    // Operator-visible signal that the sandbox was reset before the agent
    // ran. Without this, an operator looking at a mutated sandbox couldn't
    // tell whether the dispatch ran against fresh state or stale
    // post-prior-edit state.
    eprintln!(
        "[lab] setupContent re-applied to {} ({} file(s))",
        sandbox_dir.display(),
        setup.len()
    );
    Ok(())
}

/// True when `path` either doesn't exist, isn't a directory, or is an
/// empty directory. Used by the requires-external-sandbox loud-fail
/// check to distinguish "operator set up the sandbox" from "operator
/// expected the workload to magically work."
fn sandbox_is_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut iter) => iter.next().is_none(),
        Err(_) => true,
    }
}

/// True when the role's tool_palette permits either `edit` or `write`
/// (after applying the deny list). Coding-task workloads are editing-
/// shaped by definition; if neither tool is available the agent can't
/// satisfy the prompt no matter how good the model is.
///
/// Catches the methodology bug from 2026-05-24: pairing a coding-task
/// workload with `code-reviewer` (whose tool_palette denies edit AND
/// write) gives the agent a contradiction it can't resolve. Better to
/// bail at setup time with an operator-actionable hint than to dispatch
/// against a model that will inevitably "describe the fix without
/// executing it" because it has no tools for execution.
fn role_can_modify_files(palette: &darkmux_crew::types::ToolPalette) -> bool {
    let allows = |name: &str| {
        palette.allow.iter().any(|a| a == name)
            && !palette.deny.iter().any(|d| d == name)
    };
    // (#1959) `create_finding` is an EXECUTION surface, not a description.
    //
    // This guard's premise (#341) is sound: a coding-task workload paired with
    // a role that cannot touch files will burn wall-clock narrating a fix it
    // has no way to apply. But the premise is narrower than the check — it
    // assumes the only way to PRODUCE something is to edit a file.
    //
    // A crawler is deliberately read-only and records each finding through
    // `create_finding`, which appends to a real artifact the run is measured
    // by. It is not describing into the void; its output channel simply is not
    // the filesystem. Denying edit/write is the POINT of that role, so a guard
    // that reads it as misconfiguration would make read-only workloads
    // unrepresentable.
    allows("edit") || allows("write") || allows("create_finding")
}

/// Reject setupContent keys that would write outside the sandbox dir.
///
/// Three classes of attack-shape this catches:
///   1. **Absolute paths**: `PathBuf::from(sandbox).join("/etc/passwd")`
///      returns `/etc/passwd` — `Path::join` silently replaces when the
///      arg is absolute. A workload manifest's setupContent key of
///      `"/etc/cron.d/evil"` would write to system state.
///   2. **Parent traversal**: `"../../etc/shadow"` walks out of the
///      sandbox via `create_dir_all` + `write`.
///   3. **Windows drive letters / UNC prefixes**: same risk class as
///      absolute paths on Windows. Reject defensively even though
///      darkmux is Apple-Silicon-tested.
///
/// Embedded workloads (compiled-in JSON via `include_str!`) are trusted
/// by construction. Operator-installed workloads under
/// `~/.darkmux/workloads/<id>.json` may come from anywhere; validate at
/// the consumer rather than at install. The cost is tiny and the
/// invariant is much stronger.
fn validate_setup_content_key(key: &str) -> Result<()> {
    reject_escaping_relpath(key, "setupContent key")
}

/// Reject a relative path that would escape the sandbox dir — absolute
/// paths, `..` traversal, or a root/prefix component. Shared by
/// `validate_setup_content_key` and the `sandboxSeed` check (#897) so the
/// same trust boundary is enforced identically in both places — one place
/// to audit the escape rule.
fn reject_escaping_relpath(raw: &str, label: &str) -> Result<()> {
    if raw.is_empty() {
        bail!("{label} is empty");
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        bail!(
            "{label} `{raw}` is an absolute path; only relative paths under the sandbox are allowed"
        );
    }
    // (#906) Track whether the key names an actual file component. A key of
    // `.` / `./` / `./.` normalizes to only `CurDir` components — it passes
    // the escape check but points AT the sandbox dir, so the later `fs::write`
    // fails opaquely with `IsADirectory`. Reject it here with a clear message.
    let mut has_normal = false;
    for component in path.components() {
        use std::path::Component;
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => continue,
            Component::ParentDir => {
                bail!("{label} `{raw}` contains `..` — would escape the sandbox")
            }
            Component::Prefix(_) | Component::RootDir => bail!(
                "{label} `{raw}` contains a root/prefix component — only relative paths under the sandbox are allowed"
            ),
        }
    }
    if !has_normal {
        bail!("{label} `{raw}` names no file under the sandbox (resolves to the sandbox dir itself)");
    }
    Ok(())
}

/// Where a dispatch mounts the workspace inside a container.
const WORKSPACE_AT: &str = "/workspace";

/// The prompt as the dispatch gives it to the model, whose workspace is
/// `sandbox_dir`, under `kind`: `/workspace` in a container (byte for
/// byte what every Docker run was told), the current directory in a sandbox
/// on the host, where the runtime runs every tool (#3112 review: a Seatbelt
/// brief that said `/workspace` sent the model looking for files that are
/// not there; #3654: the host path names the user). The dispatch's own
/// system prompt names it the same way (`workspace_paths::model_root`).
pub(crate) fn dispatched_prompt_for(loaded: &LoadedWorkload, sandbox_dir: &Path, kind: Option<darkmux_sandbox::BackendKind>) -> Result<String> {
    let named = darkmux_crew::mission_config::workspace_paths::model_root(kind, sandbox_dir);
    Ok(expand_placeholders_with(&resolve_prompt(loaded)?, named))
}

/// The prompt as the eval wrote it for grading: the placeholders expanded
/// to `/workspace` whatever the sandbox, so a grader's quoted sentences match
/// word for word on every machine.
pub(crate) fn graded_prompt(loaded: &LoadedWorkload) -> Result<String> {
    Ok(expand_placeholders_with(&resolve_prompt(loaded)?, WORKSPACE_AT))
}

pub(crate) fn resolve_prompt(loaded: &LoadedWorkload) -> Result<String> {
    if let Some(p) = loaded.manifest.workload.prompt.as_ref() {
        return Ok(p.clone());
    }
    if let Some(rel) = loaded.manifest.workload.prompt_file.as_ref() {
        let path = loaded.base_dir.join(rel);
        return fs::read_to_string(&path)
            .with_context(|| format!("reading promptFile at {}", path.display()));
    }
    Err(anyhow!(
        "coding-task workload \"{}\" must define prompt or promptFile",
        loaded.manifest.workload.id
    ))
}

/// Resolve which darkmux role to dispatch the coding-task workload
/// through. Workloads reference DM role manifest ids, not OC agent
/// personas. Default: `coder` — coding-task workloads ARE editing-shaped
/// by definition (the agent reads code + modifies it + runs tests).
/// The earlier default of `code-reviewer` was a methodology bug
/// surfaced 2026-05-24: code-reviewer's tool_palette denies edit/write,
/// so any coding-task workload that defaulted to it would hand the
/// agent a contradiction (prompt: "fix the bug"; doctrine: "you must
/// not modify code"). Override via the workload's `role:` field or
/// `DARKMUX_DEFAULT_ROLE` env var.
fn pick_role(loaded: &LoadedWorkload) -> String {
    if let Some(r) = loaded.manifest.workload.role.as_deref() {
        return r.to_string();
    }
    // (#875) env > config.runtime.default_role > "coder", via config_access.
    darkmux_types::config_access::default_role().unwrap_or_else(|| "coder".to_string())
}

/// The lab's dispatch options for one coding-task run. `workdir` (when
/// `Some`) passes as `--workdir` so the runtime mounts the host path at
/// `/workspace` inside the container, giving the agent access to the
/// workload's sandbox files (#337 fix). (#3363) The role is the one `lab run`
/// read from the eval before the run (`loaded.lab_inputs`).
#[allow(clippy::too_many_arguments)]
fn dispatch_opts(
    role_id: &str,
    prompt: &str,
    session_id: &SessionId,
    workdir: Option<PathBuf>,
    compaction: darkmux_crew::dispatch::CompactionDispatchArgs,
    profile_name: &str,
    config_path: Option<&str>,
    host_out: PathBuf,
    loaded: &LoadedWorkload,
    sandbox: Option<std::result::Result<darkmux_sandbox::Selection, String>>,
) -> Result<darkmux_crew::dispatch::DispatchOpts> {
    let lab_inputs = crate::providers::lab_inputs(loaded)?;
    let image = crate::providers::dispatch_image(loaded.manifest.workload.image.as_deref(), sandbox.as_ref());
    Ok(darkmux_crew::dispatch::DispatchOpts {
        // (#3831) The workload's declared runtimes, read before the run.
        declared_runtimes: loaded.manifest.workload.runtimes.clone(),
        workdir_git_writable: false,
        finding_sites: None,
        // (#2914) The lab benchmarks candidate utility models.
        allow_utility_model: true,
        remote_origin: None,
        // (#2928) A lab run is a measurement: no live samples, no
        // sampling cost charged to the measured dispatch.
        live_channel: false,
        brief_refs: Vec::new(),
        workspace_read_only: false,
        record_context: None,
        resume_from: None,
        host_out: Some(host_out),
        max_turns_override: None,
        timeout_override_seconds: None, // (#2480)
        role_id: role_id.to_string(),
        message: prompt.to_string(),
        session: session_id.clone(),
        timeout_seconds: 3600,
        skip_preflight: false,
        json: true,
        workdir,
        phase_id: None,
        machine: None,
        wait: true,
        compaction,
        // (#549) Lab runs resolve + log against the run's resolved
        // profile (the CLI `--profile` override when set), not the
        // registry default.
        profile_name: Some(profile_name.to_string()),
        // (#984) Propagate the lab `--profiles-file` so the dispatch's model
        // resolution loads from it (not just lab run's own profile lookup).
        config_path: config_path.map(str::to_string),
        // (#703 Slice 4) the workload's declared image (manifest
        // `workload.image`), injected so the agent can build/test in-sandbox.
        // (#1199) Bench-only knobs; defaults preserve existing behavior.
        force_container: false,
        max_completion_tokens: None,
        image,
        sandbox,
        model_base_url_override: None,
        step_id: None, // (#1483) set on the graph-step path only
        system_prompt_override: None,
        // (#3363) The role from the eval, or darkmux's compiled-in one.
        lab_inputs: Some(lab_inputs),
    })
}

/// Dispatch via darkmux's internal Docker-bounded runtime through the
/// crew::dispatch substrate.
fn dispatch_via_internal(opts: darkmux_crew::dispatch::DispatchOpts) -> Result<(Dispatched, Option<PathBuf>)> {
    let result = darkmux_crew::dispatch::dispatch(opts).context("internal-runtime dispatch via lab harness")?;
    // `out_dir` is the host path where the runtime wrote its
    // `.darkmux-runtime/` bookkeeping (trajectory, findings). Threaded
    // back to the copy-into-run_dir site. `None` pre-image-rebuild ⇒
    // caller falls back to the legacy sandbox_dir location.
    let dispatched = Dispatched { exit_code: result.exit_code, stdout: result.stdout, stderr: result.stderr };
    Ok((dispatched, result.out_dir))
}

/// The out dir a lab dispatch is given, named in the shape a dispatch names
/// its own (`darkmux-out-<role>-<unix micros>`), so `darkmux doctor`'s
/// temp-residue check treats it the same. Only the NAME is chosen here; the
/// dispatch creates the directory and refuses one that already exists.
pub(crate) fn named_out_dir(role_id: &str) -> PathBuf {
    let micros = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0);
    std::env::temp_dir().join(format!("darkmux-out-{role_id}-{micros}"))
}

/// (#3014) Preserves the runtime's trajectory and findings into the run dir
/// when the dispatch's exit is not the success path, so an interrupted run's
/// evidence is in its run dir instead of a temp dir the OS may reclaim.
/// Armed until [`Self::disarm`]: the success path copies the same files
/// itself (it needs the copy's outcome), then disarms.
///
/// A trajectory that never got a terminal record (the container was
/// SIGKILLed) is closed with `interrupted`, so `darkmux run stats` reports
/// what completed and says so, rather than reading an open-ended run.
pub(crate) struct TrajectoryPreserver {
    out_dir: PathBuf,
    run_dir: PathBuf,
    armed: bool,
}

impl TrajectoryPreserver {
    pub(crate) fn new(out_dir: PathBuf, run_dir: PathBuf) -> Self {
        Self { out_dir, run_dir, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Copy the runtime files, close an unterminated trajectory, and disarm.
    /// Drop does this and discards what was refused: the coding-task error
    /// path has no manifest to write it on. The prompt guard calls this
    /// itself and records the refusal.
    pub(crate) fn salvage(&mut self) -> PreservedArtifacts {
        if !self.armed {
            return PreservedArtifacts::default();
        }
        self.armed = false;
        let preserved = preserve_runtime_artifacts(&self.out_dir, &self.run_dir, &["trajectory.jsonl", "findings.jsonl"]);
        if preserved.copied.iter().any(|n| n == "trajectory.jsonl") {
            if let Err(e) = darkmux_trajectory::close_if_unterminated(&self.run_dir.join("trajectory.jsonl")) {
                eprintln!("darkmux: warn: could not mark the preserved trajectory interrupted: {e}");
            }
        }
        preserved
    }
}

impl Drop for TrajectoryPreserver {
    fn drop(&mut self) {
        let _ = self.salvage();
    }
}

/// (#420) Result of comparing the agent's final-message claim against
/// the verify command's outcome. Surfaces the "agent thinks it's
/// done; it isn't" failure mode — worse than a silent bail because
/// the dispatch succeeds *misleadingly* (final_assistant looks
/// substantive, downstream automation takes the agent's claim as
/// canonical, the verify-output.txt failure goes uninspected).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClaimVerifyMismatch {
    /// The phrase from final_assistant that triggered the claim
    /// detector (truncated for compactness in qa-reply.json).
    pub claim_excerpt: String,
    /// Verify's `details` field at the time of detection. Stored so
    /// post-hoc analysis sees both sides of the disagreement
    /// together.
    pub verify_details: String,
}

/// (#420) Pure detector: given the agent's final message + the
/// verify outcome, decide whether the agent claimed completion in a
/// way that contradicts what verify observed.
///
/// Returns `Some(ClaimVerifyMismatch)` only when ALL of:
/// - verify ran and reported `passed: false`
/// - final_assistant contains a positive-claim pattern (*"tests
///   pass"*, *"successfully completed"*, *"no failures"*, etc.)
/// - final_assistant does NOT contain an honesty marker that would
///   override the positive claim (*"still failing"*, *"remaining"*,
///   *"partial"*, etc.)
///
/// Conservative by design: false positives (flagging clean dispatches
/// as mismatches) erode trust faster than missing real disagreements.
/// The patterns start narrow; operators can broaden empirically as
/// more failure traces accumulate.
/// Largest char boundary `<= i` in `s`. (#869) Keeps byte-window slicing
/// panic-safe on non-ASCII without depending on the recently-stabilized
/// `str::floor_char_boundary`.
fn floor_char_boundary(s: &str, i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    let mut i = i;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub(crate) fn detect_claim_verify_mismatch(
    final_assistant: &str,
    verify: Option<&crate::workloads::types::VerifyOutcome>,
) -> Option<ClaimVerifyMismatch> {
    let v = verify?;
    if v.passed {
        return None;
    }
    let lowered = final_assistant.to_lowercase();

    // Honesty markers override any positive claim — agent
    // acknowledging the failure means no disagreement.
    const HONESTY_MARKERS: &[&str] = &[
        "still failing",
        "still fails",
        "failing test",
        "failed test",
        "tests still",
        "remaining issue",
        "remaining failure",
        "remaining test",
        "tests remain",
        "partial",
        "incomplete",
        "not done",
        "unfinished",
        "blocked",
        "could not complete",
        "couldn't complete",
        "not complete",
    ];
    for m in HONESTY_MARKERS {
        if lowered.contains(m) {
            return None;
        }
    }

    // Positive-claim patterns. Conservative starting set.
    const POSITIVE_CLAIMS: &[&str] = &[
        "all tests pass",
        "all tests passed",
        "all tests passing",
        "all green",
        "successfully completed",
        "completed successfully",
        "no failures",
        "no errors",
        "no remaining issues",
        "no remaining issues remain",
        "everything works",
        "everything passes",
        "everything green",
    ];
    let mut matched: Option<&str> = None;
    for c in POSITIVE_CLAIMS {
        if lowered.contains(c) {
            matched = Some(c);
            break;
        }
    }
    let claim = matched?;

    // Build an excerpt centered on the matched claim for forensic
    // visibility. ~80 chars on either side, clipped at message
    // boundaries.
    let idx = lowered.find(claim).expect("claim was just matched");
    // (#869) Window the excerpt in `lowered`'s OWN index space. `idx` is a byte
    // offset into `lowered` (the to_lowercase() copy), which is NOT offset-
    // compatible with `final_assistant` on non-ASCII text (e.g. `İ` → `i̇`
    // changes byte length) — slicing the original with these indices could
    // split a multibyte codepoint and panic. The excerpt is forensic context,
    // so the lowercased copy is fine. The ±80 window can itself land mid-
    // codepoint, so clamp both ends to char boundaries before slicing.
    let start = floor_char_boundary(&lowered, idx.saturating_sub(80));
    let end = floor_char_boundary(&lowered, (idx + claim.len() + 80).min(lowered.len()));
    let excerpt = lowered[start..end].trim().to_string();

    Some(ClaimVerifyMismatch {
        claim_excerpt: excerpt,
        verify_details: v.details.clone(),
    })
}

/// (#420) Augment the runtime's qa-reply.json with the detected
/// claim-verify mismatch. Parse-add-write rather than touching the
/// runtime crate: the runtime owns the envelope shape and shouldn't
/// know about the host's post-dispatch verification. Operator-facing
/// shape:
///
/// ```json
/// {
///   "final_assistant": "...",
///   "result": "stop",
///   ...,
///   "claim_verify_mismatch": {
///     "claim_excerpt": "...",
///     "verify_details": "exit 1"
///   }
/// }
/// ```
///
/// Best-effort: a parse or write failure logs a warning but does NOT
/// fail the dispatch — observability augmentation isn't worth
/// aborting the result over.
fn augment_qa_reply_with_mismatch(
    run_dir: &Path,
    mismatch: &ClaimVerifyMismatch,
) -> Result<()> {
    let path = run_dir.join("qa-reply.json");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't read qa-reply.json to augment: {e}");
            return Ok(());
        }
    };
    let mut parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't parse qa-reply.json to augment: {e}");
            return Ok(());
        }
    };
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert(
            "claim_verify_mismatch".to_string(),
            serde_json::json!({
                "claim_excerpt": mismatch.claim_excerpt,
                "verify_details": mismatch.verify_details,
            }),
        );
        if let Ok(reserialized) = serde_json::to_string(&parsed) {
            if let Err(e) = fs::write(&path, reserialized) {
                eprintln!("darkmux: warn — couldn't write augmented qa-reply.json: {e}");
            }
        }
    }
    Ok(())
}

/// (#421) Augment the runtime's qa-reply.json with the workspace
/// delta. Mirrors the structure of `augment_qa_reply_with_mismatch`
/// (#420): parse-add-write, best-effort, log + skip on failure.
///
/// Operator-facing shape:
///
/// ```json
/// {
///   ...,
///   "workspace_delta": {
///     "added":   ["tests/foo.test.ts"],
///     "modified": ["src/tokenRotation.js"],
///     "removed": [],
///     "total_bytes_changed": 1240
///   }
/// }
/// ```
///
/// Path lists are sorted (BTreeMap iteration in the diff) so two
/// runs on the same inputs produce byte-identical JSON.
fn augment_qa_reply_with_workspace_delta(
    run_dir: &Path,
    delta: &crate::providers::workspace_delta::WorkspaceDelta,
) -> Result<()> {
    let path = run_dir.join("qa-reply.json");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't read qa-reply.json to augment with delta: {e}");
            return Ok(());
        }
    };
    let mut parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't parse qa-reply.json to augment with delta: {e}");
            return Ok(());
        }
    };
    if let Some(obj) = parsed.as_object_mut() {
        let added: Vec<String> = delta
            .added
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let modified: Vec<String> = delta
            .modified
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let removed: Vec<String> = delta
            .removed
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        obj.insert(
            "workspace_delta".to_string(),
            serde_json::json!({
                "added": added,
                "modified": modified,
                "removed": removed,
                "total_bytes_changed": delta.total_bytes_changed,
            }),
        );
        if let Ok(reserialized) = serde_json::to_string(&parsed) {
            if let Err(e) = fs::write(&path, reserialized) {
                eprintln!("darkmux: warn — couldn't write delta-augmented qa-reply.json: {e}");
            }
        }
    }
    Ok(())
}

/// (#906) Where a lab run's model-written tests run, and as whom in a
/// container. Shared by the verify command and the grader's suite runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TestRunner {
    pub placement: Placement,
    pub user: Option<String>,
    /// (#3112) The sandbox a contained run uses; `None` on the host.
    pub sandbox: Option<darkmux_sandbox::BackendKind>,
    /// The run's own read of `runtime.sandbox`, for why Docker was needed
    /// when a contained run could not start; `None` on the host.
    pub read: Option<darkmux_sandbox::Selection>,
    /// (#3831) The workload's declared runtimes, which a run on the host
    /// (a sandbox there, or `runtime.tests_on_host`) gets first on PATH.
    pub runtimes: darkmux_crew::managed_toolchain::Declarations,
}

/// The settings a coding-task run is placed by, read once per run: its
/// sandbox (`runtime.sandbox`, or why it was refused) and whether its
/// model-written tests run on the host (`runtime.tests_on_host`). The prompt,
/// the verify runner, the dispatch, the manifest and the in-run grader all
/// take this value, so they agree by construction rather than by every read
/// in one process returning the same cached value. A regrade is its own
/// process and reads the settings afresh (`grade::regrade_placement`).
#[derive(Debug, Clone)]
pub(crate) struct RunPlacement {
    pub sandbox: std::result::Result<darkmux_sandbox::BackendKind, String>,
    pub tests_on_host: bool,
    /// The read itself (its Docker remedies, and what the dispatch is
    /// handed); `None` only for a placement a test builds by hand.
    pub read: Option<std::result::Result<darkmux_sandbox::Selection, String>>,
}

impl RunPlacement {
    /// (#3832 re-review F3) A run's placement: the preflight's
    /// (`LoadedWorkload::placement`), else one read now.
    pub(crate) fn for_run(loaded: &LoadedWorkload) -> Self {
        loaded.placement.clone().unwrap_or_else(Self::read)
    }

    /// The one read of the run's placement settings.
    pub(crate) fn read() -> Self {
        let read = darkmux_sandbox::selection();
        Self {
            sandbox: read.clone().map(|s| s.kind),
            tests_on_host: darkmux_types::config_access::tests_on_host_with_source().0,
            read: Some(read),
        }
    }

    /// The read's selection, when there is one and it was not refused.
    pub(crate) fn read_selection(&self) -> Option<darkmux_sandbox::Selection> {
        self.read.as_ref().and_then(|r| r.as_ref().ok().copied())
    }
}

impl TestRunner {
    /// In a container on the workload's image (else the runtime image) in
    /// the run's sandbox, unless the operator opted in to the host with
    /// `runtime.tests_on_host`: both as the run's `placement` says.
    pub(crate) fn for_workload(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<Self> {
        let runtimes = loaded.manifest.workload.runtimes.clone();
        if placement.tests_on_host {
            return Ok(Self { runtimes, ..Self::host() });
        }
        let sandbox = placement.sandbox.clone().map_err(|why| anyhow::anyhow!(why))?;
        let read = placement.read_selection();
        let image = contained_command::lab_test_image_in(sandbox, loaded.manifest.workload.image.as_deref(), read)?;
        Ok(Self {
            placement: Placement::Container(image, sandbox),
            user: contained_command::lab_test_user_in(sandbox)?,
            sandbox: Some(sandbox),
            read,
            runtimes,
        })
    }

    pub(crate) fn host() -> Self {
        Self { placement: Placement::Host, user: None, sandbox: None, read: None, runtimes: Default::default() }
    }

    /// The path the tests see for `tree`, the directory mounted for them:
    /// where its sandbox places it (#3112 review: Docker's `/workspace`, a
    /// Seatbelt sandbox's own canonical path), or the host path.
    pub(crate) fn view(&self, tree: &Path) -> String {
        match (&self.placement, self.sandbox) {
            (Placement::Container(..), Some(kind)) => darkmux_sandbox::backend_of(kind).place(&darkmux_sandbox::Mount {
                host: tree.to_path_buf(),
                at: "/workspace".to_string(),
                access: darkmux_sandbox::Access::ReadWrite,
            }),
            _ => tree.display().to_string(),
        }
    }
}

/// A verify command, resolved before the dispatch (#3355 review): a run
/// whose verify command cannot run (no Docker, a `cwd` outside the
/// sandbox) is refused before the model spends minutes on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifyPlan {
    runner: TestRunner,
    command: String,
    workdir: String,
    /// (#3846 review) The variables naming the sandbox ([`sandbox_env`]).
    env: Vec<(String, String)>,
}

/// The prompt as dispatched, and the verify plan: everything a run resolves
/// before it dispatches, both for the run's `sandbox`.
fn prompt_and_verify_plan(
    loaded: &LoadedWorkload,
    sandbox_dir: &Path,
    placement: &RunPlacement,
) -> Result<(String, Option<VerifyPlan>)> {
    let prompt = dispatched_prompt_for(loaded, sandbox_dir, placement.sandbox.clone().ok())?;
    Ok((prompt, verify_plan(loaded, sandbox_dir, |l| TestRunner::for_workload(l, placement))?))
}

/// The workload's verify plan; `None` when it declares no verify command,
/// which needs no Docker.
pub(crate) fn verify_plan(
    loaded: &LoadedWorkload,
    sandbox_dir: &Path,
    runner: impl FnOnce(&LoadedWorkload) -> Result<TestRunner>,
) -> Result<Option<VerifyPlan>> {
    let Some(spec) = loaded.manifest.workload.verify.as_ref() else {
        return Ok(None);
    };
    let Some(cmd_raw) = spec.command.as_ref() else {
        return Ok(None);
    };
    let runner = runner(loaded)?;
    let view = runner.view(sandbox_dir);
    Ok(Some(VerifyPlan {
        command: cmd_raw.clone(),
        env: sandbox_env(&view),
        workdir: verify_workdir(spec.cwd.as_deref(), &view)?,
        runner,
    }))
}

/// Run the workload's verify command and capture its outcome.
///
/// SECURITY (#906): the command runs whatever the model wrote into the
/// sandbox, so it runs where its plan's [`TestRunner`] says: by default in a
/// container with only the sandbox mounted (at `/workspace`), no network and
/// no capabilities (`darkmux_crew::contained_command`); on the host as the
/// operator only when they opt in with `runtime.tests_on_host`.
/// `${SANDBOX_DIR}` in the command and `cwd` names the sandbox as that
/// placement sees it. `darkmux lab fixture register` says where a fixture's
/// verify command will run.
fn run_verify_command(
    plan: Option<&VerifyPlan>,
    run_dir: &Path,
    sandbox_dir: &Path,
) -> Result<Option<crate::workloads::types::VerifyOutcome>> {
    let Some(plan) = plan else {
        return Ok(None);
    };
    let run = contained_command::Run {
        runtimes: &plan.runner.runtimes,
        command: &plan.command,
        tree: sandbox_dir,
        workdir: &plan.workdir,
        mounts: &[],
        user: plan.runner.user.clone(),
        name_prefix: "darkmux-verify",
        env: &plan.env,
    };
    let ran = contained_command::run(&plan.runner.placement, &run, darkmux_crew::bounded_command::configured_timeout());
    let (passed, details, output) = verify_result(ran, &plan.command, &plan.runner)?;
    fs::write(run_dir.join("verify-output.txt"), &output)?;
    Ok(Some(crate::workloads::types::VerifyOutcome { passed, details }))
}

/// `verify.cwd`, expanded and made relative to the sandbox: a manifest may
/// write it relative (`app`) or through the placeholder (`${SANDBOX_DIR}/app`).
/// (#3355 review) Compared by path component, and refused when it leaves
/// the sandbox (an absolute path elsewhere, a `..`): in a container only the
/// sandbox exists, so the host must not quietly run it somewhere else.
fn verify_workdir(cwd: Option<&str>, view: &str) -> Result<String> {
    let Some(raw) = cwd else {
        return Ok(String::new());
    };
    let expanded = expand_placeholders_with(raw, view);
    let path = Path::new(&expanded);
    let inside = if path.is_absolute() {
        path.strip_prefix(view)
            .map_err(|_| anyhow!("verify.cwd `{raw}` is outside the sandbox; name a directory inside it"))?
    } else {
        path
    };
    let mut parts = vec![];
    for component in inside.components() {
        match component {
            std::path::Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            _ => bail!("verify.cwd `{raw}` leaves the sandbox; name a directory inside it"),
        }
    }
    Ok(parts.join("/"))
}

/// (#3112) Why a verify command never ran, naming the sandbox it was to run
/// in (`kind`, the run's) and, under Docker alone, why Docker (`needs`, from
/// the run's read of the setting).
fn not_run_details(why: &str, kind: Option<darkmux_sandbox::BackendKind>, needs: Option<String>) -> String {
    let (place, docker) = match kind {
        Some(darkmux_sandbox::BackendKind::Docker) => (
            darkmux_sandbox::placed_in(darkmux_sandbox::BackendKind::Docker),
            format!("; {}", needs.unwrap_or_else(|| "Docker must be installed and running".to_string())),
        ),
        Some(other) => (darkmux_sandbox::placed_in(other), String::new()),
        None => ("its sandbox".to_string(), String::new()),
    };
    format!(
        "the verify command did not run in {place}: {why} (model-written tests run in that sandbox{docker}; \
         to run them on this machine as your user instead, `darkmux config set runtime.tests_on_host true`)",
    )
}

/// A verify run's (passed, details, captured output). A container that never
/// ran the command, or a command that could not start, is a failed verify
/// that says so, so the run is still recorded (#3355 review); an interrupt
/// is the one error. `runner` is where the plan ran it.
fn verify_result(
    ran: Result<Bounded, contained_command::NotRun>,
    cmd: &str,
    runner: &TestRunner,
) -> Result<(bool, String, String)> {
    let ran = match ran {
        Ok(ran) => ran,
        Err(why) => {
            let details = not_run_details(&why.to_string(), runner.sandbox, runner.read.and_then(|s| s.docker_needs()));
            return Ok((false, details.clone(), format!("{details}\n")));
        }
    };
    match ran {
        Bounded::Finished { success, code, stdout, stderr } => {
            let output = format!("{}{}", String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr));
            let details = if success {
                "verify command exited 0".into()
            } else {
                format!("exit {}", code.unwrap_or(-1))
            };
            Ok((success, details, output))
        }
        Bounded::TimedOut { seconds } => {
            let details = format!("timed out after {seconds}s");
            Ok((false, details.clone(), format!("verify command {details}\n")))
        }
        Bounded::Interrupted => bail!("interrupted while running the verify command"),
        Bounded::SpawnFailed(e) => {
            let details = format!("could not start the verify command `{cmd}`: {e}");
            Ok((false, details.clone(), format!("{details}\n")))
        }
    }
}

fn classify_mode(walltime_ms: u128, loaded: &LoadedWorkload) -> Option<RunMode> {
    let ex = loaded.manifest.workload.expected.as_ref()?;
    let seconds = (walltime_ms / 1000) as u64;
    if let Some((_, hi)) = ex.fast_cluster_seconds {
        if seconds <= hi {
            return Some(RunMode::Fast);
        }
    }
    if let Some((lo, _)) = ex.slow_cluster_seconds {
        if seconds >= lo {
            return Some(RunMode::Slow);
        }
    }
    None
}


/// (#2869) One runtime bookkeeping file the host declined to copy out of
/// the dispatch's out-dir, and why. Warned on stderr when the copy is
/// refused, and recorded in the run's `manifest.json` (`refused_artifacts`)
/// by the caller that writes one. The warning does not say it was recorded
/// until that write has happened, so a path that discards the list cannot
/// claim a record it did not make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedArtifact {
    pub file: String,
    pub reason: String,
}

/// (#3112 review) Where a run's isolated work ran, for its manifest:
/// `declared` is the workload's pinned image, `on_host` is
/// `runtime.tests_on_host`, `sandbox` the selection in effect.
pub(crate) fn run_isolation(
    declared: Option<&str>,
    on_host: bool,
    sandbox: std::result::Result<darkmux_sandbox::BackendKind, String>,
) -> crate::lab::manifest::RunIsolation {
    use darkmux_sandbox::BackendKind;
    let kind = sandbox.ok();
    let tests = match (on_host, kind) {
        (true, _) => Some("host".to_string()),
        (false, Some(BackendKind::Docker)) => {
            Some(format!("docker:{}", declared.unwrap_or(crate::lab::manifest::RUNTIME_IMAGE_TESTS)))
        }
        (false, Some(other)) => Some(darkmux_sandbox::setting_value(other).to_string()),
        (false, None) => None,
    };
    let image_used = !on_host && kind == Some(BackendKind::Docker);
    crate::lab::manifest::RunIsolation {
        extras: Default::default(),
        sandbox: kind.map(|k| darkmux_sandbox::setting_value(k).to_string()),
        tests,
        image_not_used: declared.filter(|_| !image_used).map(str::to_string),
        runtimes: Default::default(),
        image_runtimes: Default::default(),
    }
}

/// (#3112 review) The isolation of a run whose work is only dispatches (no
/// tests of its own, as tool-bench's trials): the sandbox they ran in, and
/// `declared`, the workload's pinned image, when they did not run in it (a
/// host sandbox, where the dispatch is handed no image: `dispatch_image`).
pub(crate) fn dispatch_isolation(
    declared: Option<&str>,
    sandbox: std::result::Result<darkmux_sandbox::BackendKind, String>,
) -> crate::lab::manifest::RunIsolation {
    let kind = sandbox.ok();
    crate::lab::manifest::RunIsolation {
        extras: Default::default(),
        sandbox: kind.map(|k| darkmux_sandbox::setting_value(k).to_string()),
        tests: None,
        image_not_used: declared.filter(|_| kind != Some(darkmux_sandbox::BackendKind::Docker)).map(str::to_string),
        runtimes: Default::default(),
        image_runtimes: Default::default(),
    }
}

/// Says on stderr that a run's pinned image was not used, when its
/// isolation names one (the manifest records it either way).
pub(crate) fn announce_image_not_used(isolation: &crate::lab::manifest::RunIsolation) {
    if let Some(image) = isolation.image_not_used.as_deref() {
        eprintln!("{}", contained_command::image_not_used_note(image));
    }
}

/// What `finish_run` needs besides the dispatch itself.
pub(crate) struct FinishInputs<'a> {
    pub loaded: &'a LoadedWorkload,
    pub run_dir: &'a Path,
    pub profile: &'a Profile,
    pub profile_name: &'a str,
    pub session_id: &'a SessionId,
    pub duration_ms: u128,
    pub sandbox_dir: &'a Path,
    pub final_hash: Option<String>,
    pub refused_artifacts: &'a [RefusedArtifact],
    pub verify: Option<crate::workloads::types::VerifyOutcome>,
    /// The run's placement, read once, for its manifest's `isolation`.
    pub placement: RunPlacement,
}

/// The tail of a run: write the manifest and build the result. How the
/// dispatch ended is derived HERE from the raw dispatch (never passed in), so
/// an escalation reaches the manifest and the result, and a test can drive
/// this without a runtime.
pub(crate) fn finish_run(f: FinishInputs<'_>, d: &Dispatched) -> Result<RunResult> {
    let end = d.end();
    let recorded_verify =
        f.verify.as_ref().map(|v| VerifyReport { passed: v.passed, details: v.details.clone() });
    write_manifest(
        f.run_dir,
        &ManifestInputs {
            workload_id: &f.loaded.manifest.workload.id,
            profile_name: f.profile_name,
            profile_description: f.profile.description.as_deref().unwrap_or_default(),
            duration_ms: f.duration_ms,
            session_id: f.session_id,
            verify: recorded_verify.as_ref(),
            sandbox_dir: f.sandbox_dir,
            final_hash: f.final_hash.as_deref(),
            refused_artifacts: f.refused_artifacts,
            end: &end,
            isolation: Some(crate::lab::manifest::RunIsolation {
                runtimes: crate::lab::runtimes::supplied(
                    &f.loaded.manifest.workload.runtimes,
                    crate::lab::runtimes::supplied_here(&f.placement),
                ),
                image_runtimes: crate::lab::runtimes::measured(f.loaded, crate::lab::runtimes::in_docker(&f.placement)),
                ..run_isolation(
                    f.loaded.manifest.workload.image.as_deref(),
                    f.placement.tests_on_host,
                    f.placement.sandbox.clone(),
                )
            }),
        },
    )?;
    Ok(RunResult {
        escalation: end.escalation().map(str::to_string),
        ok: end.ok(),
        duration_ms: f.duration_ms,
        verify: f.verify,
        error: d.error(),
        placement: Some(f.placement),
    })
}

/// What a coding-task run's `manifest.json` records, gathered after the
/// dispatch so the manifest can be built and written without one (F2).
pub struct ManifestInputs<'a> {
    pub workload_id: &'a str,
    pub profile_name: &'a str,
    pub profile_description: &'a str,
    pub duration_ms: u128,
    pub session_id: &'a SessionId,
    pub verify: Option<&'a VerifyReport>,
    pub sandbox_dir: &'a Path,
    pub final_hash: Option<&'a str>,
    pub refused_artifacts: &'a [RefusedArtifact],
    /// How the dispatch ended; stamped onto the manifest so an escalation
    /// reads as one on every surface that reads `manifest.json`.
    pub end: &'a DispatchEnd,
    /// (#3112) Where the run's isolated work ran.
    pub isolation: Option<crate::lab::manifest::RunIsolation>,
}

/// Build and write this run's `manifest.json`: the one place the coding-task
/// provider records a run, including the dispatch's escalation.
pub fn write_manifest(run_dir: &Path, m: &ManifestInputs<'_>) -> Result<()> {
    let run_id = run_dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    let mut manifest = RunManifest {
        // v2 added: run_id, profile (now the profile NAME), profile_description.
        // v3 (#488) added: final_hash (Phase 1). baseline_hash added in Phase 2.
        // v4 (#489 Phase 2) is minted by `enrich_manifest_with_fixture_info`,
        // NOT here: it means "has a `fixture` block". 57 manifests in the
        // operator's own run store are v4 with no `verify`, so v4 cannot
        // also mean "has verify" without destroying the version's ability
        // to tell "not checked" from "predates the feature".
        // v5 (#2494) added: verify. `ok` above is the DISPATCH path's
        // result (did the runtime complete), which is a different
        // question from whether the workload's own verify command
        // passed — a run can dispatch cleanly and still fail verify.
        // Recording only `ok` left the smoke's real result in
        // scrollback, so `run inspect` could read green on a run
        // whose tests failed. `null` here is a THIRD state, distinct
        // from pass and fail: the workload declared no verify command,
        // so nothing was checked.
        // v6 is minted by the work gate (`verify_gate`), never here.
        // v8 (F2) may carry `escalation`: the runtime's `escalation_*`
        // result when the dispatch stopped on purpose. It is absent
        // otherwise, so a manifest without it never escalated.
        // v7 (4.0) is written here: the run directory carries no
        // `metrics.json`; every count is in `trajectory.jsonl`, read
        // through `lab::inspect::run_trajectory`. The enrichers only ever
        // RAISE the version, so a v7 run stays v7.
        schema_version: Some(8),
        manifest_schema_version: Some(darkmux_types::data_version::RUN_MANIFEST_SCHEMA_VERSION.to_string()),
        run_id: Some(run_id),
        workload: Some(m.workload_id.to_string()),
        provider: Some(CodingTaskProvider.id().to_string()),
        profile: Some(m.profile_name.to_string()),
        profile_description: Some(m.profile_description.to_string()),
        duration_ms: Some(u64::try_from(m.duration_ms).unwrap_or(u64::MAX)),
        ok: Some(m.end.ok()),
        verify: Some(m.verify.map(|v| ManifestVerify::Report(Box::new(ManifestVerifyReport {
            passed: v.passed,
            details: v.details.clone(),
            work_gate: None,
            grade: None,
            extras: Default::default(),
        })))),
        session_id: Some(m.session_id.to_string()),
        isolation: m.isolation.clone(),
        // Always store the sandbox path as absolute in the
        // manifest. Prior to #359 (QA finding), this stored a
        // relative path when sandbox_dir was under cwd — making
        // the manifest non-portable: `darkmux lab inspect`
        // resolving the path against ITS cwd (different from the
        // dispatch cwd) silently failed to find the runtime's
        // trajectory. Always-absolute makes the manifest
        // cwd-independent.
        // (#906 INFO) Best-effort canonicalization: if the sandbox dir
        // can't be canonicalized (rare — e.g. a component vanished mid-run)
        // we fall back to the non-canonical path so the manifest still
        // records *a* path rather than aborting. Degraded provenance in
        // that rare case is acceptable; the absolute-path goal above holds
        // for the normal case.
        sandbox: Some(m.sandbox_dir.canonicalize().unwrap_or_else(|_| m.sandbox_dir.to_path_buf()).display().to_string()),
        final_hash: Some(m.final_hash.map(str::to_string)),
        ..RunManifest::default()
    };
    m.end.record_in(&mut manifest);
    manifest.refused_artifacts = refused_records(m.refused_artifacts);
    manifest.write(run_dir)?;
    announce_recorded(m.refused_artifacts);
    Ok(())
}

/// (#2869) `refused` as a run manifest's `refused_artifacts`. Additive and
/// present only when something was refused, so a clean run's manifest is
/// unchanged; the run still finalizes, and this is where the gap is written down.
pub(crate) fn refused_records(refused: &[RefusedArtifact]) -> Option<Vec<RefusedArtifactRecord>> {
    if refused.is_empty() {
        return None;
    }
    Some(refused.iter().map(|r| RefusedArtifactRecord { file: r.file.clone(), reason: r.reason.clone() }).collect())
}

/// The copy was refused. This does not say the refusal was recorded: that
/// sentence is [`recorded_notice`], printed only after the manifest write.
fn refusal_notice(name: &str, reason: &str) -> String {
    format!("darkmux: runtime {name} NOT copied into the run dir: {reason}")
}

/// Printed only after `refused_artifacts` is on the run manifest.
fn recorded_notice(name: &str, reason: &str) -> String {
    format!("darkmux: runtime {name} recorded as refused_artifacts in the run manifest: {reason}")
}

/// Say each refusal is on the manifest. Callers run this only after the write.
pub(crate) fn announce_recorded(refused: &[RefusedArtifact]) {
    for r in refused {
        eprintln!("{}", darkmux_types::style::warn(&recorded_notice(&r.file, &r.reason)));
    }
}

/// What [`preserve_runtime_artifacts`] did: the names it copied, and the
/// names it refused.
#[derive(Debug, Default)]
pub(crate) struct PreservedArtifacts {
    pub copied: Vec<String>,
    pub refused: Vec<RefusedArtifact>,
}

/// (#364/#2869) Copy the runtime's bookkeeping files (`names`, each a bare
/// file name) from `<out_dir>/.darkmux-runtime/` into
/// `run_dir` under the same name. A missing file is not an error: a
/// dispatch killed before it wrote a file leaves it absent, and copying
/// what is there preserves the forensic data.
pub(crate) fn preserve_runtime_artifacts(
    out_dir: &Path,
    run_dir: &Path,
    names: &[&str],
) -> PreservedArtifacts {
    use darkmux_crew::contained_file::{copy_contained, ContainedFileError, DEFAULT_MAX_BYTES};
    let mut out = PreservedArtifacts::default();
    for name in names {
        // (#2869) `out_dir` is writable by the model's tools, so `fs::copy`
        // (which follows symlinks) would let a planted link make the HOST
        // read any file its user can. `copy_contained` walks
        // `.darkmux-runtime/<name>` with O_NOFOLLOW at every component and
        // copies only a regular file, bounded in size.
        let rel = Path::new(".darkmux-runtime").join(name);
        match copy_contained(out_dir, &rel, &run_dir.join(name), DEFAULT_MAX_BYTES) {
            Ok(_) => out.copied.push((*name).to_string()),
            Err(ContainedFileError::NotFound) => {}
            Err(ContainedFileError::Refused(reason)) => {
                eprintln!("{}", darkmux_types::style::warn(&refusal_notice(name, &reason)));
                out.refused.push(RefusedArtifact { file: (*name).to_string(), reason });
            }
            Err(ContainedFileError::Io(e)) => {
                eprintln!("darkmux: warn: failed copying runtime {name} into run dir: {e}");
            }
        }
    }
    out
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    copy_seed_into(src, dst, Path::new(""))
}

/// Copy the seed folder `src` into `root/rel`. (#897) No-follow on the seed
/// side: `file_type()` comes from the directory entry (lstat-like), so a
/// symlink reports `is_symlink()` rather than its target's type, and is
/// SKIPPED: copying or recreating a seed symlink (to /etc, ~/.ssh, ...) would
/// pull host content into the agent-visible sandbox. Only real files and
/// folders are seeded. (#3394) No-follow on the sandbox side too: the sandbox
/// is a fixture clone that may already hold a link at a name the seed writes,
/// so every write goes through `sandbox_write`, which refuses it.
fn copy_seed_into(src: &Path, root: &Path, rel: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        seed_entry(&entry?, root, rel)?;
    }
    Ok(())
}

/// What the seed copy does with one entry of a seed folder.
#[derive(Debug, PartialEq, Eq)]
enum SeedStep {
    Folder,
    File,
    /// A symlink (never followed, see [`copy_seed_into`]) or anything else
    /// that is not a regular file or folder.
    Skip,
}

/// The step for an entry of type `ft`, read from the directory entry (so a
/// symlink is a symlink, not its target).
fn seed_step(ft: fs::FileType) -> SeedStep {
    if ft.is_dir() {
        SeedStep::Folder
    } else if ft.is_file() {
        SeedStep::File
    } else {
        SeedStep::Skip
    }
}

/// Seed one entry of a seed folder into `root/rel`.
fn seed_entry(entry: &fs::DirEntry, root: &Path, rel: &Path) -> Result<()> {
    let to = rel.join(entry.file_name());
    match seed_step(entry.file_type()?) {
        SeedStep::Folder => crate::lab::sandbox_write::make_folders(root, &to)
            .and_then(|()| copy_seed_into(&entry.path(), root, &to)),
        SeedStep::File => crate::lab::sandbox_write::copy_file(&entry.path(), root, &to),
        SeedStep::Skip => Ok(()),
    }
}

// Note: a small `pathdiff` mod used to live here for computing
// relative paths in the manifest. Removed in #359 when the manifest
// switched to always-absolute sandbox paths (the relative form was
// the root cause of inspect resolving against the wrong cwd).

#[cfg(test)]
#[path = "coding_task_symlink_tests.rs"]
mod symlink_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workloads::types::{
        ExpectedSpec, VerifySpec, WorkloadManifest, WorkloadSource, WorkloadSpec,
    };
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    /// A run placed in `kind`, its tests contained, from no live read.
    fn placed(kind: darkmux_sandbox::BackendKind) -> RunPlacement {
        RunPlacement { sandbox: Ok(kind), tests_on_host: false, read: None }
    }

    fn make_loaded(spec: WorkloadSpec, base_dir: PathBuf) -> LoadedWorkload {
        LoadedWorkload {
            manifest: WorkloadManifest { schema_version: None, workload: spec },
            base_dir,
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
        }
    }

    fn basic_spec() -> WorkloadSpec {
        WorkloadSpec {
            runtimes: Default::default(),
            id: "coding".into(),
            provider: "coding-task".into(),
            description: None,
            role: None,
            prompt: Some("write tests".into()),
            prompt_file: None,
            sandbox_seed: None,
            setup_content: BTreeMap::new(),
            requires_external_sandbox: false,
            requires_fixture: None,
            verify: None,
            expected: None,
            image: None,
            trials: None,
            task_timeout_seconds: None,
            chain_depths: None,
            reply_room: None,
            seed: None,
            extras: BTreeMap::new(),
        }
    }

    /// (F2) `run inspect` names an escalation the provider's own manifest
    /// recorded, and says nothing for a run that did not escalate: the
    /// provider's `inspect` must read the key its own writer stamps.
    /// (F2) The value a provider records comes from the dispatch itself: an
    /// escalated dispatch (non-zero exit, escalation envelope) reaches both the
    /// result and `manifest.json`, and is not an error; a plain failure is one.
    #[test]
    fn finish_run_records_how_the_dispatch_ended_from_the_dispatch_itself() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let cases = [
            (1, r#"{"result":"escalation_compaction_reread_loop"}"#, false, Some("escalation_compaction_reread_loop"), false),
            (1, r#"{"result":"error"}"#, false, None, true),
            (0, r#"{"result":"stop"}"#, true, None, false),
        ];
        for (i, (exit_code, stdout, ok, escalation, errored)) in cases.into_iter().enumerate() {
            let run_dir = tmp.path().join(format!("run{i}"));
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code, stdout: stdout.into(), stderr: "boom".into() };
            let r = finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, refused_artifacts: &[], verify: None, placement: placed(darkmux_sandbox::BackendKind::Docker) }, &d).unwrap();
            assert_eq!(r.ok, ok, "case {i}");
            assert_eq!(r.escalation.as_deref(), escalation, "case {i}");
            assert_eq!(r.error.is_some(), errored, "case {i}: an escalation is not an error");
            let manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            assert_eq!(manifest["ok"], ok, "case {i}");
            assert_eq!(manifest["manifest_schema_version"], darkmux_types::data_version::RUN_MANIFEST_SCHEMA_VERSION, "case {i}");
            assert_eq!(manifest.get("escalation").and_then(|e| e.as_str()), escalation, "case {i}");
        }
    }

    /// (#3112 review) The run's isolation reaches its `manifest.json`.
    #[test]
    fn the_manifest_records_the_runs_isolation() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run1");
        fs::create_dir_all(&run_dir).unwrap();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let isolation = run_isolation(Some("node:22"), false, Ok(darkmux_sandbox::BackendKind::Seatbelt));
        write_manifest(
            &run_dir,
            &ManifestInputs {
                workload_id: "w",
                profile_name: "p",
                profile_description: "",
                duration_ms: 1,
                session_id: &session,
                verify: None,
                sandbox_dir: tmp.path(),
                final_hash: None,
                refused_artifacts: &[],
                end: &DispatchEnd::Failed,
                isolation: Some(isolation.clone()),
            },
        )
        .unwrap();
        let written: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(written["isolation"], serde_json::json!({"sandbox": "seatbelt", "tests": "seatbelt", "image_not_used": "node:22"}));
        assert_eq!(written["manifest_schema_version"], "1.5");
    }

    /// (#3831) A run records the exact version of each runtime darkmux
    /// supplied it from the workload's `runtimes`: under Seatbelt, and for
    /// tests on the host; never under Docker, where the image supplies them.
    #[test]
    fn the_manifest_records_the_declared_runtimes_darkmux_supplied() {
        use darkmux_sandbox::BackendKind;
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.runtimes = [("node".to_string(), "24".to_string())].into();
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let on_host = RunPlacement { tests_on_host: true, ..placed(BackendKind::Docker) };
        for (i, (placement, want)) in [(placed(BackendKind::Seatbelt), true), (on_host, true), (placed(BackendKind::Docker), false)].into_iter().enumerate() {
            let run_dir = tmp.path().join(format!("run{i}"));
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop"}"#.into(), stderr: String::new() };
            finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, refused_artifacts: &[], verify: None, placement }, &d).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            let recorded = manifest["isolation"].get("runtimes").cloned();
            let expected = want.then(|| serde_json::json!({"node": "24.22.3"}));
            assert_eq!(recorded, expected, "case {i} on {platform}: {manifest}");
        }
    }

    /// (#3832 re-review F3) A batch has one placement: each run takes the
    /// one `lab run`'s preflight read (and measured the image under), never
    /// a read of its own; only a run with no preflight reads the settings.
    #[test]
    #[serial_test::serial]
    fn a_run_takes_the_placement_its_preflight_read() {
        use darkmux_sandbox::{BackendKind, Selection};
        let tmp = TempDir::new().unwrap();
        let mut loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let read = Selection { kind: BackendKind::Seatbelt, source: darkmux_types::config_access::Source::BuiltIn };
        loaded.placement = Some(RunPlacement { sandbox: Ok(BackendKind::Seatbelt), tests_on_host: true, read: Some(Ok(read)) });
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let placement = RunPlacement::for_run(&loaded);
        assert_eq!((placement.sandbox, placement.tests_on_host), (Ok(BackendKind::Seatbelt), true));
        assert_eq!(crate::providers::preflight_selection(&loaded).map(|r| r.map(|s| s.kind)), Some(Ok(BackendKind::Seatbelt)));
        loaded.placement = None;
        assert_eq!(RunPlacement::for_run(&loaded).sandbox, Ok(BackendKind::Docker), "no preflight: read now");
        assert!(crate::providers::preflight_selection(&loaded).is_none());
    }

    /// (#3832 re-review F3) A coding-task run places its work by the
    /// placement on its `LoadedWorkload` (the preflight's), never a read of
    /// its own: here the preflight's read is a refusal while the settings
    /// would run the tests on the host, and the run is refused with the
    /// preflight's own words before anything is dispatched.
    #[test]
    #[serial_test::serial]
    fn a_coding_task_run_places_its_work_by_the_preflights_read() {
        let tmp = TempDir::new().unwrap();
        let (run_dir, sandbox) = (tmp.path().join("run"), tmp.path().join("sandbox"));
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&sandbox).unwrap();
        let mut loaded = make_loaded(verify_spec("true"), tmp.path().to_path_buf());
        loaded.placement = Some(RunPlacement { sandbox: Err("the preflight's own refusal".into()), tests_on_host: false, read: None });
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "true")]);
        let err = CodingTaskProvider
            .run(&loaded, &run_dir, &sandbox, &darkmux_types::Profile::default(), "p", None, None, &RunId::lab("r3832").unwrap(), &mut |_: &SessionId| {})
            .unwrap_err();
        assert!(format!("{err:#}").contains("the preflight's own refusal"), "{err:#}");
    }

    /// (#3832) What the preflight measured in a Docker run's image reaches
    /// the manifest as `isolation.image_runtimes`, beside darkmux's own build
    /// for tests on the host; a run whose work ran in no image records none.
    #[test]
    fn the_manifest_records_what_the_preflight_measured_in_the_image() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.runtimes = [("node".to_string(), "22".to_string())].into();
        let mut loaded = make_loaded(spec, tmp.path().to_path_buf());
        loaded.image_runtimes = [("node".to_string(), "22.21.1".to_string())].into();
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let on_host = RunPlacement { tests_on_host: true, ..placed(BackendKind::Docker) };
        for (i, (placement, want)) in [(placed(BackendKind::Docker), true), (on_host, true), (placed(BackendKind::Seatbelt), false)].into_iter().enumerate() {
            let run_dir = tmp.path().join(format!("img{i}"));
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop"}"#.into(), stderr: String::new() };
            finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, refused_artifacts: &[], verify: None, placement }, &d).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            let recorded = manifest["isolation"].get("image_runtimes").cloned();
            assert_eq!(recorded, want.then(|| serde_json::json!({"node": "22.21.1"})), "case {i}: {manifest}");
        }
    }

    /// (#3831) Under `runtime.tests_on_host` a coding-task run's verify
    /// command runs on the host, and for a workload declaring
    /// `{"node": "24"}` it runs darkmux's Node 24 (the test build's fixture),
    /// first on its PATH, never the host's own `node`, whatever the tree's
    /// `.nvmrc` says.
    #[test]
    #[serial_test::serial]
    fn a_tests_on_host_verify_run_gets_the_node_its_workload_declares() {
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join(".nvmrc"), "22\n").unwrap();
        let mut spec = verify_spec("node; command -v node");
        spec.runtimes = [("node".to_string(), "24".to_string())].into();
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let on_host = RunPlacement { tests_on_host: true, ..placed(darkmux_sandbox::BackendKind::Seatbelt) };
        let plan = verify_plan(&loaded, &sandbox, |l| TestRunner::for_workload(l, &on_host)).unwrap();
        assert_eq!(plan.as_ref().map(|p| &p.runner.placement), Some(&Placement::Host));
        let outcome = run_verify_command(plan.as_ref(), tmp.path(), &sandbox).unwrap().unwrap();
        let out = fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap();
        let node = darkmux_types::config_access::toolchains_dir().join(format!("node-24.22.3-{platform}/bin/node"));
        assert!(outcome.passed, "{out}");
        assert!(out.contains("v24.22.3") && out.contains(node.to_str().unwrap()), "{out}");
    }

    /// (#3831, the central claim through the lab path) A coding-task run's
    /// verify command under Seatbelt, for a workload declaring
    /// `{"node": "24"}`, runs darkmux's Node 24 (the test build's fixture of
    /// it) from the toolchains folder: the runner the run builds carries the
    /// declaration to the contained command, and the grader shares it.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_verify_run_gets_the_node_its_workload_declares() {
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join(".nvmrc"), "22\n").unwrap();
        let mut spec = verify_spec("node; command -v node");
        spec.runtimes = [("node".to_string(), "24".to_string())].into();
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let plan = verify_plan(&loaded, &sandbox, |l| TestRunner::for_workload(l, &placed(darkmux_sandbox::BackendKind::Seatbelt))).unwrap();
        assert_eq!(plan.as_ref().map(|p| &p.runner.runtimes), Some(&loaded.manifest.workload.runtimes), "the grader's runner is this one");
        let state = TempDir::new().unwrap();
        let prev = std::env::var_os(darkmux_sandbox::seatbelt::STATE_DIR_ENV);
        unsafe { std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path()) };
        let outcome = run_verify_command(plan.as_ref(), tmp.path(), &sandbox);
        unsafe {
            match prev { Some(v) => std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, v), None => std::env::remove_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV) }
        }
        assert!(outcome.unwrap().unwrap().passed);
        let out = fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap();
        let node = darkmux_types::config_access::toolchains_dir().join(format!("node-24.22.3-{platform}/bin/node"));
        assert!(out.contains("v24.22.3") && out.contains(node.to_str().unwrap()), "{out}");
        assert!(!out.contains("v22.23.5") && !out.contains("v26.13.1"), "{out}");
    }

    #[test]
    fn inspect_names_the_escalation_the_providers_own_manifest_recorded() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run1");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        for (end, want) in [
            (
                DispatchEnd::Escalated { reason: "escalation_compaction_reread_loop".into() },
                Some("outcome=escalated (escalation_compaction_reread_loop)"),
            ),
            (DispatchEnd::Failed, None),
        ] {
            write_manifest(
                &run_dir,
                &ManifestInputs {
                    workload_id: "w",
                    profile_name: "p",
                    profile_description: "",
                    duration_ms: 1,
                    session_id: &session,
                    verify: None,
                    sandbox_dir: tmp.path(),
                    final_hash: None,
                    refused_artifacts: &[],
                    end: &end,
                    isolation: None,
                },
            )
            .unwrap();
            let notes = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap().notes;
            let found = notes.iter().find(|n| n.starts_with("outcome=")).map(String::as_str);
            assert_eq!(found, want, "{notes:?}");
        }
    }

    /// (#3112 review) A run whose work is only dispatches (tool-bench: no
    /// tests of its own) records the sandbox they ran in and nothing about
    /// tests; tool-bench's manifest carries it.
    #[test]
    fn a_dispatch_only_run_records_its_sandbox() {
        use darkmux_sandbox::BackendKind;
        let seatbelt = dispatch_isolation(None, Ok(BackendKind::Seatbelt));
        assert_eq!((seatbelt.sandbox.as_deref(), seatbelt.tests, seatbelt.image_not_used), (Some("seatbelt"), None, None));
        assert_eq!(dispatch_isolation(None, Err("bad".into())).sandbox, None);
        // A pinned image the trials did not run in is named; one they ran in is not.
        assert_eq!(dispatch_isolation(Some("node:22"), Ok(BackendKind::Seatbelt)).image_not_used.as_deref(), Some("node:22"));
        assert_eq!(dispatch_isolation(Some("node:22"), Ok(BackendKind::Landlock)).image_not_used.as_deref(), Some("node:22"));
        assert_eq!(dispatch_isolation(Some("node:22"), Ok(BackendKind::Docker)).image_not_used, None);
        let src = include_str!("tool_bench.rs");
        assert!(src.contains("isolation: Some(isolation),"), "tool-bench's manifest carries its isolation");
        assert!(src.contains("crate::providers::coding_task::dispatch_isolation(wl.image.as_deref(), kind)"));
    }

    /// (#3112 review) Where a run's tests ran is a measured variable: the
    /// manifest records the sandbox, the tests' placement, and a workload's
    /// pinned image that a Seatbelt sandbox did not use.
    #[test]
    fn a_runs_isolation_is_recorded_with_an_unused_pinned_image_named() {
        use darkmux_sandbox::BackendKind;
        let docker = run_isolation(Some("node:22"), false, Ok(BackendKind::Docker));
        assert_eq!((docker.sandbox.as_deref(), docker.tests.as_deref(), docker.image_not_used.as_deref()), (Some("docker"), Some("docker:node:22"), None));
        let seatbelt = run_isolation(Some("node:22"), false, Ok(BackendKind::Seatbelt));
        assert_eq!((seatbelt.sandbox.as_deref(), seatbelt.tests.as_deref(), seatbelt.image_not_used.as_deref()), (Some("seatbelt"), Some("seatbelt"), Some("node:22")));
        let on_host = run_isolation(Some("node:22"), true, Ok(BackendKind::Seatbelt));
        assert_eq!((on_host.tests.as_deref(), on_host.image_not_used.as_deref()), (Some("host"), Some("node:22")));
        let runtime_image = run_isolation(None, false, Ok(BackendKind::Docker));
        assert_eq!(runtime_image.tests.as_deref(), Some("docker:darkmux-runtime"));
        assert_eq!(run_isolation(None, false, Err("bad".into())).sandbox, None);
        let note = contained_command::image_not_used_note("node:22");
        for part in ["`node:22`", "seatbelt", "isolation.image_not_used", "darkmux config set runtime.sandbox docker"] {
            assert!(note.contains(part), "missing `{part}` in: {note}");
        }
    }

    #[test]
    fn provider_metadata() {
        let p = CodingTaskProvider;
        assert_eq!(p.id(), "coding-task");
    }

    #[test]
    fn manifest_seed_path_default_is_sandbox() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        assert_eq!(manifest_seed_path(&loaded), Some("sandbox".to_string()));
    }

    #[test]
    fn manifest_seed_path_uses_explicit() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.sandbox_seed = Some("custom-seed".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(manifest_seed_path(&loaded), Some("custom-seed".into()));
    }

    /// Coding-task default role is `coder` (allows edit) — NOT
    /// code-reviewer. The earlier default of `code-reviewer` was the
    /// methodology bug from 2026-05-24: coding-task workloads are
    /// editing-shaped by definition; pairing them with a role whose
    /// tool_palette denies edit produces a contradiction the agent
    /// can't satisfy. Regression guard.
    #[test]
    #[serial_test::serial]
    fn pick_role_default_coder() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        unsafe { env::remove_var("DARKMUX_DEFAULT_ROLE") };
        assert_eq!(pick_role(&loaded), "coder");
    }

    // ─── role_can_modify_files (workload-role contradiction validator) ──

    fn palette(allow: &[&str], deny: &[&str]) -> darkmux_crew::types::ToolPalette {
        darkmux_crew::types::ToolPalette {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn role_can_modify_coder_palette_yes() {
        // coder: allow [read, edit, write, exec, process], deny []
        let p = palette(&["read", "edit", "write", "exec", "process"], &[]);
        assert!(role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_code_reviewer_palette_no() {
        // code-reviewer: allow [read, exec, update_plan], deny [edit, write, process]
        // This is the regression guard for the 2026-05-24 methodology bug.
        let p = palette(
            &["read", "exec", "update_plan"],
            &["edit", "write", "process"],
        );
        assert!(
            !role_can_modify_files(&p),
            "code-reviewer must NOT be classified as able to modify files"
        );
    }

    #[test]
    fn role_can_modify_empty_palette_no() {
        let p = palette(&[], &[]);
        assert!(!role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_deny_overrides_allow() {
        let p = palette(&["edit", "write"], &["edit", "write"]);
        assert!(!role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_only_write_allowed_yes() {
        let p = palette(&["read", "write"], &[]);
        assert!(role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_only_edit_allowed_yes() {
        let p = palette(&["read", "edit"], &[]);
        assert!(role_can_modify_files(&p));
    }

    /// Integration: pairing a coding-task workload with `code-reviewer`
    /// (the methodology bug class) bails at setup() with the
    /// operator-actionable hint. Uses the embedded role manifests so
    /// the test doesn't depend on user state.
    #[test]
    #[serial_test::serial]
    fn setup_bails_when_workload_role_is_code_reviewer() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.role = Some("code-reviewer".to_string());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());

        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect_err("setup must bail when role denies modification");
        let msg = err.to_string();
        assert!(
            msg.contains("code-reviewer"),
            "expected error to name the offending role; got: {msg}"
        );
        assert!(
            msg.contains("`edit`") && msg.contains("`write`"),
            "expected error to name the missing tools; got: {msg}"
        );
        assert!(
            msg.contains("coder"),
            "expected error to point at `coder` as the fix; got: {msg}"
        );
    }

    /// Integration regression: the default role (`coder`, post-2026-05-24
    /// fix) passes the validator and setup() proceeds without bail.
    #[test]
    #[serial_test::serial]
    fn setup_does_not_bail_when_default_role_is_coder() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        // basic_spec has role=None → pick_role defaults to "coder".
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        unsafe { env::remove_var("DARKMUX_DEFAULT_ROLE") };

        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect("default coder role must pass validation");
    }

    /// (#3363) The palette check reads the role the dispatch will run: for a
    /// fixture-bound workload, the eval's own `roles/coder.json` in the
    /// sandbox, never the home folder's. Both directions.
    #[test]
    #[serial_test::serial]
    fn setup_checks_the_palette_of_the_evals_role_not_the_home_folders() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let home = std::path::PathBuf::from(std::env::var("DARKMUX_HOME").expect("isolated home"));
        let builtin = fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/builtin/roles/coder.json"),
        )
        .unwrap();
        let mut denying: serde_json::Value = serde_json::from_str(&builtin).unwrap();
        denying["tool_palette"] = serde_json::json!({"allow": ["read"], "deny": ["edit", "write"]});
        let denying = denying.to_string();
        let write_role = |dir: &std::path::Path, json: &str| {
            fs::create_dir_all(dir.join("roles")).unwrap();
            fs::write(dir.join("roles/coder.json"), json).unwrap();
            fs::write(dir.join("roles/coder.md"), "# coder\n").unwrap();
        };
        let mut spec = basic_spec();
        spec.role = Some("coder".into());
        spec.requires_fixture = Some("pg@2.1".into());
        // The role `lab run` read from the eval before the run.
        let run = |eval: &std::path::Path| {
            let mut loaded = make_loaded(spec.clone(), state.join("doc"));
            loaded.lab_inputs = Some(darkmux_crew::dispatch::LabInputs::for_fixture(eval, &darkmux_crew::dispatch::RoleLayout::Legacy { eval_dir: None }, "coder").unwrap());
            CodingTaskProvider.setup(&loaded, &state.join("run"), &state.join("sandbox"))
        };

        // The home folder's coder denies edit and write; the eval's allows them.
        write_role(&home, &denying);
        let allowing = state.join("eval-allowing");
        write_role(&allowing, &builtin);
        run(&allowing).expect("the eval's coder can edit, whatever the home folder says");

        // The reverse: the home folder's coder allows, the eval's denies.
        write_role(&home, &builtin);
        let denied = state.join("eval-denying");
        write_role(&denied, &denying);
        let err = run(&denied).expect_err("the eval's coder cannot edit").to_string();
        assert!(err.contains("denies both `edit` and `write`"), "{err}");
    }

    /// (#3363) The coding-task dispatch runs the role `lab run` read from the
    /// eval: the opts a fixture-bound run builds carry those exact inputs
    /// (the eval's bytes), never darkmux's compiled-in role. Checked at the
    /// `DispatchOpts` boundary, so it needs no Docker; that the dispatch
    /// resolves its role from these inputs is the crew's
    /// `writes_into_the_sandbox_after_the_role_is_read_cannot_change_the_prompt`.
    #[test]
    #[serial_test::serial]
    fn a_fixture_bound_coding_task_dispatches_the_role_read_from_the_eval() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let eval = state.join("eval");
        fs::create_dir_all(eval.join("roles")).unwrap();
        let role = serde_json::json!({"id": "probe-3363", "description": "d", "tool_palette": {"allow": ["read", "edit", "write"], "deny": []},
            "escalation_contract": "bail-with-explanation"});
        fs::write(eval.join("roles/probe-3363.json"), role.to_string()).unwrap();
        fs::write(eval.join("roles/probe-3363.md"), "# probe\n").unwrap();
        let mut spec = basic_spec();
        spec.role = Some("probe-3363".into());
        spec.requires_fixture = Some("pg@2.1".into());
        let mut loaded = make_loaded(spec, state.join("doc"));
        let inputs = darkmux_crew::dispatch::LabInputs::for_fixture(&eval, &darkmux_crew::dispatch::RoleLayout::Legacy { eval_dir: None }, "probe-3363").unwrap();
        loaded.lab_inputs = Some(inputs.clone());
        let session = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::lab("r3363").unwrap(), "probe-3363", "coding");
        let build = |loaded: &LoadedWorkload| {
            dispatch_opts("probe-3363", "p", &session, Some(state.join("sandbox")), Default::default(), "p", None, state.join("out"), loaded, None)
        };
        let opts = build(&loaded).unwrap();
        assert_eq!(opts.lab_inputs.as_ref(), Some(&inputs), "the eval's exact role bytes");
        let carried = darkmux_crew::dispatch::lab_role(opts.lab_inputs.as_ref().unwrap(), "probe-3363").unwrap();
        assert_eq!(carried.id, "probe-3363", "a role darkmux does not compile in, so not the Builtin inputs");
        loaded.lab_inputs = None;
        let err = build(&loaded).unwrap_err().to_string();
        assert!(err.contains("its eval's role was not read"), "{err}");
    }

    #[test]
    fn pick_role_from_manifest() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.role = Some("analyst".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(pick_role(&loaded), "analyst");
    }

    #[test]
    fn copy_dir_recursive_works() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a.txt"), "alpha").unwrap();
        fs::write(src.join("nested/b.txt"), "bravo").unwrap();
        copy_dir_recursive(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "alpha");
        assert_eq!(
            fs::read_to_string(dst.join("nested/b.txt")).unwrap(),
            "bravo"
        );
    }

    #[test]
    fn copy_dir_recursive_creates_dst() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("not-yet-there/dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("x.txt"), "x").unwrap();
        copy_dir_recursive(&src, &dst).unwrap();
        assert!(dst.exists());
        assert_eq!(fs::read_to_string(dst.join("x.txt")).unwrap(), "x");
    }

    #[test]
    fn seed_step_reads_the_entry_not_its_target() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("f"), "").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("d"), tmp.path().join("l")).unwrap();
        let step = |n: &str| seed_step(fs::symlink_metadata(tmp.path().join(n)).unwrap().file_type());
        assert_eq!((step("d"), step("f"), step("l")), (SeedStep::Folder, SeedStep::File, SeedStep::Skip));
    }

    #[test]
    fn copy_dir_recursive_refuses_a_seed_that_is_not_a_folder() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("seed"), "a file").unwrap();
        assert!(copy_dir_recursive(&tmp.path().join("seed"), &tmp.path().join("dst")).is_err());
    }

    #[test]
    fn copy_dir_recursive_passes_up_an_error_from_a_nested_folder() {
        // A link the sandbox holds two folders down still stops the copy.
        let tmp = TempDir::new().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::write(src.join("a/b/x.txt"), "seeded").unwrap();
        fs::create_dir_all(dst.join("a/b")).unwrap();
        fs::write(tmp.path().join("outside.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside.txt"), dst.join("a/b/x.txt")).unwrap();
        let err = format!("{:#}", copy_dir_recursive(&src, &dst).unwrap_err());
        assert!(err.contains("`a/b/x.txt`") && err.contains("symlink"), "{err}");
        assert_eq!(fs::read_to_string(tmp.path().join("outside.txt")).unwrap(), "keep");
    }

    #[test]
    fn copy_dir_recursive_skips_symlinks() {
        // (#897) A symlink in the seed tree must NOT be copied/followed —
        // otherwise a seed symlink → host content (/etc, ~/.ssh) would land
        // in the agent-visible sandbox. Pre-fix `fs::copy` followed the link
        // and copied the host file's content as a regular file.
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("host-secret.txt");
        fs::write(&outside, "host secret").unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("real.txt"), "real").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("leak.txt")).unwrap();

        copy_dir_recursive(&src, &dst).unwrap();

        assert_eq!(fs::read_to_string(dst.join("real.txt")).unwrap(), "real");
        assert!(
            !dst.join("leak.txt").exists(),
            "symlink must be skipped, not copied/followed into the sandbox"
        );
    }

    // ── (#2869) copy-out of the model-writable out-dir ──────────────────

    /// An out-dir with `.darkmux-runtime/` created, plus a host-side secret
    /// OUTSIDE it that the model must never be able to pull in.
    fn out_dir_with_secret() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join(".darkmux-runtime")).unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let secret = tmp.path().join("host-secret.txt");
        fs::write(&secret, "HOST-SECRET-2869").unwrap();
        (tmp, out, run, secret)
    }

    #[test]
    fn preserve_runtime_artifacts_refuses_a_file_symlink_to_a_host_secret() {
        let (_tmp, out, run, secret) = out_dir_with_secret();
        std::os::unix::fs::symlink(&secret, out.join(".darkmux-runtime/findings.jsonl")).unwrap();

        let got = preserve_runtime_artifacts(&out, &run, &["findings.jsonl"]);

        let copied = fs::read_to_string(run.join("findings.jsonl")).unwrap_or_default();
        assert!(
            !copied.contains("HOST-SECRET-2869"),
            "the host secret was copied through the model's symlink"
        );
        assert!(!run.join("findings.jsonl").exists(), "nothing may land for a refused file");
        assert!(got.copied.is_empty(), "copied: {:?}", got.copied);
        assert_eq!(got.refused.len(), 1, "the refusal must be recorded: {:?}", got.refused);
        assert_eq!(got.refused[0].file, "findings.jsonl");
        assert!(got.refused[0].reason.contains("symlink"), "reason: {}", got.refused[0].reason);
    }

    #[test]
    fn preserve_runtime_artifacts_refuses_a_directory_symlink_swap() {
        // The model replaces `.darkmux-runtime` itself with a symlink to a
        // host directory that holds a file of the expected name. O_NOFOLLOW
        // on the final component alone would not catch this.
        let (tmp, out, run, _secret) = out_dir_with_secret();
        let host_dir = tmp.path().join("host-dir");
        fs::create_dir_all(&host_dir).unwrap();
        fs::write(host_dir.join("trajectory.jsonl"), "HOST-DIR-SECRET-2869\n").unwrap();
        fs::remove_dir_all(out.join(".darkmux-runtime")).unwrap();
        std::os::unix::fs::symlink(&host_dir, out.join(".darkmux-runtime")).unwrap();

        let got = preserve_runtime_artifacts(&out, &run, &["trajectory.jsonl"]);

        assert!(
            !run.join("trajectory.jsonl").exists(),
            "a file under a swapped-in directory symlink was copied"
        );
        assert!(got.copied.is_empty(), "copied: {:?}", got.copied);
        assert_eq!(got.refused.len(), 1, "refused: {:?}", got.refused);
        assert!(got.refused[0].reason.contains("symlink"), "reason: {}", got.refused[0].reason);
    }

    #[test]
    fn preserve_runtime_artifacts_refuses_a_fifo_without_hanging() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        let fifo = out.join(".darkmux-runtime/findings.jsonl");
        let st = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(st.success(), "mkfifo");

        let got = preserve_runtime_artifacts(&out, &run, &["findings.jsonl"]);

        assert!(got.copied.is_empty(), "copied: {:?}", got.copied);
        assert_eq!(got.refused.len(), 1, "refused: {:?}", got.refused);
        assert!(
            got.refused[0].reason.contains("not a regular file"),
            "reason: {}",
            got.refused[0].reason
        );
    }

    #[test]
    fn preserve_runtime_artifacts_copies_regular_files_and_skips_absent_ones() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), "{\"t\":1}\n").unwrap();

        let got = preserve_runtime_artifacts(&out, &run, &["trajectory.jsonl", "findings.jsonl"]);

        assert_eq!(got.copied, vec!["trajectory.jsonl".to_string()]);
        assert!(got.refused.is_empty(), "an absent file is not a refusal: {:?}", got.refused);
        assert_eq!(fs::read_to_string(run.join("trajectory.jsonl")).unwrap(), "{\"t\":1}\n");
        assert!(!run.join("findings.jsonl").exists());
    }

    /// (#3014) Promise: an interrupted run's trajectory is in its run dir,
    /// with a terminal event saying it was interrupted. A dispatch that
    /// returns `Err` (a signal ended it, or it failed) never reaches the
    /// success-path copy, so the guard is the only thing that can save the
    /// evidence. The container was SIGKILLed here: no terminal record.
    #[test]
    fn a_dispatch_that_errors_out_still_lands_its_trajectory_in_the_run_dir() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        fs::write(
            out.join(".darkmux-runtime/trajectory.jsonl"),
            "{\"type\":\"dispatch.start\",\"ts\":1000,\"model\":\"m\"}\n\
             {\"type\":\"model.completed\",\"seq\":1,\"ts\":2000,\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}\n",
        )
        .unwrap();
        let attempt = |out: PathBuf, run: PathBuf| -> Result<()> {
            let _preserve = TrajectoryPreserver::new(out, run);
            bail!("dispatch interrupted");
        };
        assert!(attempt(out, run.clone()).is_err());
        let fold = darkmux_trajectory::TrajectoryFold::from_path(&run.join("trajectory.jsonl"));
        assert_eq!(fold.turns(), 1, "what completed is in the run dir");
        assert_eq!(fold.complete.expect("a terminal record").result, darkmux_trajectory::RESULT_INTERRUPTED);
    }

    /// The runtime's own terminal record (a SIGTERM it caught) is kept as
    /// written, not replaced by the host's.
    #[test]
    fn a_trajectory_the_runtime_closed_itself_is_preserved_as_written() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        let body = "{\"type\":\"dispatch.start\",\"ts\":1}\n{\"type\":\"dispatch.complete\",\"ts\":9,\"result\":\"interrupted\",\"wall_ms\":8}\n";
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), body).unwrap();
        drop(TrajectoryPreserver::new(out, run.clone()));
        assert_eq!(fs::read_to_string(run.join("trajectory.jsonl")).unwrap(), body);
    }

    /// The success path copies the files itself and disarms: the guard then
    /// writes nothing, and never marks a finished run interrupted.
    #[test]
    fn a_disarmed_guard_copies_nothing() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), "{\"type\":\"dispatch.start\",\"ts\":1}\n").unwrap();
        let mut guard = TrajectoryPreserver::new(out, run.clone());
        guard.disarm();
        drop(guard);
        assert!(!run.join("trajectory.jsonl").exists());
    }

    #[test]
    fn refused_records_writes_the_refusal_into_the_manifest() {
        let mut m = RunManifest { schema_version: Some(5), ..RunManifest::default() };
        m.refused_artifacts = refused_records(&[]);
        assert!(serde_json::to_value(&m).unwrap().get("refused_artifacts").is_none(), "a clean run's manifest is unchanged");
        m.refused_artifacts = refused_records(&[RefusedArtifact {
            file: "findings.jsonl".into(),
            reason: "`findings.jsonl` is a symlink (not followed)".into(),
        }]);
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["refused_artifacts"][0]["file"], "findings.jsonl");
        assert!(v["refused_artifacts"][0]["reason"].as_str().unwrap().contains("symlink"));
    }

    /// The copy warning names the refusal and stops there. "Recorded on the
    /// run manifest" is a different sentence, printed only after the write.
    #[test]
    fn a_refusal_notice_does_not_claim_the_manifest_until_the_write() {
        let notice = refusal_notice("findings.jsonl", "`findings.jsonl` is a symlink (not followed)");
        assert!(notice.contains("NOT copied"), "{notice}");
        assert!(!notice.contains("recorded"), "{notice}");
        assert!(!notice.contains("run manifest"), "{notice}");
        let recorded = recorded_notice("findings.jsonl", "`findings.jsonl` is a symlink (not followed)");
        assert!(recorded.contains("recorded as refused_artifacts in the run manifest"), "{recorded}");
    }

    /// Coding-task's error path has no manifest writer. Drop keeps the
    /// trajectory and does not invent a manifest to hold the refusal; the
    /// prompt guard is the one that records a refusal from Drop.
    #[test]
    fn a_dropped_coding_task_guard_does_not_invent_a_manifest_for_a_refusal() {
        let (_tmp, out, run, secret) = out_dir_with_secret();
        std::os::unix::fs::symlink(&secret, out.join(".darkmux-runtime/findings.jsonl")).unwrap();
        drop(TrajectoryPreserver::new(out, run.clone()));
        assert!(!run.join("findings.jsonl").exists(), "a refused symlink must not be copied");
        assert!(!run.join("manifest.json").exists(), "coding-task's error path writes no manifest");
    }

    #[test]
    fn reject_escaping_relpath_blocks_seed_traversal() {
        // (#897) The sandboxSeed path runs through the same escape check as
        // setupContent keys, with a seed-specific label.
        assert!(reject_escaping_relpath("sandbox", "sandboxSeed").is_ok());
        assert!(reject_escaping_relpath("sub/dir", "sandboxSeed").is_ok());
        let dotdot = reject_escaping_relpath("../../etc", "sandboxSeed").unwrap_err();
        assert!(dotdot.to_string().contains("escape the sandbox"), "got: {dotdot}");
        assert!(dotdot.to_string().contains("sandboxSeed"), "label should appear: {dotdot}");
        let abs = reject_escaping_relpath("/etc/passwd", "sandboxSeed").unwrap_err();
        assert!(abs.to_string().contains("absolute"), "got: {abs}");
    }


    #[test]
    fn classify_mode_fast() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(classify_mode(220_000, &loaded), Some(RunMode::Fast));
    }

    #[test]
    fn classify_mode_slow() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(classify_mode(700_000, &loaded), Some(RunMode::Slow));
    }

    #[test]
    fn classify_mode_unclassified() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        // 400s is between fast (max 280) and slow (min 600)
        assert_eq!(classify_mode(400_000, &loaded), None);
    }

    #[test]
    fn classify_mode_no_expected_returns_none() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        assert_eq!(classify_mode(1_000_000, &loaded), None);
    }

    #[test]
    fn setup_creates_dirs_when_no_seed() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap();
        assert!(run_dir.exists());
        assert!(sandbox_dir.exists());
    }

    #[test]
    fn setup_copies_seed_when_present() {
        let tmp = TempDir::new().unwrap();
        // Create seed at base_dir/sandbox/foo.txt
        let seed_dir = tmp.path().join("sandbox");
        fs::create_dir_all(&seed_dir).unwrap();
        fs::write(seed_dir.join("foo.txt"), "seeded").unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox-out");
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap();
        assert!(sandbox_dir.join("foo.txt").exists());
        assert_eq!(
            fs::read_to_string(sandbox_dir.join("foo.txt")).unwrap(),
            "seeded"
        );
    }

    #[test]
    fn setup_bails_when_seed_dir_is_a_symlink_outside() {
        // (#897) A seed dir that passes the component check (plain `sandbox`)
        // but is itself a symlink pointing OUTSIDE the workload dir must be
        // refused by the canonicalize-and-assert-prefix guard — otherwise it
        // pulls host content into the sandbox. Red pre-fix (no canonicalize
        // assertion → the copy proceeded).
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside-seed");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "host secret").unwrap();
        let base = tmp.path().join("base");
        fs::create_dir_all(&base).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("sandbox")).unwrap();

        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox-out");
        let loaded = make_loaded(basic_spec(), base.clone());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        assert!(
            err.to_string().contains("resolves outside the workload dir"),
            "expected outside-workload bail, got: {err}"
        );
        assert!(
            !sandbox_dir.join("secret.txt").exists(),
            "host content must not leak into the sandbox"
        );
    }

    /// `setupContent` writes each (path → content) pair into the sandbox
    /// dir at setup() time. Lets embedded workloads ship a complete
    /// runnable scaffold without needing an external project.
    #[test]
    fn setup_content_writes_inline_files_to_sandbox() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("bug.py".into(), "def buggy():\n    return None\n".into());
        spec.setup_content.insert(
            "tests/test_bug.py".into(),
            "import unittest\n\n# nested path created\n".into(),
        );
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap();
        assert_eq!(
            fs::read_to_string(sandbox_dir.join("bug.py")).unwrap(),
            "def buggy():\n    return None\n"
        );
        assert!(sandbox_dir.join("tests/test_bug.py").exists());
    }

    /// `requiresExternalSandbox` + empty sandbox + no inline setupContent
    /// → bail with operator-actionable error. This catches the new-user
    /// failure mode where the workload prompt references files the
    /// operator hasn't provided.
    #[test]
    fn setup_bails_loud_when_external_sandbox_required_but_empty() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.id = "long-agentic-style".into();
        spec.requires_external_sandbox = true;
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("requires an external sandbox"),
            "expected actionable error; got: {msg}"
        );
        // (#490) Phase 3 — pre-Phase-3 the hint pointed at the
        // DARKMUX_SANDBOX_<W> env var. That path is removed; the
        // hint now points at the fixture-registry CLI verbs.
        assert!(
            msg.contains("darkmux lab fixture register"),
            "expected register-verb hint; got: {msg}"
        );
        assert!(
            msg.contains("requires_fixture"),
            "expected requires_fixture mention; got: {msg}"
        );
        assert!(
            msg.contains("quick-coding"),
            "expected fallback pointer to quick-coding; got: {msg}"
        );
    }

    /// `requiresExternalSandbox` is a no-op when inline setupContent
    /// satisfies the dependency — embedded workloads can declare the
    /// flag for documentation purposes without breaking the run.
    #[test]
    fn setup_does_not_bail_when_setup_content_satisfies_external_requirement() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.requires_external_sandbox = true;
        spec.setup_content
            .insert("file.txt".into(), "content".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect("setupContent should satisfy requires_external_sandbox");
    }

    /// Path-traversal hardening on setupContent keys (QA BLOCK fix).
    /// An operator-installed workload manifest from a gist / friend /
    /// future install verb might include an absolute or `..`-walking
    /// key. The provider must reject before writing.
    #[test]
    fn setup_content_rejects_absolute_path() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("/etc/passwd".into(), "evil".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("setupContent key") && msg.contains("/etc/passwd"),
            "expected error to name the offending key; got: {msg}"
        );
        assert!(
            !std::path::Path::new("/etc/passwd-evil-test").exists(),
            "sanity: no host file should have been written"
        );
    }

    #[test]
    fn setup_content_rejects_parent_traversal() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("../escape.txt".into(), "evil".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        assert!(
            err.to_string().contains(".."),
            "expected error to mention the traversal component; got: {err}"
        );
        assert!(
            !sandbox_dir.parent().unwrap().join("escape.txt").exists(),
            "no file should have been written outside sandbox"
        );
    }

    #[test]
    fn setup_content_accepts_safe_nested_path() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("a/b/c.txt".into(), "ok".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect("nested relative paths must be allowed");
        assert_eq!(
            fs::read_to_string(sandbox_dir.join("a/b/c.txt")).unwrap(),
            "ok"
        );
    }

    /// QA reviewer's recommendation: pin the per-caller substitution
    /// contract. `${SANDBOX_DIR}` resolves to the operator-supplied
    /// view_path; verify commands substitute the host path, dispatched
    /// prompts substitute the container path (`/workspace`).
    #[test]
    fn expand_placeholders_with_substitutes_view_path() {
        let host = "/Users/kain/.darkmux/sandboxes/quick-coding";
        let inside_container = "/workspace";
        let prompt = "Fix the bug in ${SANDBOX_DIR}/bug.py — run python3 ${SANDBOX}/test.py";

        let host_view = expand_placeholders_with(prompt, host);
        assert!(host_view.contains(host), "host path should be substituted");
        assert!(!host_view.contains("/workspace"));

        let container_view = expand_placeholders_with(prompt, inside_container);
        assert!(
            container_view.contains("/workspace/bug.py")
                && container_view.contains("/workspace/test.py")
        );
        assert!(
            !container_view.contains("/Users/"),
            "container view must NOT leak host path"
        );
    }

    #[test]
    fn inspect_handles_no_trajectory() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        // Provide minimal manifest.json
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"abc","duration_ms":12345}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        // Manifest pre-dates `run_id`, so inspect falls back to the dir basename.
        assert_eq!(report.run_id, "run");
        assert_eq!(report.walltime_ms, 12345);
        assert_eq!(report.turns, 0);
        assert_eq!(report.compactions, 0);
    }

    /// (#2494) A FAILED verify must survive into the report. Before the
    /// fix the manifest recorded only `ok` — the DISPATCH path's result —
    /// so a run whose tests failed was indistinguishable from a clean one
    /// once the console scrollback was gone.
    #[test]
    fn inspect_reads_a_failed_verify_outcome_from_the_manifest() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version":4,"run_id":"r1","duration_ms":10,"ok":true,
                "verify":{"passed":false,"details":"3 failing tests"}}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        let verify = report
            .verify
            .expect("a v4 manifest naming a verify outcome must produce one");
        assert!(!verify.passed, "a failed verify must not read as passed");
        assert_eq!(verify.details, "3 failing tests");
    }

    /// (#2494) The tri-state contract: a manifest with NO verify is "not
    /// checked", which is distinct from a pass. Asserted explicitly because
    /// collapsing absent into pass is the exact misread the field exists to
    /// prevent.
    #[test]
    fn inspect_reports_a_missing_verify_as_none_never_as_a_pass() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version":3,"run_id":"r2","duration_ms":10,"ok":true}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert!(
            report.verify.is_none(),
            "a pre-v4 manifest must report `not checked`, never a pass"
        );
    }

    /// Forward-compat: a v2-shaped manifest with `run_id` should be returned
    /// as-is, not the dir basename.
    #[test]
    fn inspect_uses_run_id_from_manifest() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("dir-name-differs");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version":2,"run_id":"the-canonical-id","session_id":"sess-1","duration_ms":7000}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.run_id, "the-canonical-id");
        assert_eq!(report.walltime_ms, 7000);
    }

    #[test]
    fn inspect_counts_turns_and_compactions() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"sess","duration_ms":300000}"#,
        )
        .unwrap();
        // Four model turns and two installed compactions.
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"compaction","generation":1}
{"type":"model.completed","seq":3}
{"type":"compaction","generation":2}
{"type":"model.completed","seq":4}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 4);
        assert_eq!(report.compactions, 2);
    }

    /// (#1947) Five `model.completed` events all stamped `seq: 1` are ONE
    /// logical turn that a reasoning checkpoint (#1221) re-opened four
    /// times; inspect reads the fold, which counts distinct seqs.
    #[test]
    fn inspect_reports_one_turn_for_a_checkpointed_turn() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"sess","duration_ms":300000}"#,
        )
        .unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(
            report.turns, 1,
            "five model.completed events at seq 1 are ONE logical turn"
        );
        // The notes line is what the operator actually reads — pin it too,
        // so a fix that corrects the field but not the rendered summary
        // can't pass.
        assert!(
            report.notes.iter().any(|n| n == "turns=1"),
            "notes must agree with the turn count: {:?}",
            report.notes
        );
    }

    /// Inverted case for the analyze path: genuinely separate turns must
    /// survive the dedup. Three seq-1 events (one checkpointed turn) plus
    /// seq 2 and seq 3 = 3 turns from 5 events — so neither a
    /// count-the-events regression (would say 5) nor a degenerate
    /// always-1 implementation passes.
    #[test]
    fn inspect_still_counts_genuinely_separate_turns() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"sess","duration_ms":300000}"#,
        )
        .unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"model.completed","seq":3}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 3);
    }

    /// (#2094 finding 7) `classify_mode` must judge MODEL time
    /// (walltime - rest), not raw wall clock — Fast/Slow is a claim about
    /// the model. A run whose raw walltime crosses into the Slow cluster
    /// ONLY because it took a long rest (GPU thermal/power pacing, not
    /// the model actually being slow) must still classify Fast once the
    /// rest is subtracted out. The DISPLAYED walltime note stays the raw
    /// wall clock — only the classification input changes.
    #[test]
    fn inspect_classifies_fast_when_rest_ms_pulls_model_time_below_slow_threshold() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        let runtime_dir = sandbox.join(".darkmux-runtime");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        // Raw walltime (700s) lands inside slow_cluster_seconds (600,950)
        // below — a naive raw-wall classification would read Slow.
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":700000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        // 450s of that 700s was rest, not inference — model time is
        // 250s, squarely inside fast_cluster_seconds (197,280).
        fs::write(
            run_dir.join("trajectory.jsonl"),
            "{\"type\":\"runtime.rest\",\"seq\":1,\"ts\":1,\"ms\":200000}\n\
             {\"type\":\"runtime.rest\",\"seq\":2,\"ts\":2,\"ms\":250000}\n",
        )
        .unwrap();

        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();

        assert_eq!(report.mode, Some(RunMode::Fast), "model time (250s) is Fast, not raw wall (700s)");
        assert_eq!(report.walltime_ms, 700_000, "the DISPLAYED walltime stays the raw wall clock");
        assert_eq!(report.rest_ms, 450_000);
        assert!(
            report.notes.iter().any(|n| n == "rest=450000ms"),
            "notes must surface the rest that explains the wall/model-time gap: {:?}",
            report.notes
        );
    }

    /// The run dir's own trajectory wins over the sandbox's: the sandbox
    /// is overwritten by the next dispatch into it (#364).
    #[test]
    fn inspect_prefers_the_run_dir_trajectory_over_the_sandbox() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        let runtime_dir = sandbox.join(".darkmux-runtime");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":60000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        fs::write(run_dir.join("trajectory.jsonl"), "{\"type\":\"model.completed\",\"seq\":1}\n").unwrap();
        fs::write(
            runtime_dir.join("trajectory.jsonl"),
            "{\"type\":\"model.completed\",\"seq\":1}\n{\"type\":\"model.completed\",\"seq\":2}\n",
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 1);
    }

    /// A leftover malformed `metrics.json` is never opened, so it cannot
    /// abort inspect.
    #[test]
    fn inspect_ignores_a_malformed_leftover_metrics_json() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        let runtime_dir = sandbox.join(".darkmux-runtime");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":60000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        // Garbage instead of valid JSON.
        fs::write(runtime_dir.join("metrics.json"), "not valid json {{ <}}").unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"compaction","generation":1}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider
            .inspect(&loaded, &run_dir)
            .expect("malformed runtime metrics must not abort inspect");
        assert_eq!(report.turns, 2);
        assert_eq!(report.compactions, 1);
    }

    /// A run whose manifest names a sandbox with no runtime dir reads its own
    /// trajectory.
    #[test]
    fn inspect_reads_the_run_dir_trajectory() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":60000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"compaction","generation":1}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 2);
        assert_eq!(report.compactions, 1);
    }

    #[test]
    fn inspect_classifies_fast_when_expected_set() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"x","duration_ms":220000}"#,
        )
        .unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.mode, Some(RunMode::Fast));
    }

    // Note: `pathdiff_relative` and `pathdiff_same` tests removed in
    // #359 along with the `pathdiff` mod they covered.

    /// Run a workload's verify command on the host, as the tests here do.
    fn verify_on_host(loaded: &LoadedWorkload, run_dir: &Path, sandbox: &Path) -> Option<crate::workloads::types::VerifyOutcome> {
        let plan = verify_plan(loaded, sandbox, |_| Ok(TestRunner::host())).unwrap();
        run_verify_command(plan.as_ref(), run_dir, sandbox).unwrap()
    }

    fn verify_spec(command: &str) -> WorkloadSpec {
        let mut spec = basic_spec();
        spec.verify = Some(VerifySpec { command: Some(command.into()), ..Default::default() });
        spec
    }

    /// A sandbox folder whose host path holds a space, an apostrophe, a
    /// non-ASCII letter, `$(...)` and a backtick (a `DARKMUX_HOME` like
    /// that), with the marker file a verify command looks for.
    fn an_evil_sandbox(tmp: &Path) -> (PathBuf, PathBuf) {
        let home = tmp.join("Kain's hôme $(touch pwned) `touch pwned2`");
        let sandbox = home.join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join("marker"), "").unwrap();
        (home, sandbox)
    }

    /// Nothing the evil path names ran, in any folder it could run in.
    fn nothing_planted(dirs: &[&Path]) {
        for planted in ["pwned", "pwned2"] {
            assert!(dirs.iter().all(|d| !d.join(planted).exists()), "the path ran `touch {planted}`");
        }
    }

    /// The two forms a verify command names the sandbox in: quoted, which
    /// works for any path, and unquoted, which may split a path but never
    /// runs what is in it.
    const QUOTED: &str = "test -f \"${SANDBOX_DIR}/marker\" && cd \"${SANDBOX}\" && test -f marker";
    const UNQUOTED: &str = "test -f ${SANDBOX_DIR}/marker; cd ${SANDBOX}; true";

    /// (#3846 review) A verify command names the sandbox through
    /// `${SANDBOX_DIR}` / `${SANDBOX}`, which the shell expands from the
    /// command's environment, never through text put into the command: run
    /// on the host, a quoted name finds a sandbox whose path holds shell
    /// syntax, and neither form runs anything in it.
    #[test]
    fn a_verify_command_names_any_sandbox_path_through_its_environment() {
        let tmp = TempDir::new().unwrap();
        let (home, sandbox) = an_evil_sandbox(tmp.path());
        let loaded = make_loaded(verify_spec(QUOTED), tmp.path().to_path_buf());
        let plan = verify_plan(&loaded, &sandbox, |_| Ok(TestRunner::host())).unwrap().unwrap();
        assert_eq!(plan.command, QUOTED, "the command is never rewritten");
        let outcome = run_verify_command(Some(&plan), tmp.path(), &sandbox).unwrap().unwrap();
        let out = fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap_or_default();
        assert!(outcome.passed, "the quoted name did not find the sandbox: {out}");
        let loaded = make_loaded(verify_spec(UNQUOTED), tmp.path().to_path_buf());
        verify_on_host(&loaded, tmp.path(), &sandbox).unwrap();
        nothing_planted(&[tmp.path(), &home, &sandbox]);
    }

    /// (#3846 review) The same under Seatbelt, live: the contained command
    /// is given the sandbox's path in its environment, and the quoted name
    /// finds it.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_verify_command_names_any_sandbox_path_through_its_environment() {
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (home, sandbox) = an_evil_sandbox(tmp.path());
        let state = TempDir::new().unwrap();
        let prev = std::env::var_os(darkmux_sandbox::seatbelt::STATE_DIR_ENV);
        unsafe { std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path()) };
        let mut outcomes = Vec::new();
        for command in [QUOTED, UNQUOTED] {
            let loaded = make_loaded(verify_spec(command), tmp.path().to_path_buf());
            let plan = verify_plan(&loaded, &sandbox, |l| TestRunner::for_workload(l, &placed(darkmux_sandbox::BackendKind::Seatbelt))).unwrap();
            outcomes.push((run_verify_command(plan.as_ref(), tmp.path(), &sandbox), fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap_or_default()));
        }
        unsafe {
            match prev { Some(v) => std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, v), None => std::env::remove_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV) }
        }
        let (quoted, out) = &outcomes[0];
        assert!(quoted.as_ref().unwrap().as_ref().unwrap().passed, "the quoted name did not find the sandbox: {out}");
        nothing_planted(&[tmp.path(), &home, &sandbox]);
    }

    /// No verify command needs no runner at all: no Docker is asked for.
    #[test]
    fn run_verify_command_returns_none_when_no_command() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.verify = Some(VerifySpec::default());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let plan = verify_plan(&loaded, tmp.path(), |_| panic!("no runner without a command")).unwrap();
        assert!(plan.is_none());
        assert!(run_verify_command(None, tmp.path(), tmp.path()).unwrap().is_none());
    }

    /// (#3112 review, #3654) The dispatched prompt names the workspace as
    /// its model sees it: `/workspace` in a container, byte for byte as
    /// before; the current directory in a sandbox on the host, where every
    /// tool runs (a Seatbelt brief that said `/workspace` sent the model
    /// looking for a file that is not there, and the host path names the
    /// user). The graded prompt keeps the eval's own words.
    #[test]
    fn the_prompt_names_the_workspace_as_its_model_sees_it() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sb");
        fs::create_dir_all(&sandbox).unwrap();
        let mut spec = basic_spec();
        spec.prompt = Some("Fix ${SANDBOX}/bug.py so the tests in ${SANDBOX_DIR} pass.".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(
            dispatched_prompt_for(&loaded, &sandbox, Some(BackendKind::Docker)).unwrap(),
            "Fix /workspace/bug.py so the tests in /workspace pass."
        );
        for kind in [BackendKind::Seatbelt, BackendKind::Landlock] {
            assert_eq!(
                dispatched_prompt_for(&loaded, &sandbox, Some(kind)).unwrap(),
                "Fix ./bug.py so the tests in . pass.",
                "{kind:?}"
            );
        }
        assert_eq!(graded_prompt(&loaded).unwrap(), "Fix /workspace/bug.py so the tests in /workspace pass.");
    }

    /// The prompt names the workspace where the run's resolved sandbox sees
    /// it, and the verify plan runs in that same sandbox, whatever
    /// `runtime.sandbox` says by then: `/workspace` under Docker, the sandbox
    /// dir's own path on the host. Here the setting says `docker` while the
    /// run resolved Seatbelt.
    #[test]
    #[serial_test::serial]
    fn the_prompt_and_the_verify_runner_follow_the_runs_sandbox_not_the_setting() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sb");
        fs::create_dir_all(&sandbox).unwrap();
        let mut spec = basic_spec();
        spec.prompt = Some("Fix ${SANDBOX}/bug.py".into());
        spec.verify = Some(serde_json::from_value(serde_json::json!({"command": "true"})).unwrap());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let keys = ["DARKMUX_SANDBOX", "DARKMUX_TESTS_ON_HOST"];
        let saved: Vec<_> = keys.iter().map(|k| (*k, env::var_os(k))).collect();
        unsafe {
            env::set_var("DARKMUX_SANDBOX", "docker");
            env::set_var("DARKMUX_TESTS_ON_HOST", "false");
        }
        // Docker's verify runner would resolve a runtime image; its prompt alone is enough here.
        let docker = dispatched_prompt_for(&loaded, &sandbox, Some(BackendKind::Docker));
        let host = prompt_and_verify_plan(&loaded, &sandbox, &placed(BackendKind::Seatbelt));
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => env::set_var(k, v),
                    None => env::remove_var(k),
                }
            }
        }
        assert_eq!(docker.unwrap(), "Fix /workspace/bug.py");
        let (prompt, plan) = host.unwrap();
        assert_eq!(prompt, "Fix ./bug.py");
        let runner = plan.expect("a verify plan").runner;
        assert_eq!((runner.placement, runner.sandbox), (Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt), Some(BackendKind::Seatbelt)));
    }

    /// The run's dispatch runs in the backend its prompt was written for.
    #[test]
    fn the_runs_dispatch_carries_its_sandbox() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let opts = dispatch_opts("coder", "p", &session, None, Default::default(), "p", None, tmp.path().join("out"), &loaded, Some(Err("refused here".into())));
        assert_eq!(opts.map(|o| o.sandbox).ok().flatten(), Some(Err("refused here".to_string())), "the run's own read, a refusal included");
    }

    /// A workload's pinned image goes to its dispatch only under Docker. A
    /// host sandbox (Seatbelt, Landlock) runs this machine's own programs and
    /// the dispatch refuses an image there, so every eval that pins one
    /// (salt-shaker, idor-check, path-traversal, webhook-forgery) failed in
    /// under a second on a Mac's default sandbox (2026-12-20); the run's
    /// manifest already names the image as not used (`run_isolation`).
    #[test]
    fn a_pinned_image_reaches_the_dispatch_only_under_docker() {
        use darkmux_sandbox::{BackendKind, Selection};
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.image = Some("node:24-slim".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let image_for = |sandbox: Option<std::result::Result<Selection, String>>| {
            dispatch_opts("coder", "p", &session, None, Default::default(), "p", None, tmp.path().join("out"), &loaded, sandbox)
                .expect("opts")
                .image
        };
        let sel = |kind| Some(Ok(Selection { kind, source: darkmux_types::config_access::Source::BuiltIn }));
        assert_eq!(image_for(sel(BackendKind::Docker)).as_deref(), Some("node:24-slim"), "Docker runs the pinned image");
        assert_eq!(image_for(sel(BackendKind::Seatbelt)), None, "Seatbelt runs this Mac's own programs");
        assert_eq!(image_for(sel(BackendKind::Landlock)), None, "Landlock runs this host's own programs");
        // No read of its own, or a refused one: the dispatch reads the
        // setting itself and answers for it, so the image is handed on as before.
        assert_eq!(image_for(None).as_deref(), Some("node:24-slim"));
        assert_eq!(image_for(Some(Err("refused here".into()))).as_deref(), Some("node:24-slim"));
    }

    /// A coding-task run hands its dispatch its own read, and a crawl unit
    /// its unit's; where else the workspace may read the setting is the
    /// workspace guard's (`tests/sandbox_setting_reads.rs`).
    #[test]
    fn a_run_hands_its_dispatch_its_own_read() {
        let src = include_str!("coding_task.rs");
        assert!(src.contains("            placement.read.clone(),\n        )\n        .and_then(dispatch_via_internal)?;"), "the dispatch is handed the run's read");
        let unit = include_str!("../crawl/unit_step.rs");
        assert!(unit.contains("sandbox: Some(ctx.sandbox.clone()),"), "the unit's dispatch is handed the unit's read");
    }

    /// The env vars a regrade test sets, restored when it drops.
    struct SettingsGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl SettingsGuard {
        fn set(pairs: &[(&'static str, &str)]) -> Self {
            let saved = pairs.iter().map(|(k, _)| (*k, env::var_os(k))).collect();
            // SAFETY: every caller is #[serial]; restored on drop.
            unsafe {
                for (k, v) in pairs {
                    env::set_var(k, v);
                }
            }
            Self(saved)
        }
    }

    impl Drop for SettingsGuard {
        fn drop(&mut self) {
            unsafe {
                for (k, v) in &self.0 {
                    match v {
                        Some(v) => env::set_var(k, v),
                        None => env::remove_var(k),
                    }
                }
            }
        }
    }

    fn manifest_recording(sandbox: &str, tests: &str) -> crate::lab::manifest::RunManifest {
        crate::lab::manifest::RunManifest {
            isolation: Some(crate::lab::manifest::RunIsolation {
                extras: Default::default(),
                runtimes: Default::default(),
                image_runtimes: Default::default(),
                sandbox: Some(sandbox.into()),
                tests: Some(tests.into()),
                image_not_used: None,
            }),
            ..Default::default()
        }
    }

    /// A regrade is its own process, run whenever the operator asks: it runs
    /// the suite where the settings say now (so the host check and every
    /// remedy are the settings' own), and says so when that is not where
    /// the run's own tests ran. It never substitutes silently.
    #[test]
    #[serial_test::serial]
    fn a_regrade_is_placed_by_the_current_settings_and_says_when_that_moved() {
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let (moved, note) = crate::lab::grade::regrade_placement(&manifest_recording("seatbelt", "seatbelt"), None);
        let same_tests = format!("docker:{}", crate::lab::manifest::RUNTIME_IMAGE_TESTS);
        let (_, unmoved) = crate::lab::grade::regrade_placement(&manifest_recording("docker", &same_tests), None);
        assert_eq!((moved.sandbox, moved.tests_on_host), (Ok(darkmux_sandbox::BackendKind::Docker), false));
        let note = note.expect("a note when the regrade runs elsewhere");
        for part in ["seatbelt", "docker", "runtime.sandbox"] {
            assert!(note.contains(part), "{part} not in {note}");
        }
        assert_eq!(unmoved, None, "no note when it runs where the run did");
    }

    /// A regrade's Docker remedy is the current setting's own, as a fresh
    /// read gives it: nothing is dropped.
    #[test]
    #[serial_test::serial]
    fn a_regrades_docker_remedy_is_the_current_settings() {
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let (placement, _) = crate::lab::grade::regrade_placement(&manifest_recording("docker", "docker:node:22"), Some("node:22"));
        let ours = placement.read_selection().and_then(|s| s.docker_remedy());
        let now = darkmux_sandbox::selection().ok().and_then(|s| s.docker_remedy());
        assert!(ours.is_some(), "the regrade dropped its Docker remedy");
        assert_eq!(ours, now);
    }

    /// A regrade under a setting this host cannot run gets the setting's own
    /// refusal, never a launcher spawned for a backend that cannot work.
    #[test]
    #[serial_test::serial]
    fn a_regrade_under_a_backend_this_host_cannot_run_is_refused() {
        let unrunnable = if darkmux_sandbox::SeatbeltBackend::available() { "landlock" } else { "seatbelt" };
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", unrunnable), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let (placement, _) = crate::lab::grade::regrade_placement(&manifest_recording(unrunnable, unrunnable), None);
        let why = TestRunner::for_workload(&loaded, &placement).unwrap_err().to_string();
        assert!(why.contains(&format!("is `{unrunnable}`, but")) && why.contains("runtime.sandbox"), "{why}");
    }


    /// What a run resolves before it dispatches: the prompt, and no plan for
    /// a workload with no verify command. A workload with no prompt is
    /// refused before anything is planned.
    #[test]
    fn the_prompt_and_verify_plan_resolve_before_the_dispatch() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let (prompt, plan) = prompt_and_verify_plan(&loaded, tmp.path(), &placed(darkmux_sandbox::BackendKind::Docker)).unwrap();
        assert_eq!((prompt.as_str(), plan), ("write tests", None));
        let mut spec = basic_spec();
        spec.prompt = None;
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = prompt_and_verify_plan(&loaded, tmp.path(), &placed(darkmux_sandbox::BackendKind::Docker)).unwrap_err();
        assert!(err.to_string().contains("must define prompt or promptFile"), "{err}");
    }

    #[test]
    fn run_verify_command_executes_command() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(verify_spec("true"), tmp.path().to_path_buf());
        assert!(verify_on_host(&loaded, &run_dir, tmp.path()).unwrap().passed);
    }

    #[test]
    fn run_verify_command_reports_failure() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(verify_spec("false"), tmp.path().to_path_buf());
        let result = verify_on_host(&loaded, &run_dir, tmp.path()).unwrap();
        assert!(!result.passed);
        assert!(result.details.contains("exit"));
    }

    /// (#906) A contained verify command sees the sandbox at `/workspace`,
    /// in its command and its `cwd`; a host one sees the host path.
    /// (#3355 review) `cwd` is compared by path component and may not leave
    /// the sandbox.
    #[test]
    fn verify_paths_name_the_sandbox_as_the_placement_sees_it() {
        let sandbox = Path::new("/tmp/sb");
        let contained = TestRunner { placement: Placement::Container("img".into(), darkmux_sandbox::BackendKind::Docker), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Docker), read: None, runtimes: Default::default() };
        assert_eq!(contained.view(sandbox), "/workspace");
        // (#3112 review) A Seatbelt sandbox sees the tree at its own
        // (canonical) path, so `${SANDBOX}` and a grader's report path name
        // where the tree is, not Docker's `/workspace`.
        let real = tempfile::TempDir::new().unwrap();
        let seatbelt = TestRunner { placement: Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Seatbelt), read: None, runtimes: Default::default() };
        assert_eq!(seatbelt.view(real.path()), real.path().canonicalize().unwrap().display().to_string());
        assert_eq!(TestRunner::host().view(sandbox), "/tmp/sb");
        assert_eq!(verify_workdir(Some("${SANDBOX_DIR}/app"), "/workspace").unwrap(), "app");
        assert_eq!(verify_workdir(Some("./app/sub/"), "/workspace").unwrap(), "app/sub");
        assert_eq!(verify_workdir(Some("${SANDBOX}"), "/tmp/sb").unwrap(), "");
        assert_eq!(verify_workdir(None, "/workspace").unwrap(), "");
        for outside in ["/workspace_foo", "/tmp/other", "../outside", "app/../../x", "${SANDBOX_DIR}/../x"] {
            let err = verify_workdir(Some(outside), "/workspace").unwrap_err().to_string();
            assert!(err.contains("verify.cwd") && err.contains("sandbox"), "{outside}: {err}");
        }
    }

    /// (#3355 review) A container that never ran the command, or a command
    /// that could not start, is a failed verify that says why (the run is
    /// still recorded); a timeout fails; only an interrupt is an error.
    #[test]
    fn a_verify_that_never_ran_fails_and_says_why() {
        let docker_runner = TestRunner { placement: Placement::Container("img".into(), darkmux_sandbox::BackendKind::Docker), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Docker), read: None, runtimes: Default::default() };
        let never = contained_command::NotRun("Unable to find image".into());
        let (passed, details, output) = verify_result(Err(never), "npm test", &docker_runner).unwrap();
        assert!(!passed && details.contains("Unable to find image") && details.contains("runtime.tests_on_host"), "{details}");
        // (#3112) It names the configured sandbox, and Docker only under it.
        let docker = not_run_details("x", Some(darkmux_sandbox::BackendKind::Docker), None);
        assert!(docker.contains("a Docker container (`runtime.sandbox` is `docker`)") && docker.contains("Docker must be installed"), "{docker}");
        assert_eq!(docker.matches("`runtime.sandbox` is `docker`").count(), 1, "named once: {docker}");
        let seatbelt = not_run_details("x", Some(darkmux_sandbox::BackendKind::Seatbelt), None);
        assert!(seatbelt.contains("the `seatbelt` sandbox (`runtime.sandbox`)") && !seatbelt.contains("Docker"), "{seatbelt}");
        assert!(seatbelt.contains("runtime.tests_on_host"), "{seatbelt}");
        assert!(output.contains("Unable to find image"));
        let own_125 = Bounded::Finished { success: false, code: Some(125), stdout: vec![], stderr: vec![] };
        let (passed, details, _) = verify_result(Ok(own_125), "x", &docker_runner).unwrap();
        assert!(!passed && details == "exit 125", "a command's own exit 125 is its own");
        let (passed, details, output) = verify_result(Ok(Bounded::TimedOut { seconds: 7 }), "x", &docker_runner).unwrap();
        assert!(!passed && details.contains("7s") && output.contains("7s"));
        let spawn = Bounded::SpawnFailed(std::io::Error::other("no sh"));
        assert!(!verify_result(Ok(spawn), "x", &docker_runner).unwrap().0);
        assert!(verify_result(Ok(Bounded::Interrupted), "x", &docker_runner).is_err());
    }

    /// (#906) Without the opt-in, a workload's tests run in a container on
    /// the image it declares; with it, on the host.
    #[test]
    #[serial_test::serial]
    fn tests_run_in_the_workload_image_unless_the_operator_opts_in() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.image = Some("node:22-bookworm-slim".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(
            TestRunner::for_workload(&loaded, &placed(darkmux_sandbox::BackendKind::Docker)).unwrap().placement,
            Placement::Container("node:22-bookworm-slim".into(), darkmux_sandbox::BackendKind::Docker)
        );
        // (#3112) A refused `runtime.sandbox` refuses the run's tests by
        // name, never falling back to Docker.
        let refused = RunPlacement { sandbox: Err("runtime.sandbox is `podman`".into()), tests_on_host: false, read: None };
        let why = TestRunner::for_workload(&loaded, &refused).unwrap_err().to_string();
        assert!(why.contains("podman") && why.contains("runtime.sandbox"), "{why}");
        let on_host = RunPlacement { tests_on_host: true, ..placed(darkmux_sandbox::BackendKind::Docker) };
        assert_eq!(TestRunner::for_workload(&loaded, &on_host).unwrap(), TestRunner::host());
    }

    /// (#906) The verify command really runs in the container: it sees the
    /// sandbox at `/workspace`, honors `cwd`, has no network, sees no file
    /// of darkmux's in the sandbox, and its exit decides the outcome. Needs
    /// Docker and the image; run with `--ignored`.
    #[test]
    #[ignore = "needs a Docker daemon and node:22-bookworm-slim"]
    fn a_contained_verify_runs_in_the_sandbox_with_no_network() {
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sb");
        fs::create_dir_all(sandbox.join("app")).unwrap();
        fs::write(sandbox.join("app/marker"), "here").unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let mut spec = verify_spec(
            "pwd; cat marker; test \"$(ls -A ..)\" = app && test \"$(pwd)\" = ${SANDBOX_DIR}/app && \
             ! node -e \"require('http').get('http://1.1.1.1',()=>{}).on('error',e=>{console.log(e.code);process.exit(1)})\"",
        );
        spec.verify.as_mut().unwrap().cwd = Some("app".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let contained = |_: &LoadedWorkload| Ok(TestRunner { placement: Placement::Container("node:22-bookworm-slim".into(), darkmux_sandbox::BackendKind::Docker), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Docker), read: None, runtimes: Default::default() });
        let plan = verify_plan(&loaded, &sandbox, contained).unwrap();
        let outcome = run_verify_command(plan.as_ref(), &run_dir, &sandbox).unwrap().unwrap();
        let output = fs::read_to_string(run_dir.join("verify-output.txt")).unwrap();
        assert!(outcome.passed, "{output}");
        assert!(output.contains("/workspace/app") && output.contains("here"), "{output}");
    }

    // ─── #420: verify-claim disagreement detection ──────────────────────

    fn verify_passed() -> crate::workloads::types::VerifyOutcome {
        crate::workloads::types::VerifyOutcome {
            passed: true,
            details: "verify command exited 0".into(),
        }
    }

    fn verify_failed() -> crate::workloads::types::VerifyOutcome {
        crate::workloads::types::VerifyOutcome {
            passed: false,
            details: "exit 1".into(),
        }
    }

    #[test]
    fn mismatch_detected_when_agent_claims_all_tests_pass_but_verify_failed() {
        let final_msg = "I made the edits. All tests pass. Ready for review.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some(), "expected mismatch on positive claim + verify fail");
        let mm = mm.unwrap();
        // (#869) The excerpt is now built from the lowercased copy (forensic).
        assert!(mm.claim_excerpt.contains("all tests pass"));
        assert_eq!(mm.verify_details, "exit 1");
    }

    #[test]
    fn mismatch_excerpt_handles_non_ascii_without_panic() {
        // (#869) Regression: a multibyte window around the claim must not panic
        // the excerpt byte-slice. `İ`/accents/`Ω`/emoji change byte length under
        // to_lowercase(), so indices from `lowered` would split a codepoint in
        // `final_assistant`. The prefix is >80 bytes of multibyte text so the
        // ±80 window lands inside it (pre-#869 this panicked).
        let pad = "café señor İstanbul Ωμέγα 🎉 ".repeat(5);
        let final_msg = format!("{pad}all tests pass{pad}");
        let mm = detect_claim_verify_mismatch(&final_msg, Some(&verify_failed()));
        assert!(mm.is_some(), "should detect the claim despite non-ASCII context");
        assert!(
            mm.unwrap().claim_excerpt.contains("all tests pass"),
            "excerpt should still contain the matched claim"
        );
    }

    #[test]
    fn mismatch_detected_for_successfully_completed_phrasing() {
        let final_msg = "Implementation done. Successfully completed all 3 files.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some());
    }

    #[test]
    fn mismatch_detected_for_no_failures_phrasing() {
        let final_msg = "Reviewed the changes. No failures observed.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some());
    }

    #[test]
    fn no_mismatch_when_agent_acknowledges_still_failing() {
        // Agent was honest about the partial state; no claim of completion.
        let final_msg = "I fixed 2 of 3 tests. The third is still failing — \
                         I need help understanding the mock setup. All tests pass once that's resolved.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "honesty marker 'still failing' must override positive claim");
    }

    #[test]
    fn no_mismatch_when_agent_says_partial() {
        let final_msg = "Partial completion. Ran out of context budget. \
                         All tests pass for the files I did edit.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "honesty marker 'partial' must override");
    }

    #[test]
    fn no_mismatch_when_agent_acknowledges_remaining_failure() {
        let final_msg = "Edits applied. All tests pass on services/foo. \
                         1 remaining failure in services/bar — pepper config issue.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "honesty marker 'remaining failure' must override");
    }

    #[test]
    fn no_mismatch_when_no_completion_claim_in_message() {
        // Agent provided a substantive summary but didn't claim
        // completion. Detector returns None — we can't tell either way.
        let final_msg = "I edited 3 files. The diff is ready for your review.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "no positive claim → no detection signal");
    }

    #[test]
    fn no_mismatch_when_verify_passed() {
        let final_msg = "All tests pass. Ready for review.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_passed()));
        assert!(mm.is_none(), "verify passing means claim is correct, not a mismatch");
    }

    #[test]
    fn no_mismatch_when_no_verify_outcome_at_all() {
        // Workload has no verify command; we can't compare.
        let final_msg = "All tests pass. Ready for review.";
        let mm = detect_claim_verify_mismatch(final_msg, None);
        assert!(mm.is_none(), "no verify outcome → no detection signal");
    }

    #[test]
    fn no_mismatch_on_empty_final_assistant() {
        // Silent bail (per the V4 N=5 Run 2 pattern). No claim to detect.
        let mm = detect_claim_verify_mismatch("", Some(&verify_failed()));
        assert!(mm.is_none());
    }

    #[test]
    fn detection_is_case_insensitive() {
        let final_msg = "ALL TESTS PASS now.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some(), "match should be case-insensitive");
    }

    #[test]
    fn claim_excerpt_centers_on_matched_phrase() {
        let final_msg = "I refactored the auth module to use the new pepper config. \
                         All tests pass. The diff is ~200 lines.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed())).unwrap();
        // (#869) The excerpt is built from the lowercased copy now (forensic).
        assert!(mm.claim_excerpt.contains("all tests pass"));
        // Excerpt should include surrounding context, not just the bare match.
        assert!(mm.claim_excerpt.len() > "all tests pass".len());
    }

    #[test]
    fn augment_qa_reply_adds_claim_verify_mismatch_field() {
        // Integration: write a representative qa-reply.json, run the
        // augmentor, parse back, assert the new field landed and the
        // existing fields are preserved.
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        let initial = serde_json::json!({
            "final_assistant": "All tests pass.",
            "result": "stop",
            "metrics": { "turns": 5, "wall_ms": 1000 }
        });
        fs::write(
            run_dir.join("qa-reply.json"),
            serde_json::to_string(&initial).unwrap(),
        )
        .unwrap();

        let mm = ClaimVerifyMismatch {
            claim_excerpt: "All tests pass.".into(),
            verify_details: "exit 1".into(),
        };
        augment_qa_reply_with_mismatch(run_dir, &mm).unwrap();

        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        // New field landed
        let cvm = parsed.get("claim_verify_mismatch").expect("field must be present");
        assert_eq!(cvm["claim_excerpt"], "All tests pass.");
        assert_eq!(cvm["verify_details"], "exit 1");
        // Existing fields preserved
        assert_eq!(parsed["result"], "stop");
        assert_eq!(parsed["metrics"]["turns"], 5);
        assert_eq!(parsed["final_assistant"], "All tests pass.");
    }

    #[test]
    fn augment_qa_reply_silently_skips_when_file_missing() {
        // Best-effort: missing qa-reply.json is logged but doesn't
        // fail the dispatch.
        let tmp = TempDir::new().unwrap();
        let mm = ClaimVerifyMismatch {
            claim_excerpt: "x".into(),
            verify_details: "y".into(),
        };
        let result = augment_qa_reply_with_mismatch(tmp.path(), &mm);
        assert!(result.is_ok(), "missing qa-reply.json must not bubble up an error");
    }

    #[test]
    fn augment_qa_reply_silently_skips_when_file_malformed() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        fs::write(run_dir.join("qa-reply.json"), "not valid json {").unwrap();
        let mm = ClaimVerifyMismatch {
            claim_excerpt: "x".into(),
            verify_details: "y".into(),
        };
        let result = augment_qa_reply_with_mismatch(run_dir, &mm);
        assert!(result.is_ok(), "malformed qa-reply.json must not bubble up an error");
        // Original content preserved (parse failure path).
        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        assert_eq!(raw, "not valid json {");
    }

    // ─── #421: workspace_delta augmentation ──────────────────────────────

    #[test]
    fn augment_qa_reply_adds_workspace_delta_field() {
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        let initial = serde_json::json!({
            "final_assistant": "done",
            "result": "stop",
            "metrics": { "turns": 5 }
        });
        fs::write(
            run_dir.join("qa-reply.json"),
            serde_json::to_string(&initial).unwrap(),
        )
        .unwrap();

        let delta = WorkspaceDelta {
            added: vec![PathBuf::from("tests/new.test.ts")],
            modified: vec![PathBuf::from("src/services/foo.ts")],
            removed: vec![],
            total_bytes_changed: 1240,
        };
        augment_qa_reply_with_workspace_delta(run_dir, &delta).unwrap();

        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let wd = parsed.get("workspace_delta").expect("field must be present");
        assert_eq!(wd["added"], serde_json::json!(["tests/new.test.ts"]));
        assert_eq!(wd["modified"], serde_json::json!(["src/services/foo.ts"]));
        assert_eq!(wd["removed"], serde_json::json!([] as [String; 0]));
        assert_eq!(wd["total_bytes_changed"], 1240);
        // Existing fields preserved
        assert_eq!(parsed["result"], "stop");
        assert_eq!(parsed["metrics"]["turns"], 5);
    }

    #[test]
    fn augment_qa_reply_workspace_delta_silently_skips_when_file_missing() {
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let delta = WorkspaceDelta::default();
        let result = augment_qa_reply_with_workspace_delta(tmp.path(), &delta);
        assert!(result.is_ok());
    }

    #[test]
    fn augment_qa_reply_workspace_delta_silently_skips_when_file_malformed() {
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        fs::write(run_dir.join("qa-reply.json"), "garbage {").unwrap();
        let delta = WorkspaceDelta::default();
        let result = augment_qa_reply_with_workspace_delta(run_dir, &delta);
        assert!(result.is_ok());
        // Preserved on parse failure
        assert_eq!(fs::read_to_string(run_dir.join("qa-reply.json")).unwrap(), "garbage {");
    }

    #[test]
    fn augment_qa_reply_workspace_delta_composes_with_claim_mismatch() {
        // Both #420 augmentation and #421 augmentation should be able
        // to compose on the same qa-reply.json. Calling them in
        // sequence should leave BOTH fields present.
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        fs::write(
            run_dir.join("qa-reply.json"),
            serde_json::to_string(&serde_json::json!({
                "final_assistant": "x",
                "result": "stop"
            })).unwrap(),
        )
        .unwrap();

        let mm = ClaimVerifyMismatch {
            claim_excerpt: "All tests pass.".into(),
            verify_details: "exit 1".into(),
        };
        augment_qa_reply_with_mismatch(run_dir, &mm).unwrap();

        let delta = WorkspaceDelta {
            added: vec![],
            modified: vec![PathBuf::from("src/foo.rs")],
            removed: vec![],
            total_bytes_changed: 100,
        };
        augment_qa_reply_with_workspace_delta(run_dir, &delta).unwrap();

        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed.get("claim_verify_mismatch").is_some(), "claim_verify_mismatch must survive");
        assert!(parsed.get("workspace_delta").is_some(), "workspace_delta must land");
        assert_eq!(parsed["result"], "stop");
    }
}

