//! Internal runtime dispatch path.
//!
//! Routes a `darkmux dispatch <role>` invocation to the
//! `darkmux-runtime` docker container. Per-dispatch container, mounted
//! workspace, structured output collected from stdout.
//!
//! The ONLY dispatch path as of 2.0 (#1405 removed the legacy shell-out
//! runtime and its `--runtime` opt-in flag).
//!
//! No `--workdir` symlink injection (workspace is a fresh tempdir per
//! dispatch); no model pin enforcement (probes whatever LMStudio currently
//! has loaded via `crew::select`, a different mechanism than the retired
//! `role-model-pins.json` table).
//!
//! See `runtime/` for the container image this dispatches to.

use crate::dispatch::DispatchResult;
use darkmux_flow::payload::{
    BatteryPauseUnsupportedPayload, BoundRef, CheckpointVerdict, DetectorArea, DetectorKind, DetectorSeverity,
    DispatchCheckpointPayload, DispatchCompactionPayload, DispatchDegeneracyWarningPayload, DispatchEndPayload,
    DispatchFeedbackPayload, DispatchHeartbeatPayload, DispatchReasoningPayload, DispatchRestPayload, DispatchStartPayload,
    DispatchToolPayload, DispatchTurnPayload, DispatchWorkdirGitUnavailablePayload, EjectFailure, WorkdirGitMount, EjectedModel, GitCheckout,
    GitdirKind, HostWindow, Knob, KnobSource, KnobValue, LmsRole, MetricWindow, ResultClass, RuntimeBounds, StreamPhase,
    TelemetryCompactionPayload, TelemetryContextPayload, TelemetryDetectorPayload, TelemetryLmsPayload, TelemetryRuntimePayload,
    StoppedServer, ThermalStopUnresolvedPayload, ThermalTier5EjectFailedPayload, ThermalTier5EjectPayload, ToolOutcome, TurnUsage, UsagePayload,
};
use crate::dispatch::DispatchOpts;
use darkmux_types::execution_id::ExecutionId;
use darkmux_types::session_id::SessionId;
use darkmux_types::shell::quote as shell_quote;
use crate::loader::load_roles;
use anyhow::{anyhow, bail, Context, Result};
use darkmux_profiles::engine;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use darkmux_sandbox::{Access, Limits, Mount, Network, SandboxPolicy};

/// The host watchdog's structured-timeout marker prefix (#363), prepended
/// to `stderr` when the inactivity timer fires. A public constant (rather
/// than a literal duplicated at each detection call site) so any other
/// consumer of a `DispatchResult` — the crawl's `dispatch.unit` step kind's
/// `interpret_dispatch_result` is the first (#1959 merge-gate finding 9) —
/// can detect the same event without re-deriving or hand-copying this
/// string.
pub const INACTIVITY_TIMEOUT_MARKER: &str = "darkmux dispatch: INACTIVITY TIMEOUT";

/// Local Docker image tag for the internal runtime, built from
/// `runtime/Dockerfile` at the root of a source checkout
/// ([`crate::runtime_image::rebuild_command`] spells the command). Preferred
/// when present AND its version label matches this darkmux (#2923); an
/// unlabeled or mismatched one is skipped for the version-pinned GHCR image.
/// Resolution lives in [`crate::runtime_image`].
pub use crate::runtime_image::RUNTIME_IMAGE;

// (#839) Docker security hardening constants. The container runs untrusted LLM
// output (the agent's bash tool), so Docker is the boundary — drop all Linux
// capabilities, forbid privilege escalation, limit PIDs and memory.
/// Drop ALL Linux capabilities — the runtime needs none for its job
/// (HTTP calls to LMStudio, file reads/writes via bind mounts).
pub const DOCKER_CAP_DROP: &str = darkmux_sandbox::docker::CAP_DROP;
/// Prevent newpriv inside the container — even if a capability is
/// granted, the kernel blocks setuid/setgid/binary-sUID tricks.
pub const DOCKER_SECURITY_OPT: &str = darkmux_sandbox::docker::SECURITY_OPT;
/// Per-container PID limit — prevents fork-bomb style resource exhaustion
/// inside the container. 512 is a sane default for an LLM agent loop.
pub const DOCKER_PIDS_LIMIT: u64 = 512;
/// TODO (#839): Run the container as non-root (`--user 1000:1000`).
/// This requires verifying that the workspace bind-mount and injected
/// runtime binary are readable/executable by uid 1000:gid 1000 inside
/// the target image. Not yet shipped because per-image uid/gid mapping
/// is unpredictable — follow-up: add `--user` once verified safe.
///
/// The version-pinned GHCR runtime-image ref for THIS binary. Pins to the
/// darkmux crate version so a `brew upgrade` pulls the matching image and a
/// skewed binary/image pair never runs (#759). Public so `darkmux doctor` can
/// show the exact ref it would pull.
pub fn ghcr_runtime_image() -> String {
    crate::runtime_image::pinned_runtime_image(env!("CARGO_PKG_VERSION"))
}

/// True if `tag` is one of darkmux's own runtime images: the local
/// `darkmux-runtime` repository under ANY tag (`darkmux-runtime:4.0-rc`, #2923)
/// or any GHCR-published tag. Such images have the runtime binary baked in, so
/// they run directly with NO `--image` injection, after their version label is
/// checked against this darkmux. An operator-supplied `--image` (e.g.
/// `rust:slim`) is everything else → injection.
fn is_darkmux_runtime_image(tag: &str) -> bool {
    crate::runtime_image::is_darkmux_runtime_ref(tag)
}

/// The two effects image resolution needs: inspecting, and pulling.
type ImageSeams<'a> = (&'a dyn crate::runtime_image::ImageInspector, &'a dyn Fn(&str) -> Result<()>);

/// `docker pull` the version-pinned GHCR runtime image (#759), anonymously and
/// bounded (`runtime_image::pull_public_image`, #3419). Bails with an
/// actionable message (network / build-locally) on failure.
#[cfg_attr(test, allow(dead_code))]
fn pull_runtime_image(image: &str) -> Result<()> {
    use crate::runtime_image::{pull_public_image, PULL_TIMEOUT};
    eprintln!(
        "darkmux dispatch: pulling the version-pinned runtime image `{image}` from GHCR (one-time, #759; up to {}s)…",
        PULL_TIMEOUT.as_secs()
    );
    pull_public_image(image, PULL_TIMEOUT).map_err(|e| {
        anyhow::anyhow!(
            "failed to pull the runtime image `{image}` from GHCR: {e}\n\
             Options:\n  \
             - Check the network, and pull it from a logged-in shell: `docker pull {image}`, OR\n  \
             - Build it locally from the root of a darkmux {version} source checkout:\n      \
             {build}",
            version = env!("CARGO_PKG_VERSION"),
            build = crate::runtime_image::rebuild_command(RUNTIME_IMAGE, env!("CARGO_PKG_VERSION")),
        )
    })
}

/// Resolve + ensure a darkmux runtime image built for THIS darkmux is present
/// (#2923): a local `darkmux-runtime:latest` only when its version label
/// matches, else the version-pinned GHCR image, pulled on demand (#759).
/// `explicit` is an operator-named darkmux runtime image (`--image
/// darkmux-runtime:4.0-rc`), checked the same way and refused on mismatch.
/// Returns the ref to use. The caller has already confirmed the Docker daemon
/// is reachable.
fn ensure_darkmux_image_present(
    explicit: Option<&str>,
) -> Result<crate::runtime_image::ResolvedImage> {
    #[cfg(not(test))]
    use crate::runtime_image::DockerImageInspector;
    use crate::runtime_image::{host_dev_build, resolve_default_image, resolve_explicit_image};
    let host = env!("CARGO_PKG_VERSION");
    // This crate's own unit tests drive `dispatch()` end to end by the
    // hundred and must never reach the host's Docker (or pull from GHCR):
    // under `cfg(test)` the SAME resolver runs against a fixed image store
    // holding one matching `:latest`. The resolver's decisions are unit-tested
    // in `runtime_image`; the wired binary is tested with a fake `docker` on
    // PATH (`tests/cli.rs`). Release builds only ever see `DockerImageInspector`.
    #[cfg(test)]
    let (inspector, pull): ImageSeams = (
        &crate::runtime_image::UnitTestMatchingLatest,
        &|image| bail!("unit tests never pull `{image}`"),
    );
    #[cfg(not(test))]
    let (inspector, pull): ImageSeams = (&DockerImageInspector::default(), &pull_runtime_image);
    match explicit {
        Some(image) => resolve_explicit_image(inspector, image, host, pull),
        None => resolve_default_image(
            inspector,
            host,
            host_dev_build().as_deref(),
            pull,
            &emit_preflight_warning_once,
        ),
    }
}


/// `sha256:0123456789ab…` → `sha256:0123456789ab`, for a one-line notice.
fn short_image_id(id: &str) -> &str {
    let end = id.find(':').map_or(0, |i| i + 1) + 12;
    id.get(..end).unwrap_or(id)
}

/// Add the two host→container bind mounts to the docker run command:
/// the agent's `/workspace` and the runtime's out-of-band bookkeeping
/// dir at `/darkmux-out`. Both mount-point literals are duplicated here
/// (not shared from the runtime crate) by necessity — the runtime is
/// built INTO the Docker image, not linked against this crate, so the
/// `/darkmux-out` literal MUST be kept in sync with
/// `runtime::trajectory::RUNTIME_OUT_BASE` by hand.
///
/// Extracted from the docker-spawn site so the mount-translation rule is
/// unit-testable without spawning a container (same rationale as
/// `apply_compaction_flags`).
/// `read_only` appends `:ro` to the workspace bind (#1959 packet 2) — the
/// out-dir mount is NEVER read-only regardless of `read_only`, since the
/// runtime writes its own bookkeeping (trajectory, findings) there.
pub(crate) fn volume_mounts(workspace: &Path, host_out: &Path, read_only: bool) -> [Mount; 2] {
    let access = if read_only { Access::ReadOnly } else { Access::ReadWrite };
    [
        Mount { host: workspace.to_path_buf(), at: "/workspace".to_string(), access },
        Mount { host: host_out.to_path_buf(), at: "/darkmux-out".to_string(), access: Access::ReadWrite },
    ]
}

/// (#3461) A `--workdir` checkout's own `.git`, read-only, bound after (so
/// over) the read-write workspace mount at the same path inside it.
pub(crate) fn workdir_git_read_only_mount(git_dir: Option<&Path>) -> Option<Mount> {
    git_dir.map(|git| Mount { host: git.to_path_buf(), at: "/workspace/.git".to_string(), access: Access::ReadOnly })
}

/// One checkout whose `.git` points outside the workdir, as the
/// `dispatch.workdir_git_unavailable` record names it.
fn git_checkout(workdir: &Path, found: &darkmux_types::workdir::SplitGitdir, kind: darkmux_sandbox::BackendKind) -> GitCheckout {
    GitCheckout {
        checkout: found.checkout.display().to_string(),
        gitdir_target: found.target.display().to_string(),
        kind: match found.kind {
            darkmux_types::workdir::GitdirPointerKind::Worktree => GitdirKind::Worktree,
            darkmux_types::workdir::GitdirPointerKind::Submodule => GitdirKind::Submodule,
            darkmux_types::workdir::GitdirPointerKind::Separate => GitdirKind::Separate,
        },
        superproject: found.superproject.as_ref().map(|p| p.display().to_string()),
        container_path: seen_path_for(Some(kind), workdir, &found.checkout),
    }
}

/// (#2294, #3112 review) The path a split-gitdir checkout is seen at in a
/// `kind` sandbox, so both the operator warning and the model-facing note
/// name a path the reader can actually see: beneath where the sandbox sees
/// the workdir (`/workspace` in a container, so a checkout AT the workdir
/// is `/workspace` and one level under it `/workspace/<child>`; the
/// workdir's own host path in a sandbox on the host).
pub(crate) fn seen_path_for(kind: Option<darkmux_sandbox::BackendKind>, workdir: &Path, checkout: &Path) -> String {
    let root = darkmux_sandbox::seen_at(kind, workdir, "/workspace");
    match checkout.strip_prefix(workdir) {
        Ok(rel) if rel.as_os_str().is_empty() => root,
        Ok(rel) => format!("{root}/{}", rel.display()),
        // Not under the workdir (shouldn't happen — `find_split_gitdirs`
        // only ever returns the workdir or a child of it) — name the host
        // path rather than inventing a container path.
        Err(_) => checkout.display().to_string(),
    }
}

/// (#3654) The path a split-gitdir checkout is named by in model-facing
/// text: [`seen_path_for`] in a container (unchanged), and in a sandbox on
/// the host the checkout under the current directory (`.` for the workdir
/// itself), never its host path.
pub(crate) fn model_path_for(kind: Option<darkmux_sandbox::BackendKind>, workdir: &Path, checkout: &Path) -> String {
    let root = crate::mission_config::workspace_paths::model_root(kind, workdir);
    if root != "/workspace" {
        return match checkout.strip_prefix(workdir) {
            Ok(rel) if !rel.as_os_str().is_empty() => format!("{root}/{}", rel.display()),
            _ => root.to_string(),
        };
    }
    seen_path_for(kind, workdir, checkout)
}

/// (#2294) The per-checkout remedy sentence. Three shapes, three remedies
/// (this is why the message isn't one string): a WORKTREE's gitdir is a
/// sibling tree, so the fix is to dispatch against a plain clone; a
/// SUBMODULE's gitdir is usually a RELATIVE path into the superproject, so
/// the fix is to dispatch against the superproject root, where that same
/// pointer resolves inside the mount and git works normally; a
/// `--separate-git-dir` checkout has NEITHER, so its remedy stays neutral
/// rather than naming a main checkout that does not exist. Telling a
/// submodule operator to "use the main checkout" — which the
/// pre-#2294-review message did, because it assumed every pointer file was
/// a worktree — points away from the one thing that works.
fn split_gitdir_remedy(found: &darkmux_types::workdir::SplitGitdir) -> String {
    use darkmux_types::workdir::GitdirPointerKind;
    match found.kind {
        GitdirPointerKind::Worktree => {
            "If the role needs git here, point the workdir at a plain clone or the main checkout \
             instead."
                .to_string()
        }
        GitdirPointerKind::Submodule => match &found.superproject {
            Some(sp) => format!(
                "Point the workdir at the SUPERPROJECT ROOT {} instead — the pointer then \
                 resolves inside the mounted workspace and git works normally.",
                sp.display()
            ),
            None => "Point the workdir at the superproject root instead — the pointer then \
                     resolves inside the mounted workspace and git works normally."
                .to_string(),
        },
        GitdirPointerKind::Separate => {
            "This checkout's git directory was placed outside its own tree (the shape \
             `--separate-git-dir` writes), so there is no main checkout or superproject to fall \
             back to. If the role needs git here, dispatch against a checkout whose `.git` is an \
             ordinary directory inside the workdir."
                .to_string()
        }
    }
}

/// The human name for a pointer kind, as it appears in the warning.
fn split_gitdir_kind_label(kind: darkmux_types::workdir::GitdirPointerKind) -> &'static str {
    use darkmux_types::workdir::GitdirPointerKind;
    match kind {
        GitdirPointerKind::Worktree => "a git WORKTREE, not an ordinary checkout",
        GitdirPointerKind::Submodule => "a git SUBMODULE checkout, not a standalone repository",
        GitdirPointerKind::Separate => {
            "a checkout whose git directory was placed elsewhere (`--separate-git-dir`)"
        }
    }
}

/// (#2294) Build the operator-facing preflight warning for a workdir that
/// holds one or more checkouts whose git directory lives outside what gets
/// bind-mounted — see the call site in `dispatch()` for the full tradeoff
/// writeup. `workdir` is the operator-typed path (named verbatim so the
/// operator recognizes their own value).
///
/// ONE message for ALL hits, never one message per hit: the crawl's unit
/// dispatch passes the shared `tree/` root as the workdir for every source
/// (see [`darkmux_types::workdir::find_split_gitdirs`]), so a multi-source
/// crawl would otherwise repeat this whole block once per sibling on top of
/// once per unit.
///
/// Returns an empty string for an empty slice — callers guard on that, and
/// an empty warning is a bug rather than a silent no-op.
pub(crate) fn split_gitdir_warning(
    workdir: &Path,
    found: &[darkmux_types::workdir::SplitGitdir],
    kind: darkmux_sandbox::BackendKind,
) -> String {
    match found {
        [] => String::new(),
        [one] => {
            let where_it_is = if one.checkout == workdir {
                format!("workdir {} is", workdir.display())
            } else {
                format!(
                    "workdir {} contains, at {},",
                    workdir.display(),
                    one.checkout.display()
                )
            };
            format!(
                "darkmux dispatch: WARNING — {} {}. Its `.git` is a pointer file naming {}, which \
                 sits outside the mounted workspace and is therefore never mounted into the \
                 container. git commands run inside this dispatch (`git status`, `git diff`, \
                 `git log`, `git show`, …) fail there with `fatal: not a git repository`. The \
                 dispatch still runs — the workspace's own files are fully mounted, and the \
                 role's system prompt is told up front that git is unavailable in {}. {}",
                where_it_is,
                split_gitdir_kind_label(one.kind),
                one.target.display(),
                seen_path_for(Some(kind), workdir, &one.checkout),
                split_gitdir_remedy(one),
            )
        }
        many => {
            let mut msg = format!(
                "darkmux dispatch: WARNING — workdir {} contains {} checkouts whose git \
                 directories sit outside the mounted workspace and are therefore never mounted \
                 into the container. git commands run inside this dispatch (`git status`, \
                 `git diff`, `git log`, `git show`, …) fail in each of them with `fatal: not a \
                 git repository`. The dispatch still runs — the workspace's own files are fully \
                 mounted, and the role's system prompt is told up front that git is unavailable \
                 in each of the paths below. Any other directory under the workdir is \
                 unaffected.",
                workdir.display(),
                many.len(),
            );
            for f in many {
                msg.push_str(&format!(
                    "\n  - {} — {}; `.git` points at {}; mounted at {}. {}",
                    f.checkout.display(),
                    split_gitdir_kind_label(f.kind),
                    f.target.display(),
                    seen_path_for(Some(kind), workdir, &f.checkout),
                    split_gitdir_remedy(f),
                ));
            }
            msg
        }
    }
}

/// (#2294) The block appended to the role's system prompt when the
/// workdir's git directory isn't mounted.
///
/// Warning the OPERATOR is not by itself a fix: on the paths that produce
/// this defect the operator has no available action (`coder_phase` creates
/// the worktree itself; the crawl mounts its own materialized tree root),
/// and the MODEL is what burns turns retrying git. The runtime's
/// consecutive-failure detector keys on `(tool, args)`, so `git status`,
/// `git diff` and `git log` are three distinct signatures that never reach
/// its threshold — nothing brakes. Telling the model up front is what stops
/// the retries.
///
/// Written to AI conventions per `CLAUDE.md`: "the workspace", "your
/// tools", literal command names, imperative verbs — no darkmux-internal
/// vocabulary, and it says what to do rather than why.
///
/// **Both call sites are pinned by a test.** The WARNING's —
/// `dispatch_warns_at_the_call_site_for_a_real_worktree_workdir` drives the
/// real `dispatch()` with a real worktree workdir and asserts the message
/// came out of the injectable warning sink. This note's —
/// `dispatch_appends_the_no_git_note_at_the_call_site` drives the real
/// `dispatch()` far enough to assemble the system prompt (a real built-in
/// role out of a temp `DARKMUX_HOME`, then a `config_path` naming a
/// registry file that does not exist, so the dispatch bails at model
/// resolution, which runs AFTER prompt assembly) and asserts the note
/// through [`capture_assembled_system_prompt`]. Deleting either call site
/// reds its own test.
pub(crate) fn with_workspace_notes(
    system_prompt: String,
    workdir: Option<&Path>,
    found: &[darkmux_types::workdir::SplitGitdir],
    kind: darkmux_sandbox::BackendKind,
) -> String {
    match workdir {
        Some(workdir) if !found.is_empty() => {
            let paths: Vec<String> = found
                .iter()
                .map(|f| model_path_for(Some(kind), workdir, &f.checkout))
                .collect();
            format!(
                "{}\n\n{}",
                system_prompt.trim_end(),
                no_git_system_prompt_note(&paths)
            )
        }
        _ => system_prompt,
    }
}

/// The note text itself. See [`with_workspace_notes`].
///
/// **Every imperative is scoped to the named paths**, and the closing
/// sentence says other directories may differ. The first draft opened
/// path-scoped ("Git is not available in `<path>`") and then went global
/// ("Do not run git, … Read and search the files directly with your
/// tools"), which is wrong whenever the workspace holds more than the one
/// broken checkout — the live shape on the author's own machine is a
/// workdir with no `.git` holding an ordinary clone next to seven
/// worktrees, where git works perfectly in the clone and the model would
/// have been told to stop using it there too.
pub(crate) fn no_git_system_prompt_note(container_paths: &[String]) -> String {
    let (opening, these) = match container_paths {
        [one] => (format!("Git is not available in {one}."), "that directory"),
        many => (
            format!(
                "Git is not available in these directories: {}.",
                many.join(", ")
            ),
            "those directories",
        ),
    };
    format!(
        "<workspace-note>\n{opening} `git status`, `git diff`, `git log`, `git show` and every \
         other git command fail in {these} with `fatal: not a git repository`. Do not run git in \
         {these}, do not retry it there with different arguments, and do not try to install or \
         repair it. Read and search the files in {these} directly with your tools, and when you \
         need to show a change you made there, quote the file content itself rather than \
         producing a diff. This applies only to the paths named above — git may work normally in \
         any other directory.\n</workspace-note>"
    )
}

// (#2294) Where the preflight workdir warning goes. Production writes to
// stderr; a test swaps in a capture buffer so the CALL SITE inside
// `dispatch()` is pinned by a test, not only the message builder.
#[cfg(test)]
thread_local! {
    static PREFLIGHT_WARN_CAPTURE: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn emit_preflight_warning(msg: &str) {
    #[cfg(test)]
    {
        let captured = PREFLIGHT_WARN_CAPTURE.with(|c| match c.borrow_mut().as_mut() {
            Some(buf) => {
                buf.push(msg.to_string());
                true
            }
            None => false,
        });
        if captured {
            return;
        }
    }
    eprintln!("{msg}");
}

/// Run `f` with `emit_preflight_warning` redirected into a buffer, and
/// return what it collected. Test-only; thread-local, so it captures only
/// what the calling thread emits.
#[cfg(test)]
pub(crate) fn capture_preflight_warnings(f: impl FnOnce()) -> Vec<String> {
    PREFLIGHT_WARN_CAPTURE.with(|c| *c.borrow_mut() = Some(Vec::new()));
    f();
    PREFLIGHT_WARN_CAPTURE
        .with(|c| c.borrow_mut().take())
        .unwrap_or_default()
}

/// (#2294) Warn ONCE per process for any given message.
///
/// The preflight runs per DISPATCH, and a crawl grows one task per unit —
/// a few hundred units against the same materialized `tree/` root would
/// otherwise print the same multi-line block a few hundred times, which
/// buries every other line of the run's output. The flow record is
/// deliberately NOT deduplicated: it is session-scoped, and "why did THIS
/// session burn turns on git?" has to be answerable from that session's
/// own records.
///
/// Keyed on the message text, so a second workdir with a genuinely
/// different shape still warns. The tradeoff is that a long-lived process
/// (the serve daemon, a mission launcher) shows a repeat of the identical
/// warning only once for its whole lifetime.
fn emit_preflight_warning_once(msg: &str) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    let first = match seen.lock() {
        Ok(mut set) => set.insert(msg.to_string()),
        // A poisoned lock must not silence a diagnostic — warn.
        Err(_) => true,
    };
    if first {
        emit_preflight_warning(msg);
    }
}

// (#2294) Where the ASSEMBLED system prompt goes, so the note's call site
// inside `dispatch()` is pinned by a test rather than only its builder.
// A no-op in production (the whole body is `#[cfg(test)]`); the same shape
// as `emit_preflight_warning`'s capture above.
#[cfg(test)]
thread_local! {
    static SYSTEM_PROMPT_CAPTURE: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn capture_assembled_system_prompt(prompt: &str) {
    #[cfg(test)]
    SYSTEM_PROMPT_CAPTURE.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            buf.push(prompt.to_string());
        }
    });
    #[cfg(not(test))]
    let _ = prompt;
}

/// Run `f` with `capture_assembled_system_prompt` recording into a buffer,
/// and return what it collected. Test-only; thread-local.
#[cfg(test)]
pub(crate) fn capture_system_prompts(f: impl FnOnce()) -> Vec<String> {
    SYSTEM_PROMPT_CAPTURE.with(|c| *c.borrow_mut() = Some(Vec::new()));
    f();
    SYSTEM_PROMPT_CAPTURE
        .with(|c| c.borrow_mut().take())
        .unwrap_or_default()
}

/// (#2295) Bind-mount each briefed mod's `attachments/` READ-ONLY at
/// `/darkmux-mods/<key>/attachments`, so a role handed a mod block can read
/// the files that block names. `mounts` is `(host dir, container dir)` pairs
/// from `brief_refs::mod_attachment_mounts`, which drops a mod with no
/// attachments directory entirely — docker would otherwise CREATE an empty one
/// on the host, inside the operator's mod store.
///
/// The container path comes from `mods::attachments_container_dir`, the same
/// one `mods::brief_block` names in the text handed to the model: one
/// constant, both sides. `:ro` because a mod is a record of a moment someone
/// proposed a change — the container reads it and never writes it back.
///
/// Extracted from the docker-spawn site for the same reason as
/// `volume_mounts`: the mount rule is unit-testable without a container.
pub(crate) fn mod_attachment_mounts(mounts: &[(PathBuf, String)]) -> Vec<Mount> {
    mounts
        .iter()
        .map(|(host, container)| Mount { host: host.clone(), at: container.clone(), access: Access::ReadOnly })
        .collect()
}

/// (#3654) A sandbox on the host's [`crate::mods::MODS_ENV`]: the mod store
/// the briefed mods' attachments sit in (each mount is
/// `<store>/<key>/attachments`), or nothing when no mod is attached.
fn mod_store_env(mounts: &[(PathBuf, String)]) -> Option<(String, String)> {
    let store = mounts.first()?.0.parent()?.parent()?;
    Some((crate::mods::MODS_ENV.to_string(), store.display().to_string()))
}

/// (#386) Filename the host writes the user message into (under `host_out`), and
/// the matching container path the runtime reads it from via `--prompt-file`.
/// Keeps a substantial brief off the `docker run` argv (ARG_MAX + `ps`).
/// NOTE: `PROMPT_FILE_CONTAINER_PATH` embeds the `/darkmux-out` mount literal
/// from `volume_mounts` above — if that mount point ever changes, this
/// (and the `RUNTIME_OUT_BASE` sync the mount comment names) must change too.
pub(crate) const PROMPT_FILE_NAME: &str = ".prompt.txt";
const PROMPT_FILE_CONTAINER_PATH: &str = "/darkmux-out/.prompt.txt";

/// Where a container sees the out-dir ([`volume_mounts`]); the in-sandbox
/// paths under it are rebased on where the backend places it.
const OUT_DIR_CONTAINER_PATH: &str = "/darkmux-out";

/// (#2114 finding 3) Container-relative path to a resumed dispatch's
/// checkpoint. `runtime/src/checkpoint.rs` writes checkpoints ONLY at
/// `<out_dir>/checkpoint.json` — the `/darkmux-out` mount, NEVER
/// `<workspace>/.darkmux` (that mount is `:ro` for crawl-kind dispatches,
/// #1959, and even when writable is the operator's own repo tree — either
/// EROFS's every write or leaves an untracked file in the operator's
/// checkout). Unlike `PROMPT_FILE_CONTAINER_PATH` above, THIS one is not
/// yet self-sufficient: `host_out` (below) is a FRESH tempdir per
/// dispatch, so a resumed dispatch needs the host to point its NEW
/// dispatch's out-dir mount at the PRIOR dispatch's `host_out`, not a
/// fresh one — that host-side plumbing is part of the still-unwired
/// `--resume` CLI flag (#2110/#2109 are the natural callers; see
/// `resume_checkpoint`'s own doc below). NOTE: like
/// `PROMPT_FILE_CONTAINER_PATH`, this embeds the `/darkmux-out` mount
/// literal from `volume_mounts` — if that mount point ever changes,
/// this must change too.
const RESUME_CHECKPOINT_CONTAINER_PATH: &str = "/darkmux-out/checkpoint.json";

/// (F7) A resume refusal, already prefixed `darkmux dispatch: RESUME ...` and
/// naming what to do. Wrapping it in more context (a step's name, a flag's)
/// stacks internal prefixes in front of the one clear one, so
/// [`with_step_context`] leaves it bare.
#[derive(Debug)]
pub(crate) struct ResumeRefusal(pub(crate) String);

impl std::fmt::Display for ResumeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ResumeRefusal {}

/// A [`ResumeRefusal`] as an `anyhow::Error` (the `anyhow!` form).
macro_rules! resume_refusal {
    ($($arg:tt)*) => {
        anyhow::Error::new(ResumeRefusal(format!($($arg)*)))
    };
}

/// A [`ResumeRefusal`] returned from the enclosing fn (the `bail!` form).
macro_rules! bail_resume {
    ($($arg:tt)*) => {
        return Err(resume_refusal!($($arg)*))
    };
}

/// Add a step's name to an error, except to a [`ResumeRefusal`], which
/// already says everything the operator needs and reads worse with a prefix.
pub(crate) fn with_step_context(e: anyhow::Error, context: impl FnOnce() -> String) -> anyhow::Error {
    if e.chain().any(|c| c.is::<ResumeRefusal>()) {
        e
    } else {
        e.context(context())
    }
}

/// (#2114 follow-up) Checkpoint filename `runtime/src/checkpoint.rs` writes
/// under a dispatch's `host_out` (see `RESUME_CHECKPOINT_CONTAINER_PATH`'s
/// own doc for the container-side mount path). Named once here so
/// `stage_resume_checkpoint` and its tests don't hand-duplicate the literal.
/// `pub` (not `pub(crate)`) so the crawl's per-unit resume (#2303)
/// planner — a different crate — can probe `<out_dir>/checkpoint.json`
/// without re-typing the literal.
pub const CHECKPOINT_FILENAME: &str = "checkpoint.json";

/// (#2162) The no-`--workdir` auto-tempdir path `dispatch()` will mount as
/// `workspace` — computed WITHOUT creating it, so a `--resume-from`
/// checkpoint can be validated ahead of the residency and filesystem work:
/// no model load, no eviction, no directory materialization, no
/// `dispatch.start` flow record. NOT "before any side effect" — two
/// things still run earlier in `dispatch()` and are unaffected by this
/// hoist: the remote-endpoint fork
/// (which early-returns through `dispatch_unmanaged`, a real HTTP call and a
/// real token spend, so on that path this gate is never reached at all —
/// #2561), and `check_docker_preflight` (a `docker pull` of the runtime
/// image on a cold cache; every production call site passes
/// `skip_preflight: false`, so it is live on real dispatches).
///
/// `dispatch()` calls this once, early (before model selection), and reuses
/// the returned path both for that early validation and for the actual
/// `create_dir_exclusive_unique_0700` call at workspace-resolution time —
/// one place decides the name, so the two can't drift apart.
///
/// **Collision semantics, and the direction of error.** The `--workdir`
/// case is exact: `validate_workdir` canonicalized the path above,
/// workspace resolution reuses that same canonical `PathBuf`, and nothing
/// creates it — the path validated is the path mounted. The no-`--workdir`
/// case is not exact. This name is a `<role_id>-<unix_micros>` wall-clock
/// derivation (the same naming `resolve_host_out`'s `None` branch uses),
/// and on a collision `create_dir_exclusive_unique_0700` falls through to a
/// suffixed name rather than reusing the occupied one — see its doc for why
/// that fallback exists — so the dispatch would mount a path the resume
/// gate never saw.
///
/// That is a NEW inversion introduced by #2162, not a pre-existing gap.
/// Before the hoist the gate ran AFTER the exclusive create and was handed
/// the REAL, post-suffix `workspace`: a collision made the two paths
/// mismatch and the resume was REFUSED. Now the gate is handed the
/// pre-suffix intended name, so a collision PASSES and the dispatch mounts
/// a freshly created empty directory that is not the tree the checkpoint
/// was recorded against. For a consent-style gate, erring toward accepting
/// is the wrong direction, and the hoist also WIDENS the derive-to-create
/// window from microseconds to the whole of model selection — minutes, when
/// a model has to load.
///
/// It is left as-is regardless, because the branch is unreachable: a
/// no-`--workdir` resume can never succeed at all, collision or not. The
/// gate compares this dispatch's workspace path against the `workspace`
/// string the PRIOR run stamped into its own host-only origin record, and
/// that prior auto-tempdir carries the PRIOR run's `unix_micros` — never
/// this one's — so every no-`--workdir` resume ends in RESUME WORKSPACE
/// MISMATCH. `--resume-from` is therefore usable only alongside `--workdir`,
/// which is the exact case. Revisit if the auto-tempdir path ever gains a
/// way to name a prior run's workspace.
///
/// (#2585 review history) Was briefly widened to `pub(crate)` so
/// `dispatch_as_crew_of_one`'s own pre-mint checkpoint hoist could call
/// this directly and derive the identical intended-workspace name. #2614's
/// review moved that gate into `StepKind::resume_precheck` (consulted by
/// `scheduler::run_step_graph`, which never needs this workdir-dependent
/// name — see that method's own doc on why the workdir check stays out of
/// the scheduler entirely) and deleted the CLI wrapper's hoist, so this is
/// private again: `dispatch()` above is its only caller.
fn auto_workspace_path(role_id: &str, unix_micros: u128) -> PathBuf {
    std::env::temp_dir().join(format!("darkmux-dispatch-{role_id}-{unix_micros}"))
}

/// (#2614 review) The WORKDIR-INDEPENDENT half of
/// [`validate_resume_checkpoint`] — existence, JSON shape, schema version,
/// and role match. Everything this function checks is knowable from
/// `resume_from` and `expected_role_id` ALONE, with no dependency on the
/// dispatch's resolved workspace — which is exactly what makes it safe to
/// call from `StepKind::resume_precheck`, ahead of `plan_waves`/
/// `ensure_wave_loaded`, for EVERY caller of `run_step_graph` (see that
/// method's own doc for why a workdir-DEPENDENT check must never be hoisted
/// there). `validate_resume_checkpoint` below calls this first, then adds
/// the workspace/mount-mode checks that DO need the resolved workspace —
/// splitting the function changes nothing about what a full
/// `dispatch_internal::dispatch` call validates or in what order; it only
/// gives the workdir-independent half a name a workdir-independent caller
/// can reach on its own.
///
/// Returns the checkpoint's raw (already read, already schema-checked)
/// file contents, same as `validate_resume_checkpoint` — a caller that
/// only needs THIS half and never proceeds to stage the checkpoint (the
/// scheduler precheck) can simply discard it.
pub(crate) fn validate_resume_checkpoint_content(
    resume_from: &Path,
    expected_role_id: &str,
) -> Result<String> {
    let src = resume_from.join(CHECKPOINT_FILENAME);
    // (#2869) `resume_from` is a prior dispatch's out-dir, which that
    // dispatch's model could write. Read the checkpoint with no-follow and
    // regular-file-only, so a planted `checkpoint.json -> <host file>` is
    // refused here rather than read and staged into the new container.
    let read = crate::contained_file::read_contained_to_string(
        resume_from,
        Path::new(CHECKPOINT_FILENAME),
        crate::contained_file::DEFAULT_MAX_BYTES,
    );
    if let Err(e @ crate::contained_file::ContainedFileError::Refused(_)) = &read {
        bail_resume!(
            "darkmux dispatch: RESUME CHECKPOINT REFUSED: {} was {e}; darkmux reads a \
             checkpoint only as a regular file inside --resume-from {}",
            src.display(),
            resume_from.display()
        );
    }
    if matches!(read, Err(crate::contained_file::ContainedFileError::NotFound)) {
        bail_resume!(
            "darkmux dispatch: RESUME CHECKPOINT NOT FOUND — expected {} to \
             exist (no checkpoint.json under --resume-from {}); this \
             dispatch cannot resume. darkmux never silently starts a \
             dispatch fresh under a name that looked like a resume — pass \
             a --resume-from dir that actually has a checkpoint, or drop \
             --resume-from to start fresh on purpose.",
            src.display(),
            resume_from.display()
        );
    }
    let contents = read
        .with_context(|| format!("reading resume checkpoint at {}", src.display()))?;
    let value: serde_json::Value = serde_json::from_str(&contents).map_err(|e| {
        resume_refusal!(
            "darkmux dispatch: RESUME CHECKPOINT INVALID — {} is not valid \
             JSON ({e}); refusing to resume from a file that isn't a real \
             checkpoint",
            src.display()
        )
    })?;
    let obj = value.as_object().ok_or_else(|| {
        resume_refusal!(
            "darkmux dispatch: RESUME CHECKPOINT INVALID — {} does not \
             parse as a darkmux checkpoint (top level is not a JSON \
             object)",
            src.display()
        )
    })?;
    let schema_version = obj.get("schema_version").and_then(|v| v.as_u64());
    if schema_version.is_none() {
        bail_resume!(
            "darkmux dispatch: RESUME CHECKPOINT INVALID — {} does not \
             parse as a darkmux checkpoint (missing or non-numeric \
             `schema_version`)",
            src.display()
        );
    }
    // (CONSIDER 6, security audit) A stale pre-v3 checkpoint (no `role_id`
    // field at all — written by a runtime that predates this fix) gets its
    // own honest message here, BEFORE the role check below would otherwise
    // misreport it as `role_id: "<missing>"` — an honest version gap is not
    // a role mismatch.
    if schema_version.is_some_and(|v| v < 3) {
        bail_resume!(
            "darkmux dispatch: RESUME CHECKPOINT STALE SCHEMA — {} has \
             schema_version={} (this darkmux build writes/expects >= 3); \
             it predates the role_id field this resume gate needs and \
             cannot be safely resumed — start fresh instead.",
            src.display(),
            schema_version.unwrap_or(0)
        );
    }
    if !obj.get("messages").is_some_and(|v| v.is_array()) {
        bail_resume!(
            "darkmux dispatch: RESUME CHECKPOINT INVALID — {} does not \
             parse as a darkmux checkpoint (missing or non-array \
             `messages`)",
            src.display()
        );
    }
    // (Security audit, #2114 resume follow-up) Refuse a resume whose
    // recorded role differs from the resuming role — see this fn's own
    // doc for the threat this closes (and does NOT close). A missing/
    // non-string `role_id` on a schema_version >= 3 checkpoint is ALSO
    // refused (never treated as "no role, so anything matches") — every
    // checkpoint a fixed runtime writes stamps one; its absence on a v3+
    // file means something that didn't come from a genuine
    // write_checkpoint call at all.
    let checkpoint_role_id = obj.get("role_id").and_then(|v| v.as_str());
    if checkpoint_role_id != Some(expected_role_id) {
        bail_resume!(
            "darkmux dispatch: RESUME CHECKPOINT ROLE MISMATCH — {} was written for role `{}`, \
             but this dispatch is running as role `{expected_role_id}`; refusing to resume a \
             checkpoint under a different role (it may be more permissive than the one it was \
             recorded under)",
            src.display(),
            checkpoint_role_id.unwrap_or("<missing>")
        );
    }
    Ok(contents)
}

/// (#2114 follow-up / #2162) `DispatchOpts::resume_from`'s host-side
/// validation. This is what refuses an invalid resume — the checkpoint-
/// carrying `--resume` argv flag has existed since #2114 finding 3, but
/// nothing constructed a `DockerRunConfig` with `resume_checkpoint: true`
/// until this landed.
///
/// **#2162: called early, before model selection.** Before #2162, this
/// validation ran only as part of a single `stage_resume_checkpoint` call
/// positioned AFTER model selection and AFTER the workspace/`host_out`
/// dirs were created — so a resume that was always going to be refused
/// had already paid for a full LMStudio residency reconcile (evict + load)
/// and materialized a workspace dir first. `dispatch()` now calls this
/// function immediately after `--workdir` validation: a refused resume now
/// fails with no model load, no eviction, no directory materialization and
/// no `dispatch.start` flow record. It is NOT the first thing `dispatch()`
/// does — the remote-endpoint early return
/// and the Docker preflight both still precede it; `auto_workspace_path`'s
/// own doc names each and what it costs. It does
/// everything the checkpoint gate needs to do EXCEPT the final copy into
/// the fresh dispatch's `host_out` — that step needs `host_out` to exist,
/// which isn't true yet this early — so it returns the checkpoint's raw
/// (already read, already validated) file contents; the caller lands them
/// once `host_out` exists via [`write_staged_resume_checkpoint`], with no
/// second read/reparse and nothing able to change under the checkpoint in
/// between. Never reuses `resume_from` as the mount source directly either
/// way: this dispatch is a NEW run record with its own trajectory, and
/// `resume_from` stays untouched as forensic evidence (matches the
/// "host_out is never cleaned, even on error" contract — see
/// `AutoWorkspaceCleanup`'s own doc for the sibling `workspace` cleanup
/// this does NOT extend to).
///
/// Deliberately does NOT deserialize into `runtime::checkpoint::RunCheckpoint`
/// — `runtime/` is a separate crate, built into the Docker image and NOT
/// linked against this one (same boundary `volume_mounts`'s doc
/// describes for the duplicated `/darkmux-out` literal), so this crate has
/// no access to that type. Instead this does a light schema sanity check
/// (object shape, numeric `schema_version`, array `messages`) — enough to
/// catch "not a checkpoint at all" (empty file, truncated write, some
/// unrelated JSON) before the container ever spawns. The runtime remains
/// the one authority on schema-version *compatibility*
/// (`checkpoint::read_checkpoint` exits the container 2 on a real
/// version mismatch); this function only rules out "not a checkpoint".
///
/// Fails LOUD — a distinctly-worded, greppable error — on anything short
/// of a valid checkpoint. Never silently starts the dispatch fresh under
/// a name that looked like a resume.
///
/// **What this closes, and what it does NOT (security audit, #2114 resume
/// follow-up — read this before trusting a resume):** this function and
/// `checkpoint::validate_for_resume` (runtime-side) together refuse a
/// CROSS-ROLE or CROSS-PROMPT resume — a checkpoint written under a
/// different role, a different system prompt, or a workspace this
/// dispatch would mount more permissively than the run that wrote it.
/// They do **NOT** defend against a SAME-ROLE forgery: a resume replays
/// the checkpoint's `pending_tool_calls` verbatim (name checked against
/// this run's tool allowlist, but the ARGUMENTS are never validated), and
/// restores every prior assistant/tool message from the file with zero
/// validation at all. `/darkmux-out` stays read-write even when
/// `/workspace` is `:ro` (crawl-kind dispatches), so a prompt-injected
/// model can still get a same-role checkpoint's tool arguments — or its
/// non-pending history — to say whatever it wants, and a later
/// `--resume-from` under the SAME role replays it. Checkpoint integrity
/// (making the file itself untamperable by the model it's checkpointing)
/// is a follow-up: the real fix is uid separation between the runtime
/// process and the tool-executing processes inside the container, so a
/// tool call can never write the runtime's own checkpoint file. Until
/// that lands, `--resume-from` is an operator-explicit action on a
/// same-role run the operator trusts, not a boundary against a
/// compromised one — see `--resume-from`'s own CLI help.
///
/// (Security audit, #2114 resume follow-up) `expected_role_id` is the
/// role THIS dispatch is about to run as (`opts.role_id`). The checkpoint
/// schema (v3+) carries a `role_id` field the runtime stamps on every
/// write; refused HERE, before the container even spawns, when it
/// doesn't match. A schema version below 3 (no `role_id` field at all —
/// written by a pre-fix runtime) is refused with a STALE-SCHEMA message
/// rather than read as `role_id: "<missing>"`, which would otherwise
/// misreport an honest version gap as a role mismatch.
///
/// `expected_workspace`/`expected_workspace_read_only` close the mount-mode
/// escalation the audit also found live: a checkpoint written under a
/// READ-ONLY workspace (a crawl-kind unit, `:ro` so the model can't touch
/// the tree it's scanning) resumed under a READ-WRITE mount would hand a
/// prompt-injected model write access it never had. The host has no
/// free way to know the ORIGINAL run's mount mode from `resume_from`
/// alone, so `write_resume_origin_meta` stamps it into every dispatch's
/// OWN host-only origin record at creation time ([`resume_origin_path`]); this
/// reads it back from beside `resume_from` and refuses — never guesses — when it's
/// missing, unparseable, names a different workspace path, or would
/// upgrade a read-only origin to read-write. `dispatch()` passes
/// `intended_workspace` here (the NOT-YET-CREATED path `workspace`
/// resolution will materialize a moment later) rather than the real,
/// already-mounted `workspace` the pre-#2162 call site passed. That is an
/// exact match in the `--workdir` case; in the no-`--workdir` case it
/// INVERTS the direction of error on a name collision (the old call site
/// refused, this one accepts) — a NEW behavior in #2162, not a pre-existing
/// one, and unreachable because a no-`--workdir` resume cannot match its
/// origin's workspace regardless. `auto_workspace_path`'s own doc spells
/// out both cases; read it before changing what is passed here.
pub(crate) fn validate_resume_checkpoint(
    resume_from: &Path,
    expected_role_id: &str,
    expected_workspace: &Path,
    expected_workspace_read_only: bool,
) -> Result<String> {
    let contents = validate_resume_checkpoint_content(resume_from, expected_role_id)?;
    let src = resume_from.join(CHECKPOINT_FILENAME);
    // (Security audit, #2114 resume follow-up) Workspace mount-mode + path
    // gate — see this fn's own doc for the escalation this closes.
    let origin_path = resume_origin_path(resume_from);
    let origin_contents = read_resume_origin(resume_from).map_err(|e| {
        resume_refusal!(
            "darkmux dispatch: RESUME ORIGIN UNKNOWN: could not read the host-only origin \
             record {} ({e}); this host has no record of the workspace mount mode/path the \
             checkpoint at {} was written under (a run from before 5.0 kept it inside the \
             model-writable out-dir, which darkmux no longer trusts), so it refuses to \
             guess. Start the dispatch fresh instead of resuming it",
            origin_path.display(),
            src.display()
        )
    })?;
    let origin: serde_json::Value = serde_json::from_str(&origin_contents).map_err(|e| {
        resume_refusal!(
            "darkmux dispatch: RESUME ORIGIN UNKNOWN — {} is not valid JSON ({e}); refusing to \
             resume without a trustworthy record of the original workspace mount",
            origin_path.display()
        )
    })?;
    if let Some(file_version) = darkmux_types::data_version::newer(&origin, RESUME_ORIGIN_SCHEMA_VERSION) {
        bail_resume!(
            "darkmux dispatch: RESUME ORIGIN NEWER: {}: {}",
            origin_path.display(),
            darkmux_types::data_version::newer_refusal("resume origin", &file_version, RESUME_ORIGIN_SCHEMA_VERSION)
        );
    }
    let origin_workspace = origin.get("workspace").and_then(|v| v.as_str());
    let origin_read_only = origin.get("workspace_read_only").and_then(|v| v.as_bool());
    let (Some(origin_workspace), Some(origin_read_only)) = (origin_workspace, origin_read_only)
    else {
        bail_resume!(
            "darkmux dispatch: RESUME ORIGIN UNKNOWN — {} is missing `workspace` or \
             `workspace_read_only`; refusing to resume without a trustworthy record of the \
             original mount",
            origin_path.display()
        );
    };
    let expected_workspace_str = expected_workspace.display().to_string();
    if origin_workspace != expected_workspace_str {
        bail_resume!(
            "darkmux dispatch: RESUME WORKSPACE MISMATCH — the checkpoint at {} was written \
             against workspace `{origin_workspace}`, but this dispatch's workspace is \
             `{expected_workspace_str}`; refusing to resume against a different tree",
            src.display()
        );
    }
    if origin_read_only && !expected_workspace_read_only {
        bail_resume!(
            "darkmux dispatch: RESUME WORKSPACE MOUNT ESCALATION — the checkpoint at {} was \
             written with a READ-ONLY workspace mount, but this dispatch would mount \
             `{expected_workspace_str}` READ-WRITE; refusing to grant a resumed dispatch write \
             access the run that wrote the checkpoint never had",
            src.display()
        );
    }
    Ok(contents)
}

/// (#2162 hoist) The staging half of what used to be a single
/// `stage_resume_checkpoint` call — writes an ALREADY-VALIDATED checkpoint
/// (the string [`validate_resume_checkpoint`] returned) into `new_host_out`.
/// Never call this on unvalidated content; it does no schema/role/workspace
/// checking of its own. Split out purely so `dispatch()` can run the real
/// validation before model selection and the workspace/`host_out` dirs
/// exist, then land the file once `new_host_out` is actually there.
pub(crate) fn write_staged_resume_checkpoint(contents: &str, new_host_out: &Path) -> Result<()> {
    let dest = new_host_out.join(CHECKPOINT_FILENAME);
    fs::write(&dest, contents)
        .with_context(|| format!("writing staged resume checkpoint to {}", dest.display()))
}

/// Full path of the host-only resume-origin record for `out_dir`: BESIDE the
/// out-dir (`<out-dir>.resume_origin.json`, in its parent), never inside it.
/// The out-dir is bind-mounted read-write at `/darkmux-out`, so a record
/// inside it is model-writable and a model could flip `workspace_read_only`
/// to talk the resume gate (and the operator-facing resume hint) into a
/// read-write mount (#2972). Nothing reads the old in-out-dir
/// `resume_origin.json`: a checkpoint with no sibling record is refused for
/// resume. The ONE place the path is derived is
/// `darkmux_types::paths::resume_origin_record_path`; the writer and every
/// reader go through this wrapper.
pub(crate) fn resume_origin_path(out_dir: &Path) -> PathBuf {
    darkmux_types::paths::resume_origin_record_path(out_dir)
        .unwrap_or_else(|| out_dir.join(darkmux_types::paths::RESUME_ORIGIN_SUFFIX))
}

/// Read the host-only resume-origin record: no-follow, size-capped, and
/// refused unless the current user owns it (the parent may be a shared temp
/// dir another local user can write to).
fn read_resume_origin(out_dir: &Path) -> std::result::Result<String, crate::contained_file::ContainedFileError> {
    read_resume_origin_owned_by(out_dir, current_euid())
}

#[cfg(unix)]
fn current_euid() -> Option<u32> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    Some(unsafe { libc::geteuid() })
}

#[cfg(not(unix))]
fn current_euid() -> Option<u32> {
    None
}

/// [`read_resume_origin`] with the expected owner injected (tests cannot
/// chown a file to another uid without privilege). `None` skips the check.
fn read_resume_origin_owned_by(
    out_dir: &Path,
    owner: Option<u32>,
) -> std::result::Result<String, crate::contained_file::ContainedFileError> {
    use crate::contained_file::ContainedFileError;
    use std::io::Read;
    let path = resume_origin_path(out_dir);
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(ContainedFileError::NotFound);
    };
    let mut file = crate::contained_file::open_contained(parent, Path::new(name))?;
    #[cfg(unix)]
    if let Some(want) = owner {
        use std::os::unix::fs::MetadataExt;
        let have = file.metadata()?.uid();
        if have != want {
            return Err(ContainedFileError::Refused(format!(
                "`{}` is owned by uid {have}, not uid {want}; not a record this user wrote",
                path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = owner;
    let cap = crate::contained_file::SMALL_FILE_MAX_BYTES;
    if file.metadata()?.len() > cap {
        return Err(ContainedFileError::Refused(format!("`{}` exceeds the {cap}-byte read cap", path.display())));
    }
    let mut body = String::new();
    (&mut file)
        .take(cap + 1)
        .read_to_string(&mut body)
        .map_err(ContainedFileError::Io)?;
    if body.len() as u64 > cap {
        return Err(ContainedFileError::Refused(format!("`{}` exceeds the {cap}-byte read cap", path.display())));
    }
    Ok(body)
}

/// Write `bytes` at `path` without following a symlink planted there: an
/// exclusive (`O_EXCL`, mode 0600) temp file beside it, then a rename, which
/// replaces whatever is at `path` (a stale record or a planted symlink)
/// rather than writing through it.
fn write_private_no_follow(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = opts.open(&tmp).and_then(|mut f| f.write_all(bytes)).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Refusals decided from the assembled container config, before docker runs:
/// the image reference, and (#2972) that no mount can reach the host-only
/// resume record.
fn preflight_docker_config(config: &DockerRunConfig) -> Result<()> {
    validate_image_ref(&config.image)?;
    refuse_origin_record_in_mounts(config)
}

/// (#2972) The structural guarantee: the host-only record must not sit
/// inside anything the container mounts (workspace, out-dir, mod attachments,
/// cache, injected runtime binary), or the record is model-writable again.
/// `Err` names the record and the mount that would expose it.
pub(crate) fn refuse_origin_record_in_mounts(config: &DockerRunConfig) -> Result<()> {
    let mut mounts: Vec<(&str, &Path)> = vec![("workspace", &config.workspace), ("out-dir", &config.host_out)];
    mounts.extend(config.mod_attachment_mounts.iter().map(|(p, _)| ("mod attachment", p.as_path())));
    if let Some(cache) = &config.cache_dir {
        mounts.push(("cache", cache));
    }
    if let (true, Some(bin)) = (config.inject, &config.runtime_binary) {
        mounts.push(("injected runtime binary", bin));
    }
    origin_record_exposed_by(&config.host_out, &mounts)
}

fn origin_record_exposed_by(out_dir: &Path, mounts: &[(&str, &Path)]) -> Result<()> {
    let record = resume_origin_path(out_dir);
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let record_canon = match (record.parent(), record.file_name()) {
        (Some(parent), Some(name)) => canon(parent).join(name),
        _ => record.clone(),
    };
    for (label, mount) in mounts {
        if record_canon.starts_with(canon(mount)) {
            bail!(
                "darkmux dispatch: the host-only resume record {} would sit inside the {label} mount {}, \
                 which the container can write; refusing to dispatch. Choose a --workdir (and out-dir) \
                 that does not contain the out-dir's parent directory",
                record.display(),
                mount.display()
            );
        }
    }
    Ok(())
}

/// (#3035) The data-shape version `write_resume_origin_meta` stamps and
/// `validate_resume_checkpoint` reads: a file naming a newer one is refused.
use darkmux_types::data_version::RESUME_ORIGIN_SCHEMA_VERSION;

/// (Security audit, #2114 resume follow-up) Stamp this dispatch's
/// workspace path + read-only mode into its own `host_out`, unconditionally
/// — every dispatch writes this, not just ones that might later be resumed,
/// since there's no way to know in advance which `host_out` an operator
/// will later point `--resume-from` at. Best-effort: a write failure here
/// doesn't fail this dispatch (matches `write_checkpoint`'s own
/// "checkpoint bookkeeping never blocks the dispatch" convention in
/// `loop_runner.rs`) — it just means a FUTURE resume attempt from this
/// `host_out` will refuse with RESUME ORIGIN UNKNOWN rather than guess,
/// which is the safe direction to fail in.
///
/// (#2774 review F2) Also carries `image` — the one flag tier 4's
/// `resume_hint` needs that is NOT already a resume-acceptance input. This
/// file is already "what mount this dispatch ran under"; the image is the
/// rest of that same answer, and putting it here is what lets
/// [`resume_hint_from_origin`] build a real command from `host_out` alone
/// rather than growing two more parameters on the telemetry sampler. Purely
/// additive and lenient-on-read: `validate_resume_checkpoint` never looks
/// at it, and a file written before this field existed reads as `None`.
///
/// (#2774 round-3 MF2) The recorded `workspace` is CANONICALIZED. The gate
/// compares this string against a path that has been through
/// `darkmux_types::workdir::validate_workdir`, which canonicalizes — so
/// recording a non-canonical path guarantees a mismatch no matter what the
/// operator types. A no-`--workdir` dispatch's workspace is
/// [`auto_workspace_path`], `std::env::temp_dir().join(...)`, raw: on
/// macOS that is `/var/folders/...`, `/var` being a symlink to
/// `/private/var`, so the two strings NEVER matched and every such resume
/// was refused with RESUME WORKSPACE MISMATCH — the exact error F2 was
/// filed to eliminate, still reachable after F2's own fix (proven round 3
/// through the real gate). Canonicalizing HERE fixes it for every producer
/// of a workspace path rather than for one call site's derivation.
///
/// Falls back to the raw path when canonicalize fails (the dir was removed
/// under us): recording something is strictly better than recording
/// nothing, since the gate's failure mode for a missing field is
/// RESUME ORIGIN UNKNOWN either way.
pub(crate) fn write_resume_origin_meta(
    host_out: &Path,
    workspace: &Path,
    workspace_read_only: bool,
    image: Option<&str>,
    execution: &ExecutionId,
    sandbox: Option<darkmux_sandbox::BackendKind>,
) {
    let recorded_workspace =
        workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    let body = serde_json::json!({
        "schema_version": RESUME_ORIGIN_SCHEMA_VERSION,
        "workspace": recorded_workspace.display().to_string(),
        "workspace_read_only": workspace_read_only,
        "image": image,
        // (#3112, resume origin 1.1) The sandbox this dispatch runs in, so a
        // resume in another one is refused (`resume_sandbox_matches`).
        "sandbox": sandbox.map(darkmux_sandbox::setting_value),
        "execution_id": execution,
    });
    let path = resume_origin_path(host_out);
    match serde_json::to_vec_pretty(&body) {
        Ok(bytes) => {
            if let Err(e) = write_private_no_follow(&path, &bytes) {
                eprintln!(
                    "darkmux dispatch: ⚠ failed to write resume-origin metadata at {}: {e} \
                     (a future --resume-from this dir will refuse rather than guess)",
                    path.display()
                );
            }
        }
        Err(e) => {
            eprintln!("darkmux dispatch: ⚠ failed to serialize resume-origin metadata: {e}");
        }
    }
}

/// The execution a dispatch runs as. A resumed dispatch continues the one
/// its checkpoint's out-dir recorded (in the host-only record at
/// [`resume_origin_path`]: the runtime writes the checkpoint itself, inside
/// the container, and knows no host identity); every other dispatch is a new
/// execution, as is a resume from a dir written before 4.0, which recorded
/// none.
pub(crate) fn execution_for(resume_from: Option<&Path>) -> ExecutionId {
    resume_from.and_then(recorded_execution).unwrap_or_else(ExecutionId::mint)
}

/// The execution `out_dir`'s host-only resume-origin record names, when it
/// names one. Only a minted-grammar id is believed (defense in depth; the
/// record is host-written); anything else is refused with a note and the
/// caller mints anew.
fn recorded_execution(out_dir: &Path) -> Option<ExecutionId> {
    let origin: serde_json::Value = serde_json::from_str(&read_resume_origin(out_dir).ok()?).ok()?;
    let named = origin.get("execution_id")?.as_str()?;
    match ExecutionId::parse_minted(named) {
        Ok(id) => Some(id),
        Err(_) => {
            eprintln!("darkmux dispatch: ⚠ the resume origin names an execution id that is not a minted one; starting a new execution");
            None
        }
    }
}

/// The image a resume runs on, and the refusal when `requested` (the
/// `--image` the resume was given) names a different one than the origin
/// recorded. The origin's `image` is the explicit `--image` its dispatch ran
/// with (`null` for the default runtime image), so:
///
/// - no `--image` on the resume: it runs on the origin's recorded image;
/// - the same `--image`: passes;
/// - a different `--image`, or one named when the origin ran the default:
///   RESUME IMAGE MISMATCH. A checkpoint continues a conversation whose tool
///   results came from one environment; resuming it in another would let the
///   model act on state its new toolchain does not have.
///
/// An unreadable or unparseable origin record returns `requested` unchanged:
/// the checkpoint gate ([`validate_resume_checkpoint`]) refuses that case
/// with RESUME ORIGIN UNKNOWN, and one refusal per cause is enough.
pub(crate) fn resume_effective_image(
    resume_from: &Path,
    requested: Option<&str>,
) -> Result<Option<String>> {
    let origin = read_resume_origin(resume_from)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let Some(origin) = origin else {
        return Ok(requested.map(str::to_string));
    };
    let recorded = origin.get("image").and_then(|v| v.as_str());
    match (recorded, requested) {
        (recorded, None) => Ok(recorded.map(str::to_string)),
        (Some(r), Some(q)) if r == q => Ok(Some(q.to_string())),
        (recorded, Some(q)) => {
            let origin_image = recorded.map_or("the default runtime image".to_string(), |r| format!("`{r}`"));
            bail_resume!(
                "darkmux dispatch: RESUME IMAGE MISMATCH — the checkpoint at {} was written in \
                 {origin_image}, but this dispatch's image is `{q}`; refusing to resume into a \
                 different environment (drop --image to resume on the original)",
                resume_from.join(CHECKPOINT_FILENAME).display()
            )
        }
    }
}

/// (#3112 review) Refuse a resume in another sandbox than its origin's, as
/// [`resume_effective_image`] refuses another image: a checkpoint written in
/// a Docker container is not resumed in Seatbelt (or back), where the
/// workspace, toolchain and paths differ. An origin with no `sandbox` (from
/// before resume origin 1.1) ran in Docker, the only sandbox then. `current`
/// is `None` when `runtime.sandbox` is refused, which the runtime image's
/// resolution refuses next; an unreadable origin defers to the checkpoint
/// gate, like the image.
pub(crate) fn resume_sandbox_matches(resume_from: &Path, current: Option<darkmux_sandbox::BackendKind>) -> Result<()> {
    let Some(current) = current.map(darkmux_sandbox::setting_value) else {
        return Ok(());
    };
    let origin = read_resume_origin(resume_from)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let Some(origin) = origin else {
        return Ok(());
    };
    let docker = darkmux_sandbox::setting_value(darkmux_sandbox::BackendKind::Docker);
    let recorded = origin.get("sandbox").and_then(|v| v.as_str()).unwrap_or(docker);
    if recorded == current {
        return Ok(());
    }
    bail_resume!(
        "darkmux dispatch: RESUME SANDBOX MISMATCH — the checkpoint at {} was written in the `{recorded}` sandbox, \
         but this machine's `{key}` is `{current}`; refusing to resume into a different environment \
         (`darkmux config set {key} {recorded}` to resume it where it ran)",
        resume_from.join(CHECKPOINT_FILENAME).display(),
        key = darkmux_sandbox::SANDBOX_KEY,
    )
}

/// A dispatch's own identity at start: its host-only resume-origin record and
/// its out-dir's execution lock, held until `lock` drops. From here a resume of
/// this out-dir is refused while the dispatch runs.
fn stamp_own_execution(
    lock: &mut ExecutionLock,
    host_out: &Path,
    workspace: (&Path, bool, Option<&str>),
    execution: &ExecutionId,
    kind: darkmux_sandbox::BackendKind,
) -> Result<()> {
    let (path, read_only, image) = workspace;
    write_resume_origin_meta(host_out, path, read_only, image, execution, Some(kind));
    hold_own_execution_lock(lock, host_out)
}

/// Record the container this dispatch runs in, in its resume-origin record, so
/// a later resume can tell the container is still up after the darkmux
/// process that started it (and held the lock) was killed. Best effort.
fn record_origin_container(host_out: &Path, container_name: &str, resume_from: Option<&Path>) {
    update_origin_field(host_out, "container", serde_json::Value::String(container_name.to_string()));
    // A resume's container is also recorded on the origin it resumed, which a
    // later `--resume-from` that origin reads: otherwise a resume whose darkmux
    // process was killed leaves its container invisible to the next claim.
    if let Some(origin) = resume_from {
        let mut names = origin_resume_containers(origin);
        if !names.iter().any(|n| n == container_name) {
            names.push(container_name.to_string());
        }
        update_origin_field(
            origin,
            "containers",
            serde_json::Value::Array(names.into_iter().map(serde_json::Value::String).collect()),
        );
    }
}

/// Set one key in `out_dir`'s host-only origin record, keeping the rest.
fn update_origin_field(out_dir: &Path, key: &str, value: serde_json::Value) {
    let _ = set_origin_field(out_dir, key, value);
}

/// [`update_origin_field`], saying why when the field could not be written,
/// naming the record.
fn set_origin_field(out_dir: &Path, key: &str, value: serde_json::Value) -> Result<(), String> {
    let path = resume_origin_path(out_dir);
    let failed = |why: String| format!("could not record `{key}` in {}: {why}", path.display());
    let raw = read_resume_origin(out_dir).map_err(|e| failed(e.to_string()))?;
    let mut origin: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| failed(e.to_string()))?;
    let obj = origin.as_object_mut().ok_or_else(|| failed("not a JSON object".into()))?;
    obj.insert(key.to_string(), value);
    let bytes = serde_json::to_vec_pretty(&origin).map_err(|e| failed(e.to_string()))?;
    write_private_no_follow(&path, &bytes).map_err(|e| failed(e.to_string()))
}

/// Holds one execution's exclusive lock for as long as it lives (released
/// on drop, and by the kernel if the process dies).
pub(crate) struct ExecutionLock {
    _guards: Vec<darkmux_types::flock::FlockGuard>,
}

/// Take the non-blocking exclusive lock on `out_dir`'s execution lock file.
/// `Ok(None)` when another live dispatch or resume holds it.
fn try_lock_out_dir(out_dir: &Path) -> Result<Option<darkmux_types::flock::FlockGuard>> {
    let path = darkmux_types::paths::execution_lock_path(out_dir)
        .ok_or_else(|| anyhow!("{} has no name to derive an execution lock path from", out_dir.display()))?;
    darkmux_types::flock::try_lock_exclusive_owned(&path)
}

/// One live execution per out-dir. A dispatch holds its own out-dir's lock
/// for its whole life; a resume additionally holds its ORIGIN's, taken here
/// before any image or model work. Without it, the original (or another
/// resume) and a resume ran side by side on one execution id and one
/// workspace. Refuses, naming the live execution, when the origin is held;
/// refuses when the origin's execution already ended in success, since a
/// completed execution has nothing to resume. A dispatch that ended any
/// other way (interrupted, error, killed) released its lock and may be
/// resumed again, in sequence.
pub(crate) fn claim_resume_origin(resume_from: &Path) -> Result<ExecutionLock> {
    let named = recorded_execution(resume_from)
        .map_or("an execution".to_string(), |id| format!("execution {}", id.as_str()));
    if resume_origin_completed(resume_from) {
        bail_resume!(
            "darkmux dispatch: RESUME ALREADY COMPLETED — {named} (out-dir {}) already ended in \
             success; there is nothing left to resume",
            resume_from.display()
        );
    }
    let Some(guard) = try_lock_out_dir(resume_from).context("locking the resume origin")? else {
        bail_resume!(
            "darkmux dispatch: RESUME REFUSED: {named} (out-dir {}) is still running; a second \
             run would share its execution id and workspace. Wait for it to end (or stop it), then \
             resume",
            resume_from.display()
        );
    };
    // The lock lives only as long as the darkmux process: after a SIGKILL of
    // it the container keeps running with no lock held. Ask its sandbox
    // too: the one the origin recorded, not the one configured now.
    for sandbox in origin_sandboxes(resume_from) {
        if probe_container_liveness(&sandbox) == Liveness::Running {
            let name = &sandbox.id;
            let stop = match sandbox.backend {
                darkmux_sandbox::BackendKind::Docker => format!("`docker kill {name}`"),
                darkmux_sandbox::BackendKind::Seatbelt | darkmux_sandbox::BackendKind::Landlock => {
                    "end the darkmux runtime process running it".to_string()
                }
            };
            bail_resume!(
                "darkmux dispatch: RESUME REFUSED: {named} (out-dir {}) still has its sandbox `{name}` \
                 running, though the darkmux process that started it is gone. Stop it ({stop}), then \
                 resume",
                resume_from.display()
            );
        }
    }
    Ok(ExecutionLock { _guards: vec![guard] })
}

/// Take `host_out`'s own execution lock into `held`, so a resume of THIS
/// dispatch is refused while it runs. The out-dir is fresh and named by this
/// dispatch alone, so contention here means something else is wrong: refuse
/// rather than run unlocked.
pub(crate) fn hold_own_execution_lock(held: &mut ExecutionLock, host_out: &Path) -> Result<()> {
    match try_lock_out_dir(host_out).context("locking this execution")? {
        Some(guard) => {
            held._guards.push(guard);
            Ok(())
        }
        None => Err(anyhow!(
            "darkmux dispatch: the execution lock for {} is already held by another process",
            host_out.display()
        )),
    }
}

/// Record, in each of `out_dirs`' host-only origin records, that the
/// execution ended in success: a later `--resume-from` any of them is
/// refused ([`claim_resume_origin`]). Best effort: a record that cannot be
/// read or rewritten leaves that dir resumable, which is the pre-existing
/// behavior and never a wrong refusal.
pub(crate) fn mark_execution_completed(out_dirs: &[&Path]) {
    for dir in out_dirs {
        update_origin_field(dir, "completed", serde_json::Value::Bool(true));
    }
}

/// A clean exit completes the execution: `host_out`, and the origin it
/// resumed, are marked so a later resume of either is refused
/// ([`claim_resume_origin`]). Any other exit leaves them resumable.
fn complete_execution_on_success(exit_code: i32, host_out: &Path, resume_from: Option<&Path>) {
    if exit_code == 0 {
        let origins: Vec<&Path> = std::iter::once(host_out).chain(resume_from).collect();
        mark_execution_completed(&origins);
    }
}

/// The containers of the resumes that continued `out_dir`'s dispatch, as its
/// origin record names them (`containers`).
fn origin_resume_containers(out_dir: &Path) -> Vec<String> {
    let Some(origin) = read_resume_origin(out_dir).ok().and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok())
    else {
        return Vec::new();
    };
    origin
        .get("containers")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// Every container recorded in `out_dir`'s origin record: its own dispatch's
/// (`container`) and those of the resumes that continued it.
fn origin_containers(out_dir: &Path) -> Vec<String> {
    let own = read_resume_origin(out_dir)
        .ok()
        .and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok())
        .and_then(|o| o.get("container").and_then(|v| v.as_str()).map(str::to_string));
    own.into_iter().chain(origin_resume_containers(out_dir)).collect()
}

/// (#3112 review, round 3) [`origin_containers`] as handles in the sandbox
/// the origin recorded (resume origin 1.1 `sandbox`; an origin from before
/// it ran in Docker). A resume runs in its origin's sandbox
/// ([`resume_sandbox_matches`]), so one kind covers the whole chain.
fn origin_sandboxes(out_dir: &Path) -> Vec<darkmux_sandbox::SandboxHandle> {
    let backend = read_resume_origin(out_dir)
        .ok()
        .and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok())
        .and_then(|o| o.get("sandbox").cloned())
        .and_then(|v| serde_json::from_value::<darkmux_sandbox::BackendKind>(v).ok())
        .unwrap_or(darkmux_sandbox::BackendKind::Docker);
    origin_containers(out_dir).into_iter().map(|id| darkmux_sandbox::SandboxHandle { backend, id }).collect()
}

fn resume_origin_completed(out_dir: &Path) -> bool {
    read_resume_origin(out_dir)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|origin| origin.get("completed").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// What a resume settles before any image, model or workspace work: the image
/// it runs on ([`resume_effective_image`], refusing a different `--image`) and
/// the origin's execution lock ([`claim_resume_origin`]). A dispatch that is
/// not a resume keeps its own `--image` and takes no origin lock.
fn resume_preflight(
    resume_from: Option<&Path>,
    image: Option<&str>,
    kind: darkmux_sandbox::BackendKind,
) -> Result<(Option<String>, ExecutionLock)> {
    let Some(resume_from) = resume_from else {
        return Ok((image.map(str::to_string), ExecutionLock { _guards: Vec::new() }));
    };
    let image = resume_effective_image(resume_from, image).context("darkmux dispatch --resume-from")?;
    resume_sandbox_matches(resume_from, Some(kind)).context("darkmux dispatch --resume-from")?;
    let lock = claim_resume_origin(resume_from).context("darkmux dispatch --resume-from")?;
    Ok((image, lock))
}

/// (#2774 review F2) Build tier 4's `resume_hint` — the command an
/// operator reads at 3am and pastes — so that it is a command darkmux will
/// actually ACCEPT.
///
/// The original hint was `darkmux dispatch <role> --resume-from <out-dir>`
/// and nothing else, which [`validate_resume_checkpoint`] refuses for
/// EVERY dispatch: without `--workdir` the resumed run resolves a fresh
/// ephemeral tempdir ([`auto_workspace_path`]) that cannot match the
/// origin's recorded `workspace`, so it fails RESUME WORKSPACE MISMATCH;
/// and for a crawl unit (mounted `:ro`) even the right `--workdir` fails
/// RESUME WORKSPACE MOUNT ESCALATION without `--workspace-read-only`. A
/// hint whose whole product is "here is how to continue" has to clear that
/// gate, so it is built from the SAME file the gate reads —
/// the host-only record at [`resume_origin_path`], written by
/// [`write_resume_origin_meta`] at dispatch start — rather than from a
/// separately-maintained idea of what this dispatch was doing.
///
/// A missing or unreadable origin record is the one case where no
/// valid command exists: the gate itself would refuse with RESUME ORIGIN
/// UNKNOWN. The hint then says so plainly instead of printing a command
/// that cannot work.
pub(crate) fn resume_hint_from_origin(
    host_out: &Path,
    role_id: &str,
) -> String {
    let origin = read_resume_origin(host_out)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let Some(origin) = origin else {
        return format!(
            "this run has no readable origin record at {}, so `--resume-from` would refuse with \
             RESUME ORIGIN UNKNOWN: the run cannot be resumed; start a fresh dispatch once \
             conditions look better",
            resume_origin_path(host_out).display()
        );
    };
    let Some(workspace) = origin.get("workspace").and_then(|v| v.as_str()) else {
        return format!(
            "the origin record at {} names no `workspace`, so `--resume-from` would refuse with \
             RESUME ORIGIN UNKNOWN: the run cannot be resumed; start a fresh dispatch once \
             conditions look better",
            resume_origin_path(host_out).display()
        );
    };
    let read_only = origin.get("workspace_read_only").and_then(|v| v.as_bool()).unwrap_or(false);

    // No `--image`: a resume with none runs on the origin's recorded image
    // ([`resume_effective_image`]), so naming it here would be noise.
    let mut cmd = format!(
        "darkmux dispatch {} --resume-from {} --workdir {}",
        shell_quote(role_id),
        shell_quote(&host_out.display().to_string()),
        shell_quote(workspace)
    );
    if read_only {
        cmd.push_str(" --workspace-read-only");
    }
    // (#3461) A run whose `.git` was writable resumes with it writable.
    if origin.get("workdir_git_writable").and_then(|v| v.as_bool()) == Some(true) {
        cmd.push_str(" --workdir-git-writable");
    }
    // The held dispatch still owns the execution lock, so this command is
    // refused ("still running") until that dispatch is stopped: say so.
    format!(
        "{cmd} (once conditions look better, and only after you stop this dispatch with Ctrl-C: \
         it holds the execution lock, so a resume is refused while it runs; \
         this pause does not clear on its own)"
    )
}

// (#2158 / #2456) `create_dir_exclusive_0700` and
// `create_dir_exclusive_unique_0700` moved to `crate::exclusive_fs` so
// `thermal_governor.rs`'s STOP-file write (#2456 — filed out of this
// module's own #2158 review as the same class of gap one directory over)
// can share the convention instead of hand-rolling a second one. See that
// module's own doc for the full reasoning; both functions' behavior here
// is unchanged, only their address.
use crate::exclusive_fs::{create_dir_exclusive_0700, create_dir_exclusive_unique_0700};

/// (#2153) Resolve this dispatch's host out dir. See
/// `DispatchOpts::host_out`'s own doc for the crawl-launcher motivation.
///
/// - `Some(dir)`: the caller named an exact dir. A caller-named path's
///   parent is expected to already exist (e.g. the crawl launcher's own
///   `runs/<mission>/units/` dir).
/// - `None`: today's behavior — a fresh tempdir keyed off `role_id` and
///   this dispatch's own unix-micros timestamp. This name is predictable
///   ahead of creation, which is exactly the property #2158 exploited —
///   `create_dir_exclusive_unique_0700` (not this function's job to
///   re-derive) is what makes a pre-planted symlink or leftover dir at that
///   name a STEP TO THE NEXT NAME instead of a silent redirect of the
///   `/darkmux-out` bind mount.
///
/// Both branches create through the same exclusive-`mkdir(2)` core
/// (`crate::exclusive_fs`'s private `try_create_dir_exclusive_0700`), so
/// there is exactly one place that decides what "safe to create a
/// dispatch-owned directory" means (#2158).
/// They differ only in what a COLLISION means: a caller-named dir is a
/// caller-contract violation and stays a hard refusal (the crawl's per-unit
/// collision check depends on that); an auto-derived name is darkmux's own
/// and simply moves to the next candidate.
///
/// Plain-argument signature (not `&DispatchOpts`) so tests can exercise it
/// without constructing a whole `DispatchOpts` — same pattern as
/// `volume_mounts`/`validate_resume_checkpoint`/`write_resume_origin_meta`
/// above.
fn resolve_host_out(host_out_override: Option<&Path>, role_id: &str, unix_micros: u128) -> Result<PathBuf> {
    match host_out_override {
        Some(dir) => {
            create_dir_exclusive_0700(dir)?;
            Ok(dir.to_path_buf())
        }
        None => {
            let base = std::env::temp_dir().join(format!("darkmux-out-{role_id}-{unix_micros}"));
            // (#2158) Auto-named: a collision means "pick the next name",
            // never "reuse what is there" — see
            // `create_dir_exclusive_unique_0700`'s own doc for why a hard
            // refusal here would be an availability cliff.
            create_dir_exclusive_unique_0700(&base)
                .with_context(|| format!("creating dispatch out-dir: {}", base.display()))
        }
    }
}

/// (#703) Where an injected runtime binary is mounted, and the entrypoint
/// the policy then runs.
pub(crate) const RUNTIME_INJECTION_PATH: &str = "/darkmux-runtime";

/// (#703) Inject the host-cached static runtime binary into an operator
/// image: a read-only mount at [`RUNTIME_INJECTION_PATH`], which
/// `dispatch_policy` also makes the entrypoint. Used when dispatching into
/// an image OTHER than the default (which has the binary baked in). It is
/// the policy's last mount, after the volumes, mods and cache.
pub(crate) fn runtime_injection_mount(binary: &Path) -> Mount {
    Mount { host: binary.to_path_buf(), at: RUNTIME_INJECTION_PATH.to_string(), access: Access::ReadOnly }
}

/// (#2916) The shared toolchain cache a dispatch mounts: this machine's
/// cache for work started here, NONE for work another machine submitted.
/// The cache is writable and every later local dispatch (with a real
/// worktree) runs whatever it holds (`CARGO_HOME` binaries, build scripts'
/// inputs), so a peer that may not touch this machine's workspaces must
/// not be able to write it either.
pub(crate) fn shared_cache_dir_for(remote_origin: Option<&str>) -> Option<std::path::PathBuf> {
    match remote_origin {
        Some(_) => None,
        None => Some(darkmux_types::config_access::cache_dir()),
    }
}

/// (#703 Slice 3) Mount the shared toolchain cache at `/darkmux-cache` and
/// point the language package managers at it, so the inner verify loop doesn't
/// re-download deps on every dispatch. The registry/download caches are
/// concurrency-safe; per-dispatch `target/` stays in the workspace, so
/// concurrent dispatches don't contend on build artifacts. Returns the mount
/// and the environment pointing the package managers at it. Unit-testable
/// without docker.
#[cfg(test)]
fn cache_mount(cache: &Path) -> (Mount, Vec<(String, String)>) {
    cache_mount_placed(cache, &darkmux_sandbox::DockerBackend)
}

/// [`cache_mount`], its environment naming where `backend` places the cache.
fn cache_mount_placed(cache: &Path, backend: &dyn darkmux_sandbox::SandboxBackend) -> (Mount, Vec<(String, String)>) {
    let mount = Mount { host: cache.to_path_buf(), at: "/darkmux-cache".to_string(), access: Access::ReadWrite };
    let at = backend.place(&mount);
    let env = [("CARGO_HOME", "cargo"), ("npm_config_cache", "npm"), ("PIP_CACHE_DIR", "pip")];
    (mount, env.iter().map(|(k, sub)| (k.to_string(), format!("{at}/{sub}"))).collect())
}

/// (#703) Ensure the static `darkmux-runtime` binary is extracted to the
/// host cache (`~/.darkmux/runtime/darkmux-runtime`) so it can be
/// bind-mounted into an arbitrary operator image. On a cache miss, extract
/// it from `source_image` (the resolved darkmux image — local dev tag or the
/// pulled GHCR image, #759) via `docker create` + `docker cp`. The binary is
/// musl-static, so it runs in any Linux image (verified against alpine +
/// debian). Returns the cached path.
///
/// Staleness: (#2386 review, C4) the cache IS auto-invalidated now — it
/// carries a sibling stamp naming the darkmux build it was extracted for AND
/// the source image's own id (`docker image inspect`), and a binary whose
/// stamp names a different build, a different image id, or carries no stamp
/// at all is re-extracted on the next dispatch. Both a `cargo install` of a
/// new darkmux build and a `docker build` of the same-tagged image (new
/// content, unchanged tag) invalidate it — a manual `rm
/// ~/.darkmux/runtime/darkmux-runtime` is no longer needed for either case.
/// `darkmux doctor` surfaces a stale one too.
/// (#907, P2 defense-in-depth) Reject image refs that could be smuggled as a
/// docker flag or carry shell/control characters. An image ref is a positional
/// arg to `docker create`/`docker run`; a leading `-`, embedded whitespace, or
/// a newline has no place in a legitimate registry ref. The `--` fence on the
/// docker invocations already prevents flag interpretation — this keeps the
/// contract explicit rather than fence-dependent.
pub(crate) fn validate_image_ref(image: &str) -> Result<()> {
    if image.is_empty() {
        bail!("image ref is empty");
    }
    if image.starts_with('-') {
        bail!("image ref `{image}` starts with `-` — refusing (could be parsed as a docker flag)");
    }
    if image.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("image ref `{image}` contains whitespace or control characters — refusing");
    }
    Ok(())
}

/// The cached binary's file name inside [`runtime_cache_dir`].
pub const RUNTIME_BINARY_NAME: &str = "darkmux-runtime";

/// (#2386 review, MUST FIX) The sibling stamp naming the darkmux build the
/// cached binary was extracted for — the SAME string `darkmux --version`
/// prints (`darkmux_types::build_version`).
///
/// **Why a stamp exists at all.** The cache was `if dest.exists() { return }`
/// with no version key and no invalidation, so a binary extracted once was
/// reused forever. That was survivable while the runtime's flag surface never
/// grew; it stopped being survivable the moment the host started passing a
/// flag the old runtime does not know — the runtime exits 2 on an unknown
/// flag, so EVERY `dispatch --image <own image>` after an upgrade would die,
/// and rebuilding or re-pulling the image would not fix it because nothing
/// re-reads the image once the cache is warm. The stamp makes the cache
/// self-invalidating on exactly the event that matters.
pub const RUNTIME_BINARY_STAMP: &str = "darkmux-runtime.version";

/// The lock file that serializes extraction into one cache directory, across
/// threads and processes alike (an `flock` per open file).
pub const RUNTIME_BINARY_LOCK: &str = "darkmux-runtime.lock";

/// The prefix of every extraction's temp file. Only an extraction holding
/// [`RUNTIME_BINARY_LOCK`] writes one, so any found while holding it is a
/// crashed extraction's orphan.
const RUNTIME_BINARY_TEMP_PREFIX: &str = ".darkmux-runtime.tmp.";

static RUNTIME_BINARY_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A temp path in `dir` unique per call (pid plus a process-wide counter), in
/// the same directory as the binary so its publish is one atomic rename.
pub(crate) fn runtime_binary_temp_path(dir: &Path) -> PathBuf {
    let seq = RUNTIME_BINARY_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{RUNTIME_BINARY_TEMP_PREFIX}{}.{seq}", std::process::id()))
}

/// Takes the cache directory's extraction lock, blocking until it is free.
/// Released when the returned file drops.
fn lock_runtime_binary_cache(dir: &Path) -> Result<fs::File> {
    let path = dir.join(RUNTIME_BINARY_LOCK);
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening runtime-binary cache lock {}", path.display()))?;
    loop {
        match file.lock() {
            Ok(()) => return Ok(file),
            // A signal can interrupt a blocking lock; ask again.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(anyhow::Error::new(e)
                    .context(format!("locking runtime-binary cache lock {}", path.display())))
            }
        }
    }
}

/// Removes temp files a crashed extraction left in `dir`. Called with the
/// extraction lock held, so none of them belongs to a live extraction.
fn sweep_runtime_binary_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(RUNTIME_BINARY_TEMP_PREFIX) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Paths of the cached runtime binary and its version stamp inside `dir`.
pub fn runtime_binary_cache_paths_at(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join(RUNTIME_BINARY_NAME), dir.join(RUNTIME_BINARY_STAMP))
}

/// (#2386 C4) The stamp's second line when `docker image inspect` could not
/// resolve the source image's id at write time — written explicitly rather
/// than left blank, so an operator reading the stamp file sees a stated
/// reason rather than an ambiguous empty line.
const STAMP_IMAGE_ID_UNAVAILABLE: &str = "unavailable";

/// Parsed contents of the runtime-binary version stamp.
///
/// (#2386 C4) `image_id` is the source image's own content-addressed id
/// (`docker image inspect -f '{{.Id}}'`) at the time the binary was
/// extracted — `None` means either a pre-C4 stamp (a single-line,
/// version-only file) or one written when `docker image inspect` failed
/// (recorded in the file as [`STAMP_IMAGE_ID_UNAVAILABLE`]). The two cases
/// are indistinguishable on purpose and both fall back to a version-only
/// comparison in [`stamp_is_current`] — "we don't know the image id" must
/// never be treated as "the image id differs".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeBinaryStamp {
    pub version: String,
    pub image_id: Option<String>,
}

fn parse_stamp(raw: &str) -> Option<RuntimeBinaryStamp> {
    let mut lines = raw.lines();
    let version = lines.next()?.trim().to_string();
    if version.is_empty() {
        return None;
    }
    let image_id = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != STAMP_IMAGE_ID_UNAVAILABLE)
        .map(String::from);
    Some(RuntimeBinaryStamp { version, image_id })
}

fn stamp_contents(version: &str, image_id: Option<&str>) -> String {
    format!("{version}\n{}\n", image_id.unwrap_or(STAMP_IMAGE_ID_UNAVAILABLE))
}

/// Whether the cached BINARY FILE is present at all — independent of
/// whether it carries a readable stamp. (#2386 C8) `doctor` needs this
/// distinction: "nothing cached yet" and "a binary predates version
/// stamping" are different states an operator should read differently,
/// even though both currently invalidate the cache the same way.
pub fn runtime_binary_file_exists_at(dir: &Path) -> bool {
    runtime_binary_cache_paths_at(dir).0.exists()
}

/// The full stamp for the cached binary at `dir`, or `None` when there is no
/// cached binary — or when it predates the stamp (no readable version line),
/// which is indistinguishable from a stale one and is treated as stale for
/// that reason. See [`runtime_binary_file_exists_at`] for telling "no binary"
/// apart from "unstamped binary".
pub fn cached_runtime_binary_stamp_at(dir: &Path) -> Option<RuntimeBinaryStamp> {
    let (binary, stamp) = runtime_binary_cache_paths_at(dir);
    if !binary.exists() {
        return None;
    }
    let raw = fs::read_to_string(stamp).ok()?;
    parse_stamp(&raw)
}

/// The build the cached binary was extracted for, or `None` when there is no
/// cached binary — or when it predates the stamp, which is indistinguishable
/// from a stale one and is treated as stale for that reason.
pub fn cached_runtime_binary_version_at(dir: &Path) -> Option<String> {
    cached_runtime_binary_stamp_at(dir).map(|s| s.version)
}

/// (#2386 C4) Whether a stamp still describes what a fresh extraction would
/// produce for `want_version`/`want_image_id`. Pure and docker-free —
/// exercised directly so the id-comparison guard is testable without a
/// docker daemon.
///
/// A rebuilt image (same darkmux build, different image content — a local
/// `docker build` between two dispatches, say) must invalidate the cache
/// even though the VERSION did not change; version alone stopped being
/// sufficient the moment `--image` became something an operator rebuilds
/// independently of darkmux's own release cycle.
fn stamp_is_current(stamp: &RuntimeBinaryStamp, want_version: &str, want_image_id: Option<&str>) -> bool {
    if stamp.version != want_version {
        return false;
    }
    match (stamp.image_id.as_deref(), want_image_id) {
        (Some(have), Some(want)) => have == want,
        // Either side lacks an id (a pre-C4 stamp, or `docker image
        // inspect` failed at write time or now) — fall back to the pre-C4
        // version-only rule rather than treating "unknown" as "different".
        _ => true,
    }
}

/// Whether the cache can be used as-is for `want_version`/`want_image_id`.
fn cached_binary_is_current_at(dir: &Path, want_version: &str, want_image_id: Option<&str>) -> bool {
    cached_runtime_binary_stamp_at(dir).is_some_and(|s| stamp_is_current(&s, want_version, want_image_id))
}

/// (#2386 C4) `docker image inspect -f '{{.Id}}'` — the source image's own
/// content-addressed id, which changes when its layers change even under
/// the same tag. `None` on any failure (docker unavailable, image not
/// present locally, non-UTF8 output) — the caller falls back to
/// version-only comparison rather than treating "unknown" as "different".
fn resolve_image_id(source_image: &str) -> Option<String> {
    let out = darkmux_sandbox::DockerBackend::image_id(source_image).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!id.is_empty()).then_some(id)
}

fn ensure_runtime_binary_cached(source_image: &str) -> Result<PathBuf> {
    ensure_runtime_binary_cached_at(
        &darkmux_types::config_access::runtime_cache_dir(),
        source_image,
        &darkmux_types::build_version(),
    )
}

/// The version-keyed cache, with its directory and wanted build passed in so
/// the cache DECISION is testable without docker.
fn ensure_runtime_binary_cached_at(
    dir: &Path,
    source_image: &str,
    want_version: &str,
) -> Result<PathBuf> {
    let (dest, stamp) = runtime_binary_cache_paths_at(dir);
    // (#2386 C4) Resolved BEFORE the cache-hit check, since the id is part
    // of the decision — but never gated on `validate_image_ref` first: this
    // `Command` is `--`-fenced exactly like `docker create` below, so a
    // bogus ref just fails the docker call (caught by `.ok()`, folding to
    // `None`) rather than aborting a would-be cache HIT before it is even
    // checked. `a_cached_runtime_binary_stamped_for_this_build_is_reused`
    // depends on exactly this: a stamp with no recorded image id (the
    // pre-C4 shape) falls back to version-only comparison regardless of
    // what this resolves to, so a hit must still short-circuit even when
    // `source_image` is a ref `validate_image_ref` would refuse outright.
    let want_image_id = resolve_image_id(source_image);
    if cached_binary_is_current_at(dir, want_version, want_image_id.as_deref()) {
        return Ok(dest);
    }
    fs::create_dir_all(dir)
        .with_context(|| format!("creating runtime-binary cache dir {}", dir.display()))?;
    // Concurrent first runs (several `lab run` queues in a fresh home) all
    // miss above. One extracts; the rest wait here, then find its current,
    // stamped binary and use it. Holding the lock through the stamp write
    // also means no run ever stamps a binary another run published.
    let _lock = lock_runtime_binary_cache(dir)?;
    if cached_binary_is_current_at(dir, want_version, want_image_id.as_deref()) {
        return Ok(dest);
    }
    // Not a cache miss but a cache INVALIDATION — say which, once, because
    // the alternative (silence) is a dispatch that dies inside a container
    // with `unknown flag` and no host-side breadcrumb.
    if dest.exists() {
        eprintln!(
            "darkmux dispatch: cached runtime binary was built for {}, this darkmux is \
             {want_version} — re-extracting from {source_image}",
            cached_runtime_binary_version_at(dir).unwrap_or_else(|| "an unknown build".into())
        );
    }
    sweep_runtime_binary_temps(dir);
    let tmp = runtime_binary_temp_path(dir);
    extract_runtime_binary_to(source_image, &tmp)?;
    publish_runtime_binary(&tmp, &dest, &stamp, &stamp_contents(want_version, want_image_id.as_deref()))?;

    eprintln!(
        "darkmux dispatch: cached runtime binary → {} (from {source_image}, darkmux \
         {want_version}, image id {}, for --image injection)",
        dest.display(),
        want_image_id.as_deref().unwrap_or("unavailable")
    );
    Ok(dest)
}

/// Copies the runtime binary out of `source_image` to `tmp` through a
/// throwaway container. On failure `tmp` is removed.
fn extract_runtime_binary_to(source_image: &str, tmp: &Path) -> Result<()> {
    // A throwaway container is the standard `docker cp` source; clean it up
    // unconditionally afterward.
    // (#907) `--` fences the image ref as a positional arg (symmetry with the
    // run path), and we validate it first so a ref starting with `-` / control
    // chars can't be smuggled as a docker flag.
    validate_image_ref(source_image)?;
    let created = darkmux_sandbox::DockerBackend::create_stopped(source_image)
        .output()
        .context("docker create (to extract the runtime binary for --image injection)")?;
    if !created.status.success() {
        bail!(
            "docker create {source_image} failed while extracting the runtime binary: {}",
            String::from_utf8_lossy(&created.stderr).trim()
        );
    }
    let cid = String::from_utf8_lossy(&created.stdout).trim().to_string();
    // (#907) `docker create` should echo the new container id; if stdout is
    // empty we have no handle to `docker rm` it, so bail rather than proceed
    // with an un-reapable throwaway container.
    if cid.is_empty() {
        bail!("docker create returned an empty container id while extracting the runtime binary");
    }

    // `docker cp` is NOT atomic, so it writes to this call's own temp path,
    // and only `publish_runtime_binary`'s rename ever puts a file at the
    // binary's real name: a partial write must never be left there, or the
    // cache-hit check would hand out a truncated binary on every later
    // dispatch.
    let tmp_str = tmp.to_str().ok_or_else(|| {
        anyhow!(
            "runtime-binary cache temp path is not valid UTF-8: {}",
            tmp.display()
        )
    })?;
    let cp = darkmux_sandbox::DockerBackend::copy_out(&cid, "/usr/local/bin/darkmux-runtime", tmp_str).output();
    // Best-effort cleanup of the throwaway container regardless of cp result.
    let made = darkmux_sandbox::SandboxHandle { backend: darkmux_sandbox::BackendKind::Docker, id: cid.clone() };
    let _ = darkmux_sandbox::for_handle(&made).remove(&made).output();
    let cp = cp.context("docker cp (extracting the runtime binary)")?;
    if !cp.status.success() {
        let _ = fs::remove_file(tmp);
        bail!(
            "docker cp of the runtime binary failed: {}",
            String::from_utf8_lossy(&cp.stderr).trim()
        );
    }
    Ok(())
}

/// Makes the extracted `tmp` executable, renames it onto `dest` and writes
/// `stamp`. On failure before the rename `tmp` is removed, so a
/// non-executable partial is never promoted.
fn publish_runtime_binary(tmp: &Path, dest: &Path, stamp: &Path, stamp_body: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let chmod = (|| -> Result<()> {
            let mut perms = fs::metadata(tmp)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(tmp, perms)?;
            Ok(())
        })();
        if let Err(e) = chmod {
            let _ = fs::remove_file(tmp);
            return Err(e).with_context(|| {
                format!("chmod extracted runtime binary {}", tmp.display())
            });
        }
    }

    // (#2386 review) The stamp is removed BEFORE the binary is published and
    // written AFTER, so a crash between the two leaves an unstamped binary —
    // which reads as stale and re-extracts, never as current-but-wrong.
    let _ = fs::remove_file(stamp);

    // Atomic publish — only a complete, executable binary ever appears at dest.
    if let Err(e) = fs::rename(tmp, dest) {
        let _ = fs::remove_file(tmp);
        return Err(e).with_context(|| format!("publishing runtime binary to {}", dest.display()));
    }

    fs::write(stamp, stamp_body)
        .with_context(|| format!("writing runtime-binary version stamp {}", stamp.display()))
}

/// (#3207) The compactor on an unmanaged utility endpoint: its URL, its
/// dialect, and (`needs_auth`) the flag that tells the runtime its header
/// rides stdin. All absent for every LM Studio compactor, so that argv is
/// unchanged. Flag names match the runtime's parser
/// (`CompactorEndpointArgs::parse` in `runtime/src/main.rs`) verbatim.
fn apply_compactor_endpoint_flags(
    args: &mut Vec<String>,
    compaction: &crate::dispatch::CompactionDispatchArgs,
    needs_auth: bool,
) {
    if let Some(url) = &compaction.compactor_chat_url {
        args.push("--compactor-chat-url".to_string());
        args.push(url.clone());
    }
    if let Some(dialect) = compaction.compactor_dialect {
        args.push("--compactor-dialect".to_string());
        args.push(dialect.as_str().to_string());
    }
    if needs_auth {
        args.push("--compactor-auth-header-stdin".to_string());
    }
}

/// (#368) Translate the host-side `CompactionDispatchArgs` into
/// runtime CLI flags. Each `Some(v)` becomes a `--flag v` pair on
/// the docker run command; `None` is omitted so the runtime falls
/// back to its hardcoded default for that knob. Extracted from the
/// docker-spawn site so the translation rule is unit-testable
/// without spawning a container.
fn apply_compaction_flags(
    args: &mut Vec<String>,
    compaction: &crate::dispatch::CompactionDispatchArgs,
) {
    if let Some(n) = compaction.threshold_tokens {
        args.push("--compact-threshold-tokens".to_string());
        args.push(n.to_string());
    }
    if let Some(model) = &compaction.compactor_model {
        args.push("--compactor-model".to_string());
        args.push(model.clone());
    }

    if let Some(share) = compaction.threshold_ratio {
        args.push("--compact-threshold-ratio".to_string());
        args.push(share.to_string());
    }
    if let Some(window) = compaction.context_window {
        args.push("--context-window".to_string());
        args.push(window.to_string());
    }
    if let Some(window) = compaction.compactor_context_window {
        args.push("--compactor-context-window".to_string());
        args.push(window.to_string());
    }
    // (#372 T2-C) Strategy → `--compact-strategy <kebab>`. Runtime
    // parses it back to its local enum; None ⇒ flag omitted ⇒
    // runtime uses Narrative default.
    if let Some(strategy) = compaction.strategy {
        use darkmux_types::CompactionStrategy;
        let kebab = match strategy {
            CompactionStrategy::Narrative => "narrative",
            CompactionStrategy::StructuredSlot => "structured-slot",
        };
        args.push("--compact-strategy".to_string());
        args.push(kebab.to_string());
    }
    // (#377) Escalation bound → `--bail-after-compactions N`.
    // Runtime exits with EscalationTriggered when this many
    // compactions have occurred. None ⇒ flag omitted ⇒ runtime is
    // unbounded (back-compat with pre-#377 behavior).
    if let Some(n) = compaction.bail_after_compactions {
        args.push("--bail-after-compactions".to_string());
        args.push(n.to_string());
    }
    // (#383) Operator-tunable custom instructions →
    // `--compactor-custom-instructions <text>`. Runtime appends to the
    // compactor's system prompt at compaction time. None ⇒ flag
    // omitted ⇒ runtime uses the V0 baseline system prompt.
    // Schema-isolation doctrine: this comes from the typed
    // `profile.runtime.compaction.custom_instructions` only — never
    // from the untyped `extras["customInstructions"]` overflow. See
    // DESIGN.md "Schema isolation".
    if let Some(text) = compaction.custom_instructions.as_deref() {
        args.push("--compactor-custom-instructions".to_string());
        args.push(text.to_string());
    }
}

/// (#2193) Resolve the `max_turns` this dispatch actually runs under.
/// Precedence: `env(DARKMUX_RUNTIME_MAX_TURNS)`, then `config.runtime.
/// max_turns`, then `max_turns_override`, then uncapped. The operator's
/// own explicit setting (env or config — anything `max_turns_with_source`
/// does NOT resolve as `Source::BuiltIn`) always wins over a caller-
/// derived override; the override only fills the gap the operator left
/// open. `max_turns_override` is `DispatchOpts::max_turns_override` —
/// `None` for every caller except the crawl launcher, which derives one
/// per unit from its own plan estimate.
fn effective_max_turns(max_turns_override: Option<u32>) -> Option<u32> {
    let (configured, source) = darkmux_types::config_access::max_turns_with_source();
    if source != darkmux_types::config_access::Source::BuiltIn {
        return configured;
    }
    max_turns_override.or(configured)
}

/// Default **inactivity** timeout — kills the dispatch if no compaction
/// signal lands within this many seconds. RESETS each time a compaction
/// event fires in the trajectory, because a successful compaction is
/// observable proof the dispatch isn't pathologically hung (compactor
/// model ran, primary accepted new state, turns continued).
///
/// **600s** (the `config_access` default) is the same value the prior
/// absolute deadline used. Under inactivity-reset semantics it bounds the
/// time between progress signals rather than total dispatch wall-clock —
/// dispatches making compactions every ~5-10 min stay alive indefinitely
/// up to the runtime's other bounds (per-call token cap, cumulative-tokens
/// cap, MAX_TURNS).
///
/// (#457) Renamed from `DEFAULT_DISPATCH_DEADLINE_SECS` /
/// `DARKMUX_RUNTIME_DEADLINE_SECONDS`. The prior absolute-deadline
/// semantics killed dispatches making observable progress (Beat 53b: 88
/// passing tests, killed at 600s with the model still iterating).
/// Progress-signal-based limits trust empirical evidence; absolute caps
/// embed a guess about how long good work should take.
///
/// (#2480) Resolve the inactivity budget THIS dispatch actually runs
/// under, folding in `DispatchOpts::timeout_override_seconds`
/// (`darkmux dispatch --timeout <n>`).
///
/// Deliberately the OPPOSITE precedence from `effective_max_turns` above:
/// that override is caller-DERIVED (a fallback that only fills a gap the
/// operator left open), so an operator's own `env`/`config` setting wins
/// over it. `timeout_override_seconds` is direct operator input typed at
/// the point of dispatch — strictly more specific than a standing
/// `env`/`config` setting — so when `Some`, it wins outright: it is the
/// literal answer to "what should THIS dispatch's inactivity budget be."
///
/// (#2480 review, finding 5) The returned source names the `Cli` tier for
/// the override case, and it is NOT `config_access::Source` — that enum
/// models the three tiers of the config-resolution contract and is matched
/// exhaustively across the workspace (`darkmux-doctor` included), where a
/// fourth tier no config file can produce would be noise. The earlier shape
/// reused `Source::Env` for a `--timeout` value, which is what reached the
/// operator's own warning text as "the inactivity timeout (env 45)" on a
/// machine whose env said 1200 — the operator-sovereignty failure
/// `CLAUDE.md` names ("the operator never has to wonder where a decision
/// came from"). `runtime/src/bounds.rs`'s `BoundSource` gained a matching
/// `Cli` arm, so the container renders `(cli 45)`; a stale runtime image
/// falls to its `_ => BuiltIn` catch-all and renders `(built-in 45)`, no
/// worse than the `(env 45)` it printed before and self-correcting on the
/// next image refresh.
///
/// `resolved_runtime_bounds` (the operator-facing bounds JSON on the
/// flow record + envelope) still does NOT reuse this helper — it hand-rolls
/// its own `"cli"`-labeled block, the same way it hand-rolls `"launcher"`
/// and `"forced-agentic-remote"`. The two spell the same tier the same way.
///
/// (#2234, #2639) No clamp here, on purpose. A `.min(...)` clamp was tried
/// and reverted: it hid the change from `config get`, overrode `--timeout`'s
/// deliberately unbounded parser, and desynced the bounds record from the
/// watchdog. The only real hazard of a huge value, `Instant + secs`
/// overflowing near 9.22e18 (uptime-dependent), is handled where the deadline
/// is built ([`inactivity_deadline_after`]): an unrepresentable deadline reads
/// as unbounded, which is what such a value means anyway.
fn effective_inactivity_timeout_seconds(
    timeout_override_seconds: Option<u32>,
) -> (u64, InactivityBudgetSource) {
    match timeout_override_seconds {
        Some(n) => (n as u64, InactivityBudgetSource::Cli),
        None => {
            let (secs, source) =
                darkmux_types::config_access::inactivity_timeout_seconds_with_source();
            (secs, InactivityBudgetSource::Resolved(source))
        }
    }
}

/// What a configured inactivity budget of `0` stands for: a hundred years,
/// far past any dispatch and small enough that adding it to an `Instant`
/// cannot overflow (the failure mode #2639 recorded for very large values).
const UNBOUNDED_INACTIVITY: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

/// The inactivity deadline `extra` past `now + secs`. A budget of `0` means
/// UNBOUNDED, the reading every darkmux zero-knob has (#3074): it used to put
/// the deadline at `now`, so the watchdog killed the container on its first
/// poll. (#2639) A budget too large for an `Instant` to hold reads as
/// unbounded too, instead of panicking: a deadline past the representable
/// range never fires either way. The configured value is never clamped, so
/// the bounds record and `config get` keep reporting it as typed.
fn inactivity_deadline_after(secs: u64, extra: Duration) -> Instant {
    let now = Instant::now();
    let budget = if secs == 0 { UNBOUNDED_INACTIVITY } else { Duration::from_secs(secs) };
    now.checked_add(budget)
        .and_then(|t| t.checked_add(extra))
        .unwrap_or_else(|| now + UNBOUNDED_INACTIVITY + extra)
}

/// (#2480 review, finding 5) Where THIS dispatch's inactivity budget came
/// from, including the one tier `darkmux_types::config_access::Source`
/// deliberately does not model: `darkmux dispatch --timeout <n>`, typed at
/// the point of dispatch and outranking `env`/`config`/built-in for that
/// one dispatch.
///
/// Kept local to the container-dispatch path rather than added to the
/// shared enum — see `effective_inactivity_timeout_seconds`'s doc. The
/// wire strings match `runtime/src/bounds.rs`'s `BoundSource::from_cli_str`
/// exactly; that parser is the only consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InactivityBudgetSource {
    /// `darkmux dispatch --timeout <n>`.
    Cli,
    /// The standing `env > config.json > built-in` resolution.
    Resolved(darkmux_types::config_access::Source),
}

impl InactivityBudgetSource {
    /// The wire string forwarded as
    /// `DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE`.
    pub fn as_str(self) -> &'static str {
        match self {
            InactivityBudgetSource::Cli => "cli",
            InactivityBudgetSource::Resolved(s) => s.as_str(),
        }
    }
}

/// (#457 Changes 2+3) Apply operator-opt-in per-dispatch caps.
/// Reads two env vars on host side; passes them to the runtime via
/// `--max-turns` / `--max-tokens` CLI flags. Both default unlimited;
/// when neither env var is set, no flag is added and the runtime's
/// `Option<u32>` parameters stay `None`.
///
/// Unparseable values fall back to "unset" (no flag added) with a
/// stderr warning rather than aborting the dispatch — keeps the
/// dispatch alive on operator-typo'd values, surfaces the issue.
fn apply_runtime_limit_flags(cmd: &mut Command, max_turns_override: Option<u32>) {
    // Resolve env(DARKMUX_RUNTIME_MAX_*) > config.runtime.max_* > None (#661
    // Slice 4) and emit the container flag only when a cap is set. A set-but-
    // unparseable env still warns (operator-typo help) before `config_access`
    // falls it through to the config / unset tier.
    warn_if_unparseable_u32("DARKMUX_RUNTIME_MAX_TURNS");
    warn_if_unparseable_u32("DARKMUX_RUNTIME_MAX_TOKENS");
    warn_if_unparseable_u32("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL");
    warn_if_unparseable_u32("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL");
    // (#2193) `effective_max_turns` is the ONE place that decides operator-
    // explicit vs caller-derived precedence — this flag emission and the
    // `resolved_runtime_bounds`'s `bounds.max_turns` block (what the
    // flow record/envelope tell the operator governed the run) both call
    // it, so the two can't independently drift on what actually bounded
    // the container.
    if let Some(n) = effective_max_turns(max_turns_override) {
        cmd.arg("--max-turns").arg(n.to_string());
    }
    if let Some(n) = darkmux_types::config_access::max_tokens() {
        cmd.arg("--max-tokens").arg(n.to_string());
    }
    // (#1221) Per-call cap override — E19: the built-in 10000 truncates
    // productive reasoning on thinking-family models; benches raise it.
    //
    // (#2165) A companion `--max-tokens-per-call-source` flag rides
    // alongside — the runtime can't tell env from config on its own (it
    // only sees "did I get a CLI flag"), so the host, the ONE place that
    // resolved the tier, forwards it. See `crate::bounds::BoundSource` on
    // the runtime side for the consumer.
    let (max_tokens_per_call, max_tokens_per_call_source) =
        darkmux_types::config_access::max_tokens_per_call_with_source();
    if let Some(n) = max_tokens_per_call {
        cmd.arg("--max-tokens-per-call").arg(n.to_string());
        cmd.arg("--max-tokens-per-call-source").arg(max_tokens_per_call_source.as_str());
    }
    // (#1221) The reasoning check-in rate — a SEPARATE knob from the answer
    // bound above, because sampling a thought wants small and bounding an
    // answer wants large. (#2165) Same companion-source pattern as above.
    let (reasoning_checkpoint_interval, reasoning_checkpoint_interval_source) =
        darkmux_types::config_access::reasoning_checkpoint_interval_tokens_with_source();
    if let Some(n) = reasoning_checkpoint_interval {
        cmd.arg("--reasoning-checkpoint-interval").arg(n.to_string());
        cmd.arg("--reasoning-checkpoint-interval-source").arg(reasoning_checkpoint_interval_source.as_str());
    }
    // (#2171) The GENERATION check-in — bounds every call that does NOT
    // carry the reasoning bound above, not just reasoning ones. Fixes the
    // Devstral inactivity-timeout kill: pre-#2171 a non-thinking model's
    // whole dispatch carried the 10000-token answer bound with no check-in
    // at all once #2164 gated the reasoning check-in on `dispatch_has_reasoned`.
    // (#2171 rebase onto #2165) Same companion-source pattern as its two
    // siblings above.
    let (generation_checkpoint_interval, generation_checkpoint_interval_source) =
        darkmux_types::config_access::generation_checkpoint_interval_tokens_with_source();
    if let Some(n) = generation_checkpoint_interval {
        cmd.arg("--generation-checkpoint-interval").arg(n.to_string());
        cmd.arg("--generation-checkpoint-interval-source").arg(generation_checkpoint_interval_source.as_str());
    }
    // (#2190) The stall-recovery budget — how many useless turns (empty
    // `tool_calls`, or a runaway-reasoning cut) the runtime tolerates before
    // escalating out of local-tier. Pre-#2190 this was a hard-coded 2 with
    // no operator override; live evidence (#2190) was a Devstral dispatch
    // that hit the same shape on three consecutive turns at ~19k context
    // and had no knob to trade turns for completions. No `-source`
    // companion flag: unlike the per-call caps above, this budget isn't a
    // `BoundKind` the runtime stamps per-hit provenance for.
    warn_if_unparseable_u32("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES");
    if let Some(n) = darkmux_types::config_access::max_stall_recoveries() {
        cmd.arg("--max-stall-recoveries").arg(n.to_string());
    }
}


/// Configuration for building the docker-run argv vector.
/// (#842) This struct exists so `build_docker_run_argv` is a pure,
/// testable function — construct it from dispatch inputs, call once,
/// assert the full arg vector.
#[derive(Debug, Clone)]
pub struct DockerRunConfig {
    /// Unique container name for `docker ps` debugging.
    pub container_name: String,
    /// (#3200) The darkmux process starting this container, written as
    /// labels (`orphan_reaper::host_labels`) so `darkmux serve`'s reaper
    /// can tell a container whose host died unhandled. `None` (the host
    /// cannot read its own start time or machine uid) labels nothing, and
    /// the reaper leaves an unlabeled container alone.
    pub host_identity: Option<crate::orphan_reaper::HostIdentity>,
    /// Host path of the agent's workspace tree (mounted at /workspace).
    pub workspace: PathBuf,
    /// Host path for out-of-band bookkeeping (mounted at /darkmux-out).
    pub host_out: PathBuf,
    /// (#2295) `(host attachments dir, container path)` for each briefed mod
    /// that HAS attachments — bound read-only by
    /// `mod_attachment_mounts`. Empty on every dispatch that names no
    /// mod, and on a mod that carries no files.
    pub mod_attachment_mounts: Vec<(PathBuf, String)>,
    /// Whether to inject the darkmux-runtime binary into a non-default image.
    pub inject: bool,
    /// Path to the cached runtime binary (only used when `inject` is true).
    pub runtime_binary: Option<PathBuf>,
    /// (#3112) The arguments `runtime_binary` takes before the runtime's own
    /// (`run …`): `["runtime"]` when it is the darkmux executable, whose
    /// `runtime` subcommand is the runtime; empty for a standalone runtime.
    pub runtime_leading_args: Vec<String>,
    /// The Docker image to run (operator-supplied or resolved darkmux image).
    pub image: String,
    /// (Security audit, #2114 resume follow-up) The role id this dispatch
    /// runs as — passed to the container as `--role-id`, unconditionally,
    /// on EVERY dispatch (not just a resumed one), so the runtime can stamp
    /// it into every `checkpoint.json` write. `validate_resume_checkpoint`
    /// reads it back on a LATER `--resume-from` to refuse resuming a
    /// checkpoint recorded under a different role — before the container
    /// even spawns. Not secret (already visible in the container name and
    /// flow records), so plain argv/`ps` visibility is fine, same as
    /// `--model`.
    pub role_id: String,
    /// (#2386) This dispatch's execution — passed to the container as
    /// `--execution-id`. It is the `<execution>` half of every finding key
    /// `materialize_finding` files an accepted `create_finding` call under
    /// (`<execution_id>/<emit_seq>`), so handing it to the runtime is what
    /// lets `create_finding` return the REAL key the model must name in a
    /// later `create_mod`'s `for` — and what lets `create_mod` refuse a key
    /// this run never recorded and its brief never handed it. Before this,
    /// the only key-shaped text in a reviewer's context was the tool
    /// description's own example, which one seat copied onto six mods that
    /// linked to nothing. Not secret (it is already on every flow record),
    /// so plain argv visibility is fine.
    pub execution: ExecutionId,
    /// Resolved model name for the runtime CLI.
    pub model: String,
    /// Full system prompt (preamble + role prompt, specialist roles only).
    pub system_prompt: String,
    /// (#1038) The role's output JSON Schema, if it declares one. Passed to the
    /// runtime as `--response-schema` → LMStudio `response_format: json_schema`
    /// so the model is grammar-constrained. None ⇒ free-form output.
    pub output_schema: Option<serde_json::Value>,
    /// The operator's user message.
    pub message: String,
    /// Whether to request JSON envelope output from the runtime.
    pub json: bool,
    /// Allowed tools CSV (None = full catalog).
    pub allowed_tools: Option<Vec<String>>,
    /// Compaction config (may be modified by role override / utility model).
    pub compaction: crate::dispatch::CompactionDispatchArgs,
    /// Per-role feedback template overrides (empty map = no flag).
    pub feedback_templates: serde_json::Value,
    /// Host path bind-mounted at `/darkmux-cache` (the shared toolchain
    /// cache). Resolved + created at the call site so the inner verify loop
    /// reuses downloaded deps across dispatches (#703 Slice 3). `None` (#2916)
    /// for a job another machine submitted: no shared cache is mounted, so
    /// nothing it writes outlives its own container.
    pub cache_dir: Option<std::path::PathBuf>,
    /// (#1548) The resolved `feedback_injection` setting
    /// (`darkmux_types::config_access::feedback_injection()`), forwarded into
    /// the container as `-e DARKMUX_FEEDBACK_INJECTION=<true|false>`. Before
    /// #1548 this was never forwarded at all — `runtime/src/feedback.rs`
    /// read the raw env var straight off the host process, which `docker run`
    /// never received, so the container always saw it unset and injection was
    /// unconditionally on regardless of `config.json` or a host-side export.
    pub feedback_injection: bool,
    /// (#2094) The resolved `runtime.turn_delay_ms` setting
    /// (`darkmux_types::config_access::turn_delay_ms()`), forwarded into the
    /// container as `-e DARKMUX_TURN_DELAY_MS=<ms>` — the SAME #1548 pattern
    /// `feedback_injection` above uses (the runtime crate can't depend on
    /// `config_access`; the host does the tier resolution and always
    /// forwards its result, even at `0`). The unmanaged-endpoint single-shot path
    /// never sets this at all — it never builds a `DockerRunConfig`. An
    /// agentic-REMOTE dispatch (a tool-granting role on an endpoint
    /// profile, `remote_chat_url.is_some()` below) DOES build one and run
    /// the same container `loop_runner.rs` local dispatches use, so
    /// leaving this at the operator's configured value there would
    /// actually sleep between turns against an endpoint with no local GPU
    /// to rest — the call site force-overrides this field to `0` whenever
    /// the dispatch is agentic-remote, regardless of config (#2094 finding 4).
    pub turn_delay_ms: u64,
    /// (#2846, #2947) The resolved degeneracy-detector policy, forwarded as
    /// `-e DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY=<token>`. A resolved
    /// value, not re-read here: `build_docker_run_argv` cannot fail, and a
    /// bad policy is refused at the dispatch preflight instead of being
    /// forwarded as a guess.
    pub detection_policy: darkmux_types::config::DetectionPolicy,
    /// (#2094 finding 1) The resolved `runtime.inactivity_timeout_seconds`
    /// setting (`darkmux_types::config_access::inactivity_timeout_seconds()`),
    /// forwarded into the container as
    /// `-e DARKMUX_INACTIVITY_TIMEOUT_SECONDS=<n>` — the SAME #1548 pattern
    /// `feedback_injection` and `turn_delay_ms` above use. Before this field
    /// existed, the runtime's own soft-warning reader
    /// (`runtime/src/loop_runner.rs`) fell back to its unconditional 600s
    /// literal default on EVERY dispatch, silently diverging from an
    /// operator override the host-side watchdog (which reads the same
    /// config accessor directly, not through `docker run`) already honored
    /// — the runtime and the host disagreed about when "inactivity" starts.
    /// Always forwarded, matching the host's hard-kill value exactly.
    pub inactivity_timeout_seconds: u64,
    /// (#2165) WHICH tier resolved `inactivity_timeout_seconds` above —
    /// forwarded into the container as
    /// `-e DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE=<tier>`, the same
    /// value/source-companion pattern the CLI-flag-carried knobs use (see
    /// `apply_runtime_limit_flags`). The runtime reads it back at the same
    /// site it reads the value (`runtime/src/loop_runner.rs`'s
    /// `inactivity_bound`) so its soft-warning stderr line and the
    /// inactivity-approach signal can name the tier, not just the number.
    ///
    /// (#2480 review, finding 5) Typed as `InactivityBudgetSource`, not
    /// `config_access::Source`, so a `--timeout`-set budget can say so —
    /// see that enum's own doc.
    pub inactivity_timeout_seconds_source: InactivityBudgetSource,
    /// (#2114 finding 4, resolved #2110/#2109) Forwarded into the
    /// container as `-e DARKMUX_MAX_PAUSE_MS=<n>` so the runtime's own
    /// staleness ceiling (`runtime/src/pace.rs::max_pause_ms`) agrees with
    /// the SAME value the host-side thermal governor
    /// (`ThermalGovernorConfig::max_pause_ms`) uses to decide when a
    /// stalled pause hands off to the breaker — both sides now resolve
    /// from `darkmux_types::config_access::thermal_max_pause_ms()`
    /// (`env(DARKMUX_THERMAL_MAX_PAUSE_MS) > config.runtime.thermal.
    /// max_pause_ms > 900_000`), always forwarded rather than
    /// conditionally (matching `feedback_injection`/`turn_delay_ms`/
    /// `inactivity_timeout_seconds` above) now that the config field
    /// exists. `Option` is kept for signature stability across call sites
    /// that may not want to forward it, but the production call site
    /// below always sets `Some`.
    pub max_pause_ms_env: Option<u64>,
    /// (#1187) When Some, this dispatch's "brain" is a remote OpenAI-compatible
    /// endpoint rather than local LMStudio — passed to the container as
    /// `--chat-url`. Set for a role whose tool_palette grants at least one
    /// tool, OR for any role when `force_container` (#1199) opts a tool-less
    /// dispatch into the container path for bench-substrate consistency (a
    /// tool-less role otherwise stays on the light single-shot
    /// `dispatch_unmanaged` path). The URL itself never carries a credential
    /// (auth travels in a header, not the URL — see `remote_needs_auth`), so
    /// it's safe to include in this `Debug`-derived, test-asserted struct.
    pub remote_chat_url: Option<String>,
    /// (#1187) Whether the resolved remote endpoint declares an auth mechanism.
    /// When true, `build_docker_run_argv` adds `-i` (keep stdin open) and
    /// `--auth-header-stdin`, and the caller pipes the actual secret over the
    /// container's stdin immediately after spawn (see
    /// `write_remote_auth_header_stdin`) — never via a file or env var. This
    /// flag carries no secret material itself.
    pub remote_needs_auth: bool,
    /// (#3207) Whether the compactor's unmanaged endpoint declares auth: the
    /// container is kept on stdin (`-i`) and gets `--compactor-auth-header-stdin`,
    /// and the secret rides the same stdin blob as the brain's, under
    /// `compactor` (`write_auth_headers_stdin`). Carries no secret itself.
    pub compactor_needs_auth: bool,
    /// (#2902) The endpoint's declared request dialect, passed as
    /// `--dialect` ONLY when it differs from what the runtime assumes for the
    /// kind (`chat-completions` for a `--chat-url` brain, the LM Studio shape
    /// otherwise), so an existing config's argv is unchanged. It decides the
    /// completion-cap field the runtime sends.
    pub dialect: Option<darkmux_types::Dialect>,
    /// (#3833) `restarts` when the brain's endpoint does not continue a
    /// trailing assistant message, passed as `--assistant-prefill` so the
    /// runtime carries a cut-off turn forward as a note. `None` (the runtime
    /// continues, as it always did) leaves argv unchanged.
    pub assistant_prefill: Option<darkmux_types::AssistantPrefill>,
    /// The container's `--base-url` (the LMStudio-compatible
    /// chat-completions host it dials for a LOCAL-brain dispatch — see
    /// `runtime/src/lmstudio.rs::DEFAULT_BASE_URL`). `dispatch()` always
    /// sets it from `container_lmstudio_base_url` (#2904): the configured
    /// `lmstudio_url` translated for the container, or the mock-model
    /// harness's override verbatim (the harness's mechanism for exercising
    /// the real dispatch path with zero LMStudio/GPU involvement). `None`
    /// leaves the flag omitted, so the runtime falls back to its baked-in
    /// `http://host.docker.internal:1234/v1` default. Distinct
    /// from `remote_chat_url`: that field marks an agentic-REMOTE (hosted
    /// endpoint) brain and takes precedence when both are set, since
    /// `LmStudioClient::with_chat_url` overrides request routing outright
    /// (see `runtime/src/main.rs`'s client construction). Carries no secret
    /// material — safe on argv/`ps`, same as `--model`.
    pub base_url_override: Option<String>,
    /// (#1959 packet 2) Mount `/workspace` `:ro` instead of read-write —
    /// see `DispatchOpts::workspace_read_only`'s doc for why. `false`
    /// preserves the existing read-write mount for every caller that
    /// doesn't set it.
    pub workspace_read_only: bool,
    /// (#3461) The host `.git` directory to bind read-only at
    /// `/workspace/.git`, over the read-write workspace mount; `None` mounts
    /// none ([`read_only_git_dir`]).
    pub workdir_git_read_only: Option<PathBuf>,
    /// (#2114 finding 3) When true, pass `--resume
    /// <RESUME_CHECKPOINT_CONTAINER_PATH>` to the runtime — this dispatch
    /// reloads a `checkpoint.json` (written by a prior, interrupted
    /// dispatch) instead of starting from `system_prompt`/`message`.
    /// `false` (the default for every existing caller) preserves the
    /// pre-#2114 fresh-start behavior. The checkpoint lives in the
    /// out-dir mount now, NOT the workspace — see
    /// `RESUME_CHECKPOINT_CONTAINER_PATH`'s own doc for why, and for the
    /// still-unwired host-side requirement (pointing this dispatch's
    /// out-dir mount at the PRIOR dispatch's `host_out`) this flag alone
    /// does not yet satisfy. The CALLER verifies the checkpoint actually
    /// exists before setting this — the runtime fails loudly (exit 2)
    /// rather than silently starting fresh on a missing/corrupt one.
    pub resume_checkpoint: bool,
    /// (#3275) How the container reaches this machine as
    /// `host.docker.internal`, the name [`loopback_to_docker_host`] rewrites
    /// to: the platform's answer (`darkmux_platform`). `HostGateway` adds
    /// `--add-host=host.docker.internal:host-gateway`; `Builtin` adds nothing.
    pub container_host_access: darkmux_platform::ContainerHostAccess,
    /// (#3275) Which user the container runs as, from
    /// [`resolve_container_user`]: the operator's override, else the
    /// platform's answer. `Host` adds `--user=<uid>[:<gid>]` and
    /// `-e HOME=/tmp` (the image's home belongs to the image's own uid);
    /// `Image` adds nothing.
    pub container_user: darkmux_platform::ContainerUser,
    /// (#3561) A sandbox on the host's managed runtimes
    /// ([`dispatch_toolchain`]): its PATH, its environment additions (Node's
    /// listen preload) and its folders, read-only. Empty in a container, which keeps
    /// its image's.
    pub toolchain: darkmux_sandbox::toolchain::Toolchain,
}

/// (#3275) Which user the dispatch container runs as: the operator's
/// override (`runtime.container_user` / `DARKMUX_CONTAINER_USER`) when set,
/// else `platform`'s answer. An override that doesn't parse refuses the
/// dispatch, naming the setting, rather than falling back.
pub(crate) fn resolve_container_user(
    override_value: Option<&str>,
    platform: &dyn darkmux_platform::Platform,
) -> Result<darkmux_platform::ContainerUser> {
    match override_value {
        None => Ok(platform.container_user()),
        Some(v) => darkmux_platform::ContainerUser::parse(v).map_err(|why| {
            anyhow!("runtime.container_user (or DARKMUX_CONTAINER_USER): {why}")
        }),
    }
}


impl DockerRunConfig {
    /// (#1187, #3207) Whether the container reads an auth header from stdin:
    /// the hosted brain's, the unmanaged compactor's, or both.
    pub fn needs_stdin(&self) -> bool {
        self.remote_needs_auth || self.compactor_needs_auth
    }
}

/// (#842, #3112) The complete `docker` command for a dispatch: the program
/// (`docker`) at `[0]`, then `run`, its options, `--`, the image and the
/// runtime's arguments, as the sandbox backend renders [`dispatch_policy`].
/// Pure function — no I/O, no side effects.
///
/// The argv is a rendering for tests and records; the dispatch spawns the
/// backend's own `Command` (`container_command`), never one rebuilt from it.
pub fn build_docker_run_argv(config: &DockerRunConfig) -> Vec<String> {
    let (cmd, _) = darkmux_sandbox::SandboxBackend::run(&darkmux_sandbox::DockerBackend, &dispatch_policy(config));
    std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// (#3112) What a dispatch container may see and do. Every sandbox is
/// removed when it exits, drops every capability, cannot gain privileges
/// and has an init as PID 1 (#2481: docker's tini reaps the orphans #2215's
/// bash-tool group kill can leave, which would otherwise zombie against the
/// pids limit for the container's lifetime); the dispatch adds:
/// - the coder container's limits (#839);
/// - the labels naming the darkmux process that started it, for `darkmux
///   serve`'s reaper (#3200);
/// - stdin only when the container reads its remote auth secret from it
///   (#1187);
/// - the workspace (read-only for a crawl, #1959) and out-dir, a
///   `--workdir` checkout's `.git` read-only over the workspace (#3461),
///   each briefed mod's attachments read-only (#2295), the shared toolchain
///   cache (#703: a real host bind, so caches outlive the `--rm` container),
///   and the injected runtime binary read-only for a non-default image;
/// - the host's settings the runtime reads ([`forwarded_env`]), and a
///   `HOME` the container user owns;
/// - `host.docker.internal` where the platform says the engine lacks it,
///   and the resolved container user (#3275).
pub fn dispatch_policy(config: &DockerRunConfig) -> SandboxPolicy {
    dispatch_policy_for(config, &darkmux_sandbox::DockerBackend)
}

/// [`dispatch_policy`] for `backend`: every in-sandbox path is where it
/// places the mount (#3112 step 2).
pub(crate) fn dispatch_policy_for(config: &DockerRunConfig, backend: &dyn darkmux_sandbox::SandboxBackend) -> SandboxPolicy {
    let mut mounts = volume_mounts(&config.workspace, &config.host_out, config.workspace_read_only).to_vec();
    // (#3112 step 2) Where the sandbox sees the workspace and the out-dir.
    let (ws_at, out_at) = (backend.place(&mounts[0]), backend.place(&mounts[1]));
    mounts.extend(workdir_git_read_only_mount(config.workdir_git_read_only.as_deref()));
    mounts.extend(mod_attachment_mounts(&config.mod_attachment_mounts));
    // (#3561) A sandbox on the host's managed Node, read-only where it is.
    mounts.extend(crate::contained_command::toolchain_mounts(&config.toolchain));
    let mut env: Vec<(String, String)> = config.toolchain.path.iter().map(|p| ("PATH".to_string(), p.clone())).collect();
    if let Some(cache) = &config.cache_dir {
        let (mount, cache_env) = cache_mount_placed(cache, backend);
        mounts.push(mount);
        env.extend(cache_env);
    }
    env.extend(forwarded_env(config));
    // (#3112 step 2) A runtime that cannot assume its container paths is told them.
    if ws_at != mounts[0].at {
        env.push(("DARKMUX_RUNTIME_WORKSPACE".to_string(), ws_at));
        // (#3654) And where the mod store is, which its brief names a mod's
        // attachments under (`brief_refs::attachments_seen`), never by path.
        env.extend(mod_store_env(&config.mod_attachment_mounts));
    }
    if out_at != mounts[1].at {
        env.push(("DARKMUX_RUNTIME_OUT_DIR".to_string(), out_at.clone()));
    }
    let injected = config.runtime_binary.as_deref().filter(|_| config.inject).map(runtime_injection_mount);
    let entrypoint = injected.as_ref().map(|m| backend.place(m));
    mounts.extend(injected);
    let user = config.container_user.docker_user();
    // The image's home belongs to the image's own user.
    env.extend(user.iter().map(|_| ("HOME".to_string(), "/tmp".to_string())));
    // (#3561) A managed runtime's additions (Node's listen preload).
    config.toolchain.append_env(&mut env);
    SandboxPolicy {
        name: config.container_name.clone(),
        image: config.image.clone(),
        network: Network::Default,
        // (#3112) `sandbox.memory`, default `4g`, under every backend.
        limits: Limits { memory: Some(darkmux_types::config_access::sandbox_memory()), pids: Some(DOCKER_PIDS_LIMIT) },
        labels: config.host_identity.iter().flat_map(crate::orphan_reaper::host_labels).map(|l| split_kv(&l)).collect(),
        mounts,
        ports: Vec::new(),
        stdin: config.needs_stdin(),
        host_services: endpoint_ports(config),
        // Refused even before they listen: a daemon started after the
        // dispatch is planned (the profile's listing missed it).
        refused_ports: darkmux_types::config_enum::darkmux_service_ports(),
        host_alias: (config.container_host_access == darkmux_platform::ContainerHostAccess::HostGateway)
            .then(|| "host.docker.internal".to_string()),
        user,
        env,
        workdir: None,
        entrypoint,
        // (#3112) The runtime's own arguments after any its program takes
        // first (`darkmux runtime run …`).
        command: config.runtime_leading_args.iter().cloned().chain(runtime_args(config, &out_at)).collect(),
        // (#3834) A managed runtime that runs a server of its own (PostgreSQL).
        local_server: config.toolchain.local_server,
    }
}

/// The port the runtime's model client dials when it is passed no
/// `--base-url` (`runtime/src/lmstudio.rs`'s `DEFAULT_BASE_URL`).
const RUNTIME_DEFAULT_MODEL_PORT: u16 = 1234;

/// The ports of the endpoints a dispatch's runtime dials on this machine,
/// sorted: its model server (`--base-url`, else the runtime's default, which
/// names this host) when it dials one ([`dials_model_server`]), a brain's
/// `--chat-url` and an unmanaged compactor's (a compactor with a model),
/// each at the port its URL names or its scheme's, when its host is this
/// machine ([`host_is_this_machine`]). A sandbox on the host is given these
/// of this host's services and no other.
fn endpoint_ports(config: &DockerRunConfig) -> Vec<u16> {
    let here = |url: &&str| host_is_this_machine(url, this_hosts_name().as_deref(), is_own_address);
    let model_server = dials_model_server(config);
    let compactor = config.compaction.compactor_chat_url.as_deref().filter(|_| config.compaction.compactor_model.is_some());
    let base = config.base_url_override.as_deref().filter(|_| model_server);
    let urls = [base, config.remote_chat_url.as_deref(), compactor];
    let named = urls.into_iter().flatten().filter(here).filter_map(darkmux_types::endpoint::url_port);
    let default = (model_server && config.base_url_override.is_none()).then_some(RUNTIME_DEFAULT_MODEL_PORT);
    let mut ports: Vec<u16> = named.chain(default).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// (#3855) Whether the runtime dials its model server (`--base-url`, or
/// its default): the brain does when it has no `--chat-url`, the compactor
/// when it has a model and no `--compactor-chat-url` (the runtime's
/// `build_clients`; a compactor with no model never compacts). A hosted,
/// Flint or Tensorfold brain with no LM Studio compactor never does.
fn dials_model_server(config: &DockerRunConfig) -> bool {
    let compaction = &config.compaction;
    config.remote_chat_url.is_none() || (compaction.compactor_model.is_some() && compaction.compactor_chat_url.is_none())
}

/// Whether `url`'s host is this machine, read as the runtime's WHATWG URL
/// parser reads it ([`runtime_host`]): `localhost`, a loopback or
/// unspecified address in any spelling (an IPv4-mapped one included), an
/// address of this host (`own`), or this host's `name`, with or without
/// `.local`, in any case. Never a multicast or broadcast address. No name is
/// looked up.
pub(crate) fn host_is_this_machine(url: &str, name: Option<&str>, own: impl Fn(std::net::IpAddr) -> bool) -> bool {
    match runtime_host(url) {
        Some(RuntimeHost::Ip(ip)) => ip_is_this_machine(ip, own),
        Some(RuntimeHost::Name(host)) => host == "localhost" || name.is_some_and(|n| same_host_name(&host, n)),
        None => false,
    }
}

/// A URL's host as the runtime reads it.
#[derive(Debug, PartialEq)]
enum RuntimeHost {
    Ip(std::net::IpAddr),
    /// A domain, lowercased, without one trailing dot.
    Name(String),
}

/// `url`'s host as a WHATWG URL parser (the runtime's) reads it for an
/// `http` URL: an IPv6 literal in brackets (no zone), else the host
/// lowercased, an IPv4 address when it ends in a number ([`whatwg_ipv4`]),
/// else a name. `None` for no host, a host the parser refuses, a
/// percent-encoded one (`url_host` refuses it: the runtime would decode it,
/// so such a URL is given no port, failing closed), or a URL any client
/// might read differently (a backslash, which WHATWG reads as `/`, or a
/// character that is not printable ASCII).
fn runtime_host(url: &str) -> Option<RuntimeHost> {
    if url.chars().any(|c| c == '\\' || !c.is_ascii_graphic()) {
        return None;
    }
    let hostport = darkmux_types::endpoint::url_host(url)?;
    match hostport.strip_prefix('[') {
        Some(v6) => bracketed_host(v6),
        None => plain_host(&hostport),
    }
}

/// An IPv6 literal's host, `v6` being what follows its `[`: the address up
/// to `]`, with no zone (WHATWG refuses one). `None` when it does not read.
fn bracketed_host(v6: &str) -> Option<RuntimeHost> {
    let (inside, _) = v6.split_once(']')?;
    inside.parse::<std::net::Ipv6Addr>().ok().map(|a| RuntimeHost::Ip(a.into()))
}

/// A host that is not an IPv6 literal, `hostport` with any `:port`:
/// lowercased, an IPv4 address when it ends in a number ([`whatwg_ipv4`],
/// `None` when that parser refuses it), else a name without one trailing
/// dot. `None` for an empty host.
fn plain_host(hostport: &str) -> Option<RuntimeHost> {
    let host = hostport.split_once(':').map_or(hostport, |(h, _)| h).to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    match whatwg_ipv4(&host) {
        Some(parsed) => parsed.map(|a| RuntimeHost::Ip(a.into())),
        None => Some(RuntimeHost::Name(host.strip_suffix('.').unwrap_or(&host).to_string())),
    }
}

/// The WHATWG URL standard's IPv4 parser over a host: `None` when the host
/// does not end in a number (it is a name); else the address, or `None`
/// inside when the parser refuses it. One to four dot-separated parts (one
/// trailing dot allowed), each decimal, `0x` hex or `0`-led octal; every
/// part but the last at most 255, the last filling the bytes left.
fn whatwg_ipv4(host: &str) -> Option<Option<std::net::Ipv4Addr>> {
    let mut parts: Vec<&str> = host.split('.').collect();
    if parts.len() > 1 && parts.last() == Some(&"") {
        parts.pop();
    }
    let last = parts.last()?;
    if !(!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit())) && ipv4_number(last).is_none() {
        return None;
    }
    Some(ipv4_from_parts(&parts))
}

/// The address `parts` (each an IPv4 number) spell, or `None` when the
/// parser refuses them.
fn ipv4_from_parts(parts: &[&str]) -> Option<std::net::Ipv4Addr> {
    if parts.len() > 4 {
        return None;
    }
    let numbers = parts.iter().map(|p| ipv4_number(p)).collect::<Option<Vec<u64>>>()?;
    let (last, leading) = numbers.split_last()?;
    if leading.iter().any(|n| *n > 255) || *last >= 1u64 << (8 * (5 - numbers.len())) {
        return None;
    }
    let value = leading.iter().enumerate().fold(*last, |acc, (i, n)| acc + (n << (8 * (3 - i))));
    Some(std::net::Ipv4Addr::from(u32::try_from(value).ok()?))
}

/// One part of a WHATWG IPv4 address: `0x` (or `0X`) hex, `0`-led octal,
/// else decimal; `0x` alone is 0. `None` for an empty part or a digit its
/// radix does not have.
fn ipv4_number(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    let (digits, radix) = match part.get(..2) {
        Some("0x") | Some("0X") => (&part[2..], 16),
        _ if part.len() >= 2 && part.starts_with('0') => (&part[1..], 8),
        _ => (part, 10),
    };
    if digits.is_empty() {
        return Some(0);
    }
    if !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u64::from_str_radix(digits, radix).ok()
}

/// Whether `ip` (an IPv4-mapped one read as its IPv4 address) is a loopback
/// or unspecified address, or one `own` says is this host's; never a
/// multicast or broadcast one.
fn ip_is_this_machine(ip: std::net::IpAddr, own: impl Fn(std::net::IpAddr) -> bool) -> bool {
    let ip = ip.to_canonical();
    if ip.is_multicast() || matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast()) {
        return false;
    }
    ip.is_loopback() || ip.is_unspecified() || own(ip)
}

/// Whether two host names are one, ignoring case and a `.local` suffix.
fn same_host_name(a: &str, b: &str) -> bool {
    let bare = |n: &str| {
        let n = n.trim_end_matches('.').to_ascii_lowercase();
        n.strip_suffix(".local").map(str::to_string).unwrap_or(n)
    };
    bare(a) == bare(b)
}

/// Whether `ip` is an address one of this host's interfaces holds: never a
/// multicast or broadcast address (a subnet's broadcast is one a socket can
/// bind, so a bind test would take it for this host's).
pub(crate) fn is_own_address(ip: std::net::IpAddr) -> bool {
    own_addresses().contains(&ip)
}

/// Every address this host's interfaces hold (`getifaddrs`): unicast only,
/// the loopback included. Empty where it cannot be read.
#[cfg(unix)]
pub(crate) fn own_addresses() -> Vec<std::net::IpAddr> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list it allocates to `head`, freed below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut at = head;
    while !at.is_null() {
        // SAFETY: `at` is a node of the list getifaddrs returned, live until freeifaddrs.
        let node = unsafe { &*at };
        found.extend(sockaddr_ip(node.ifa_addr));
        at = node.ifa_next;
    }
    // SAFETY: `head` came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
    found
}

#[cfg(not(unix))]
pub(crate) fn own_addresses() -> Vec<std::net::IpAddr> {
    Vec::new()
}

/// The IP address a `sockaddr` holds, when it is an IPv4 or IPv6 one.
#[cfg(unix)]
fn sockaddr_ip(addr: *const libc::sockaddr) -> Option<std::net::IpAddr> {
    if addr.is_null() {
        return None;
    }
    // SAFETY: a non-null `ifa_addr` points at a sockaddr whose family says
    // which struct it is; each is read only as that struct.
    unsafe {
        match i32::from((*addr).sa_family) {
            libc::AF_INET => {
                let v4 = &*(addr as *const libc::sockaddr_in);
                Some(std::net::IpAddr::from(u32::from_be(v4.sin_addr.s_addr).to_be_bytes()))
            }
            libc::AF_INET6 => {
                let v6 = &*(addr as *const libc::sockaddr_in6);
                Some(std::net::IpAddr::from(v6.sin6_addr.s6_addr))
            }
            _ => None,
        }
    }
}

/// This host's own name, as the kernel has it.
#[cfg(unix)]
fn this_hosts_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `len` bytes; gethostname writes at most
    // that many and the result is read only up to its first NUL.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).ok().map(str::to_string).filter(|s| !s.is_empty())
}

#[cfg(not(unix))]
fn this_hosts_name() -> Option<String> {
    None
}

/// `KEY=value` as its two halves (a value may hold `=`).
fn split_kv(kv: &str) -> (String, String) {
    let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
    (k.to_string(), v.to_string())
}

/// The host's resolved settings the runtime reads, each `KEY=value`, in
/// order.
fn forwarded_env(config: &DockerRunConfig) -> Vec<(String, String)> {
    let mut env: Vec<String> = Vec::new();
    // (#1548) Forward the resolved `feedback_injection` setting into the
    // container — the piece that was missing pre-#1548: the config accessor
    // existed nowhere, and even a host-side `export DARKMUX_FEEDBACK_INJECTION=0`
    // never reached `docker run` (only the three cache vars above did), so
    // `runtime/src/feedback.rs`'s reader always saw the var unset and
    // injection was unconditionally on. Always emitted (not gated) so the
    // container's own default-true reading is overridden by the HOST's
    // resolved value on every dispatch, not just when the operator overrides.
    env.push(format!("DARKMUX_FEEDBACK_INJECTION={}", config.feedback_injection));

    // (#2094) Forward the resolved `turn_delay_ms` setting into the
    // container — the SAME #1548 pattern as `feedback_injection` above.
    // Always emitted, including at `0` (no rest, the pre-existing
    // behavior), so the container's reader never has to guess whether an
    // absent var means "not configured" or "the host forgot to forward it."
    env.push(format!("DARKMUX_TURN_DELAY_MS={}", config.turn_delay_ms));

    // (#2846) Forward the resolved degeneracy-detector policy — the SAME
    // #1548 pattern as `turn_delay_ms` above, and always emitted so the
    // container never has to guess whether an absent var means "default" or
    // "the host forgot". The runtime reads this in
    // `runtime/src/detection.rs`, which is declared there rather than shared
    // because that crate is independent of this workspace.
    env.push(format!(
        "DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY={}",
        config.detection_policy.as_str()
    ));

    // (#2094 finding 1) Forward the resolved `inactivity_timeout_seconds`
    // setting — the SAME #1548 pattern as `feedback_injection` and
    // `turn_delay_ms` above. Always emitted so the runtime's soft-warning
    // detector (`runtime/src/loop_runner.rs`) reads the SAME budget the
    // host-side hard-kill watchdog uses, instead of silently falling back
    // to its own unconditional 600s literal on every dispatch regardless
    // of an operator override.
    env.push(format!(
        "DARKMUX_INACTIVITY_TIMEOUT_SECONDS={}",
        config.inactivity_timeout_seconds
    ));
    // (#2165) Companion source var — see `inactivity_timeout_seconds_source`'s
    // own doc.
    env.push(format!(
        "DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE={}",
        config.inactivity_timeout_seconds_source.as_str()
    ));

    // (#2114 finding 4, resolved #2110/#2109) Forward the resolved
    // runtime.thermal.max_pause_ms value — see `max_pause_ms_env`'s own
    // doc. `Option` stays the argv-building contract (kept `if let` rather
    // than unconditional, so a future non-production caller that leaves
    // this `None` still gets the container's own DEFAULT_MAX_PAUSE_MS).
    if let Some(max_pause_ms) = config.max_pause_ms_env {
        env.push(format!("DARKMUX_MAX_PAUSE_MS={max_pause_ms}"));
    }

    env.iter().map(|kv| split_kv(kv)).collect()
}

/// The runtime's own arguments: everything after the image.
/// `out_at` is where the sandbox sees the out-dir.
fn runtime_args(config: &DockerRunConfig, out_at: &str) -> Vec<String> {
    let mut args = vec!["run".to_string(), "--model".to_string(), config.model.clone()];
    // (Security audit, #2114 resume follow-up) Unconditional — every
    // dispatch, resumed or not, stamps its role id into every
    // checkpoint.json write, so a LATER --resume-from has something to
    // check. See `DockerRunConfig::role_id`'s own doc.
    args.push("--role-id".to_string());
    args.push(config.role_id.clone());
    // (#2386) Unconditional, same as `--role-id`: the runtime needs its own
    // finding-key namespace on every dispatch, not only on a crawl — any
    // role with the `create_finding`/`create_mod` palette mints keys.
    args.push("--execution-id".to_string());
    args.push(config.execution.to_string());
    args.push("--system".to_string());
    args.push(config.system_prompt.clone());
    // (#1038) Role-declared output schema → runtime `--response-schema` →
    // LMStudio json_schema response_format (grammar-constrained output).
    if let Some(schema) = &config.output_schema {
        if let Ok(s) = serde_json::to_string(schema) {
            args.push("--response-schema".to_string());
            args.push(s);
        }
    }
    // (#386) The message goes via the out-dir mount (`--prompt-file`), NOT argv,
    // so a substantial brief can't hit ARG_MAX or show up in `ps`. The host
    // wrote it to `<host_out>/.prompt.txt` before this runs.
    args.push("--prompt-file".to_string());
    args.push(PROMPT_FILE_CONTAINER_PATH.replacen(OUT_DIR_CONTAINER_PATH, out_at, 1));

    // (#2114) Resume: the checkpoint lives inside `config.workspace` itself
    // (see `RESUME_CHECKPOINT_CONTAINER_PATH`'s doc), already visible at
    // this fixed container path once `volume_mounts` above binds it —
    // no extra mount needed.
    if config.resume_checkpoint {
        args.push("--resume".to_string());
        args.push(RESUME_CHECKPOINT_CONTAINER_PATH.replacen(OUT_DIR_CONTAINER_PATH, out_at, 1));
    }

    // The container's local-brain base URL (#2904: the configured
    // `lmstudio_url` translated for Docker, or the mock-model harness's
    // override). Emitted whenever set — even alongside `remote_chat_url` below,
    // since `--chat-url` (when present) wins request routing in the runtime's
    // client construction (`with_chat_url` overrides `base_url` outright), so
    // there's no ordering hazard in also passing `--base-url` for the
    // compactor client, which never honors `--chat-url` (see
    // `runtime/src/main.rs`'s `compactor_client` construction).
    args.extend(runtime_endpoint_and_shape_args(config));

    args
}

/// The runtime's endpoint, output-shape, tool, compaction and feedback
/// arguments.
fn runtime_endpoint_and_shape_args(config: &DockerRunConfig) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(url) = &config.base_url_override {
        args.push("--base-url".to_string());
        args.push(url.clone());
    }

    if config.json {
        args.push("--json".to_string());
    }

    if let Some(allowed) = config.allowed_tools.as_ref() {
        args.push("--allowed-tools".to_string());
        args.push(allowed.join(","));
    }

    // (#1187) Agentic-remote: this dispatch's brain is a remote OpenAI-compat
    // endpoint, not local LMStudio. The URL carries no secret (auth travels
    // in a header — see `remote_needs_auth` below), so it's fine directly on
    // argv/`ps`, same as `--model`.
    if let Some(url) = &config.remote_chat_url {
        args.push("--chat-url".to_string());
        args.push(url.clone());
        if config.remote_needs_auth {
            args.push("--auth-header-stdin".to_string());
        }
    }
    if let Some(dialect) = config.dialect {
        args.push("--dialect".to_string());
        args.push(dialect.as_str().to_string());
    }
    if let Some(prefill) = config.assistant_prefill {
        args.push("--assistant-prefill".to_string());
        args.push(prefill.as_str().to_string());
    }

    // Compaction flags (#368) — delegated to `apply_compaction_flags`, the
    // single source of truth. Each must stay byte-for-byte identical to the
    // runtime's accepted flag names (runtime/src/main.rs rejects an unknown
    // flag with exit 2); None ⇒ flag omitted ⇒ runtime default.
    apply_compaction_flags(&mut args, &config.compaction);
    apply_compactor_endpoint_flags(&mut args, &config.compaction, config.compactor_needs_auth);

    // Feedback templates (if a non-empty object). Guarded so a non-object
    // Value can't panic this pure function.
    if config
        .feedback_templates
        .as_object()
        .is_some_and(|o| !o.is_empty())
    {
        args.push("--feedback-templates-json".to_string());
        args.push(serde_json::to_string(&config.feedback_templates).unwrap_or_default());
    }

    args
}

/// (#2904) The LMStudio base URL the dispatch container dials, as the
/// runtime's `--base-url` (an OpenAI-compat `/v1` root; the runtime appends
/// `/chat/completions`).
///
/// An explicit override (the mock-model harness) wins, verbatim. Otherwise
/// it is the SAME resolved `lmstudio_url` the host-side single-shot path
/// reads (`config_access::lmstudio_url`, env > config.json > default),
/// normalized to `/v1` by the shared `darkmux_types::endpoint::lmstudio_v1_base`, then
/// rewritten for the container's view of the network by
/// [`loopback_to_docker_host`]. This is a networking translation only; it
/// says nothing about where the endpoint is.
///
/// (#3827) A configured URL with no `scheme://` refuses the dispatch, naming
/// where it was set and the form (`config_access::lmstudio_url_problem`, the
/// check every preflight and doctor make). It used to omit the flag, leaving
/// the runtime on its own default, `host.docker.internal`, which only Docker
/// resolves: under a host sandbox every agentic dispatch then failed on its
/// first model call. The preflight refuses it first; this holds a caller
/// that ran none.
///
/// Before #2904 the flag was emitted only for the override, so an operator
/// on a non-default port had it honored by single-shot calls but not by
/// agentic dispatches, which kept dialing the runtime's `:1234` default.
pub(crate) fn container_lmstudio_base_url(
    override_url: Option<&str>,
    kind: darkmux_sandbox::BackendKind,
) -> Result<String> {
    if let Some(url) = override_url {
        return Ok(url.to_string());
    }
    let (configured, source) = darkmux_types::config_access::lmstudio_url_with_source();
    if let Some(problem) = darkmux_types::config_access::lmstudio_url_problem_of(&configured, source) {
        bail!("darkmux dispatch: refusing to start: {problem}");
    }
    let base = darkmux_types::endpoint::lmstudio_v1_base(&configured);
    Ok(url_for(&base, kind))
}

/// (#2902) The `--dialect` the container gets for a target: only a declared
/// dialect that differs from what the runtime already assumes for the kind
/// (`chat-completions` for a `--chat-url` brain), so every existing config's
/// argv is byte-identical.
pub(crate) fn container_dialect_flag(t: &crate::target::Target) -> Option<darkmux_types::Dialect> {
    (t.dialect != t.kind.default_dialect()).then_some(t.dialect)
}

/// (#3833) The `--assistant-prefill` the container gets for the target that
/// staffs it: only `restarts`, the one value that differs from what the
/// runtime does without the flag, so a dispatch on LM Studio (or with no
/// target) has byte-identical argv. Never for a `messages` endpoint, whose
/// dialect carries a cut-off turn forward itself.
pub(crate) fn container_assistant_prefill_flag(
    t: Option<&crate::target::Target>,
) -> Option<darkmux_types::AssistantPrefill> {
    let t = t?;
    let restarts = t.assistant_prefill == darkmux_types::AssistantPrefill::Restarts;
    (restarts && t.dialect != darkmux_types::Dialect::Messages).then_some(t.assistant_prefill)
}

/// (#2902 review C3) What an agentic-hosted target puts on the container's
/// argv: its chat URL (`--chat-url`) and, when declared and non-default, its
/// dialect (`--dialect`). `(None, None)` for a managed dispatch, whose
/// container dials `--base-url`.
///
/// (#3209) The chat URL is dialed from inside the container, so a host that
/// means this machine gets the same rewrite as the LM Studio base URL
/// ([`loopback_to_docker_host`]). It is a transport detail: the endpoint's
/// recorded address stays the one the operator wrote.
pub(crate) fn agentic_brain_flags(
    agentic: Option<&crate::target::Target>,
    kind: darkmux_sandbox::BackendKind,
) -> (Option<String>, Option<darkmux_types::Dialect>) {
    match agentic {
        Some(t) => (Some(url_for(&t.chat_url, kind)), container_dialect_flag(t)),
        None => (None, None),
    }
}

/// (#3112 step 2) `url` as a `kind` sandbox dials it: unchanged under a
/// backend whose sandbox shares this host's loopback (Seatbelt and Landlock
/// run on the host itself), else [`loopback_to_docker_host`]. `kind` is the
/// backend the dispatch resolved and launches (`RuntimeImage::kind`), never
/// `runtime.sandbox` read again.
fn url_for(url: &str, kind: darkmux_sandbox::BackendKind) -> String {
    if kind.on_host() {
        url.to_string()
    } else {
        loopback_to_docker_host(url)
    }
}

/// Rewrite a host that means "this machine" in `url` to
/// `host.docker.internal` (Docker Desktop's name for the host, which the
/// runtime's baked-in default already relies on), because inside the
/// container that same host names the container itself. "This machine" is
/// `localhost` (any case), all of `127.0.0.0/8`, the unspecified `0.0.0.0`
/// and `[::]`, and IPv6 loopback in any spelling (`[::1]`,
/// `[0:0:0:0:0:0:0:1]`). Scheme, userinfo, port and path are kept. Any
/// other URL, including one with no `scheme://`, is returned unchanged.
fn loopback_to_docker_host(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    // Userinfo ends at the LAST `@` of the authority.
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => authority.split_at(i + 1),
        None => ("", authority),
    };
    // `[v6]:port` keeps its colons inside the brackets; split the port off
    // after the closing bracket, else at the last `:`.
    let (host, port) = if hostport.starts_with('[') {
        match hostport.find(']') {
            Some(i) => hostport.split_at(i + 1),
            None => (hostport, ""),
        }
    } else {
        match hostport.rfind(':') {
            Some(i) => hostport.split_at(i),
            None => (hostport, ""),
        }
    };
    if !host_means_this_machine(host) {
        return url.to_string();
    }
    format!("{scheme}://{userinfo}host.docker.internal{port}{path}")
}

/// See [`loopback_to_docker_host`] for the set: the one rule in
/// `darkmux_types::endpoint`, shared with the data boundary (#316).
fn host_means_this_machine(host: &str) -> bool {
    darkmux_types::endpoint::host_means_this_machine(host)
}


/// Construct the dispatch `Command` from [`build_docker_run_argv`]'s output.
/// That vector is a FULL command — the program (`docker`) at `[0]` followed by
/// its arguments — so the program comes from `argv[0]` and the arguments from
/// `argv[1..]`. Passing the whole vector as arguments was the #975 regression:
/// it ran `docker docker run …`, which docker rejects with exit 125, killing
/// every internal-runtime dispatch. `build_docker_run_argv` always emits at
/// least the program and `run`, so `argv[0]` is guaranteed present.
#[cfg(test)]
fn docker_command_from_argv(argv: &[String]) -> Command {
    debug_assert!(
        !argv.is_empty(),
        "build_docker_run_argv must emit at least the program name"
    );
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd
}


/// Warn (don't abort) if a runtime-limit env var is set to a non-`u32` —
/// keeps the dispatch alive on operator typos while surfacing the issue.
/// The resolved value comes from `config_access` (which falls an unparseable
/// env through to the config / unset tier), so this is purely the typo nudge.
/// (#457 / #661 Slice 4)
fn warn_if_unparseable_u32(var: &str) {
    if let Ok(raw) = std::env::var(var) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed.parse::<u32>().is_err() {
            eprintln!(
                "darkmux dispatch: {var}=`{raw}` is not a positive integer; \
                 ignoring it (falling through to config / runtime default). (#457)"
            );
        }
    }
}

/// (#717, unified onto `darkmux_flow::BookendGuard` in #1230 Packet 0)
/// Bookend guard for the internal dispatch lifecycle. Once `dispatch.start`
/// is emitted, the dispatch can still `?`-return before the clean
/// `dispatch.complete` (runtime-binary extraction, container spawn, or
/// `wait_with_output` failing) — or panic. Without a terminal record that
/// leaves an orphaned start; since #714 stamped `mission_id` on it, the
/// orphan now groups under its mission and would render as perpetually
/// in-flight. This guard fires a `dispatch.error` terminal record on `Drop`
/// unless the dispatch ended through [`close`](Self::close), so every start
/// has a matching terminal event. The clean path (and the container-ran-but-
/// failed path, which emits its own `dispatch.error`) ends in `close()`,
/// which writes that record and disarms the guard, so a dispatch that
/// reached its own terminal record is never counted twice.
///
/// A thin wrapper: this is a flat, depth-≤1 case of the generic
/// `darkmux_flow::BookendGuard` stack (one dispatch, one open unit) — the
/// `open`/`close` bookkeeping and the Drop-time abort emission both live in
/// `darkmux-flow` now, shared with the review→dispatch bridge
/// (`darkmux-lab::lab::review` + the now-deleted dedicated review
/// launcher's `with_dispatch_bookends`), which bracketed a review run in the canonical
/// `dispatch start`/`dispatch complete`/`dispatch error` record — the review
/// module retired its own per-run task/step/ruling vocabulary in #1349/#1434
/// and now relies on that outer wrap for liveness. Emits through the
/// process-wide default sink (`darkmux_flow::record`) — same as every other
/// record on this dispatch path — so, unlike the review bridge, there's no
/// injected `ReviewEmitter` to bridge and no re-lending concern.
struct DispatchBookendGuard<'a> {
    inner: darkmux_flow::DynBookendGuard<'a>,
}

/// The unit id/kind this guard always opens/closes under — a flat guard
/// only ever has one open unit, so the id is a constant rather than
/// something derived per-call.
const DISPATCH_BOOKEND_UNIT: &str = "dispatch";

impl<'a> DispatchBookendGuard<'a> {
    fn new(
        sink: &'a mut dyn darkmux_flow::BookendSink,
        role_id: String,
        session: SessionId,
        execution: ExecutionId,
        model: String,
        phase_id: Option<String>,
        // (#1959) Same provenance merge as every other record this
        // dispatch's flow-record surface emits — see `merge_record_context`'s
        // doc. `None` for every caller that doesn't set
        // `DispatchOpts::record_context`.
        record_context: Option<darkmux_flow::payload::RecordContext>,
    ) -> Self {
        let on_abort = move |_id: &str, _kind: &str| {
            // Best-effort, same as every other emit on this path: a
            // flow-sink write problem must not mask the original error
            // propagating out.
            let mut payload = darkmux_flow::Payload::DispatchError(DispatchEndPayload::aborted(None));
            merge_record_context(&mut payload, &record_context);
            crate::dispatch::build_dispatch_record(
                darkmux_flow::Level::Error,
                &role_id,
                &session,
                &execution,
                Some(&model),
                phase_id.as_deref(),
                payload,
            )
        };
        Self { inner: darkmux_flow::BookendGuard::new(sink, on_abort) }
    }

    /// Arm the guard and emit `started` (the `dispatch.start` record).
    fn open(&mut self, started: darkmux_flow::FlowRecord) {
        self.inner.open(DISPATCH_BOOKEND_UNIT, DISPATCH_BOOKEND_UNIT, started);
    }

    /// Emit `finished` (the `dispatch.complete`/`dispatch.error` record)
    /// and disarm — the guard's Drop backstop never double-counts a
    /// dispatch that reached this call.
    fn close(&mut self, finished: darkmux_flow::FlowRecord) {
        self.inner.close(DISPATCH_BOOKEND_UNIT, finished);
    }
}

/// (#888) Reclaims the auto-allocated dispatch workspace on an error/panic
/// exit, so repeated failed dispatches don't accumulate throwaway scratch
/// trees in `/tmp` (a slow disk/inode DoS). ARMED only for the auto-tempdir
/// case — an operator `--workdir` is NEVER touched (`workspace` is `None`).
/// `disarm`ed once the container has run to its terminal record, so a
/// completed dispatch's workspace is retained for inspection (status quo).
/// On the #889 wait-error path the container is explicitly killed before
/// this guard drops, so the reclaim is safe. On a PANIC mid-dispatch the
/// container may still be live (a `Child` is not killed on drop; the watchdog
/// reaps it independently via `--rm`), so the `remove_dir_all` is a
/// best-effort race there — an accepted edge for a `/tmp` scratch tree on an
/// abnormal path.
/// host_out (trajectory/metrics) is deliberately NOT cleaned even on error:
/// failed-dispatch forensics stay debuggable; only the potentially-large
/// scratch tree is reclaimed.
struct AutoWorkspaceCleanup {
    /// `Some(path)` only for an auto-allocated tempdir workspace; `None` for
    /// an operator `--workdir`, which is never cleaned.
    workspace: Option<PathBuf>,
    armed: bool,
}

impl AutoWorkspaceCleanup {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AutoWorkspaceCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(path) = &self.workspace {
            // Best-effort: a cleanup failure must not mask the original error
            // propagating out (or a panic unwinding through here).
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// (#1187) Write the remote endpoint's auth header to the container's stdin as
/// `{"header": "...", "value": "..."}` and close the pipe (EOF), so
/// `runtime`'s startup read sees exactly one blob and returns — no file, no
/// env var, no FILESYSTEM artifact for a `bash`-capable model to find at any
/// point during the container's run (the secret still lives in the
/// runtime process's memory for the dispatch's duration — this closes the
/// file-based exposure, not every exposure vector; see the residual-risk
/// note in `runtime/src/main.rs` on `auth_header_stdin`). Call this
/// immediately after spawning a container built with `-i` (stdin piped);
/// the container blocks reading stdin until this returns or the pipe closes.
///
/// (#3207) The compactor's header, when its unmanaged endpoint declares
/// auth, rides the same blob under `"compactor": {"header", "value"}`; the
/// brain's stays at the top level, so a dispatch with no compactor auth
/// writes exactly the pre-#3207 bytes.
fn write_auth_headers_stdin(
    stdin: &mut impl std::io::Write,
    brain: Option<&(String, String)>,
    compactor: Option<&(String, String)>,
) -> Result<()> {
    stdin
        .write_all(auth_headers_stdin_body(brain, compactor).as_bytes())
        .context("writing remote auth header to container stdin")
}

/// Pipe the auth headers to a container spawned with `-i`, then close the
/// pipe (EOF, unblocking the container's read). Nothing to do, and nothing
/// touched, when neither the brain nor the compactor has a header.
fn pipe_auth_headers(
    child: &mut std::process::Child,
    brain: Option<(String, String)>,
    compactor: Option<(String, String)>,
) -> Result<()> {
    if brain.is_none() && compactor.is_none() {
        return Ok(());
    }
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("container spawned with -i but stdin handle is missing"))?;
    write_auth_headers_stdin(&mut stdin, brain.as_ref(), compactor.as_ref())
    // `stdin` drops here: the pipe closes and the container's read returns.
}

/// The stdin blob [`write_auth_headers_stdin`] writes. Pure.
fn auth_headers_stdin_body(brain: Option<&(String, String)>, compactor: Option<&(String, String)>) -> String {
    let mut body = serde_json::Map::new();
    if let Some((header, value)) = brain {
        body.insert("header".into(), header.as_str().into());
        body.insert("value".into(), value.as_str().into());
    }
    if let Some((header, value)) = compactor {
        body.insert("compactor".into(), serde_json::json!({ "header": header, "value": value }));
    }
    serde_json::Value::Object(body).to_string()
}

// ─────────────────────────────────────────────────────────────────────────
// (#1177) Light single-shot hosted-dispatch path.
//
// When a dispatch's resolved model names a REMOTE OpenAI-compatible endpoint
// (Azure OpenAI, OpenAI, a LiteLLM proxy), darkmux does NOT start the container
// runtime. It makes ONE OpenAI chat-completions call — via `curl`, so no Rust
// HTTP-client dep is dragged in — and emits the same flow records the container path does, so the run
// lands in the fleet viewer identically, distinguished only by its `endpoint`
// (and by having no host-load, since the model computes off-fleet). The tier is
// NOT inferred from remoteness: a dispatched model is a worker wherever it runs,
// and a remote endpoint may serve a frontier model OR an OSS service (opencode,
// a remote vLLM) — capability is never derived from location. Single-shot only
// — no tools, no multi-turn, no compaction. The machine holding the endpoint's
// Keychain credential is the keymaster.
// ─────────────────────────────────────────────────────────────────────────

// (#1547/#2902) The profile precedence (`--profile` > `role_profiles.<role>`
// > `default_profile`) lives in `crate::target::resolve_role_aware_profile_with`,
// the one resolver every path below routes through.
use crate::target::{resolve_role_aware_profile_with, role_profile_binding};

/// Resolve the dispatch's [`crate::target::Target`] (the selected model with
/// its own endpoint) WITHOUT loading anything in LMStudio — so `dispatch` can
/// branch to the hosted path before the container/load machinery. `Ok(None)`
/// ⇒ the registry did not load (the container path raises the named #1269
/// error for it). `Err` ⇒ no profile resolves or it selects no model (4.0:
/// always fatal, so it fails here, ahead of the Docker preflight), the
/// requested (or default) profile is QUARANTINED (#1282), a `role_profiles`
/// binding names an undefined profile, or the selected model names an
/// undefined endpoint (#2902).
fn resolve_target(
    role: &crate::types::Role,
    profile_override: Option<&str>,
    config_path: Option<&str>,
    allow_utility_model: bool,
) -> Result<Option<crate::target::Target>> {
    // A registry-LOAD failure stays `Ok(None)`: the container path's
    // `resolve_dispatch_model_internal` raises the loud #1269 hard stop for
    // it, with the file named.
    let Ok(loaded) = darkmux_profiles::profiles::load_registry(config_path) else {
        return Ok(None);
    };
    let mapped = role_profile_binding(Some(&role.id), profile_override);
    let resolution = crate::target::resolve_in(&loaded.registry, role, profile_override, mapped, allow_utility_model)?;
    Ok(Some(resolution.require(&role.id, profile_override, &loaded.path)?))
}

/// (#1187) True when a role's tool palette grants at least one tool — the
/// dividing line between the light single-shot remote path and the
/// agentic-remote container path. A tool-less role (empty `allow`) has no
/// use for a tool-calling loop regardless of backend, so it stays on the
/// cheap path; a role with `allow` entries is expected to actually explore,
/// which only the container's `loop_runner` can drive.
fn role_wants_agentic_remote(role: &crate::types::Role) -> bool {
    !role.tool_palette.allow.is_empty()
}

/// (#1199) The container-path routing decision for a remote-brained
/// dispatch: tools require it (#1187), and `force_container` opts in even a
/// tool-less role so benches get ONE consistent substrate (trajectory +
/// per-turn telemetry) regardless of where the brain runs.
fn container_path_required(role: &crate::types::Role, force_container: bool) -> bool {
    role_wants_agentic_remote(role) || force_container
}

/// (#1199) The single-shot hosted request body — pure so the cap contract
/// is unit-testable. `cap = None` keeps the historical 4096 default —
/// UNLESS `reasoning_effort` is set: reasoning tokens bill inside
/// `max_completion_tokens` (Azure/OpenAI), so a 4096 cap under high effort
/// gets consumed by invisible reasoning and returns empty content. Effort
/// without an explicit cap therefore defaults to 16384; an explicit cap
/// always wins (the operator may know their task is short).
///
/// (#2902) In the endpoint's dialect: the messages are
/// always a system + user pair here (never the empty-system omission the
/// seat bodies apply), and the body itself comes from the one builder,
/// `single_shot::chat_body`. (#1177's "a per-endpoint knob is a follow-up"
/// for a server that only accepts `max_tokens` is `endpoint.dialect`.)
fn single_shot_body(
    dialect: darkmux_types::Dialect,
    model_id: &str,
    system_prompt: &str,
    message: &str,
    cap: Option<u32>,
    reasoning_effort: Option<&str>,
) -> serde_json::Value {
    crate::single_shot::chat_body(&crate::single_shot::ChatBody {
        dialect,
        model: model_id,
        messages: serde_json::json!([
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": message },
        ]),
        max_tokens: single_shot_cap(cap, reasoning_effort),
        temperature: None,
        reasoning_effort,
    })
}

/// The `max_tokens` a hosted single-shot request is granted: the caller's
/// cap, else a default sized for whether the model reasons.
fn single_shot_cap(cap: Option<u32>, reasoning_effort: Option<&str>) -> u32 {
    cap.unwrap_or(if reasoning_effort.is_some() { 16384 } else { 4096 })
}

/// This dispatch's role and its resolved [`crate::target::Target`], whichever
/// kind of endpoint the target is. `Ok(None)` when the role is unknown (the
/// main path raises the canonical "role not found") or no registry loads.
/// Both the hosted route and the container route read their endpoint's
/// limits from this one resolution (#3035: limits apply to any endpoint).
///
/// (#3363) The role comes from [`crate::role_inputs::resolve_role`], the one
/// resolution every path makes: a lab dispatch's from its pinned inputs.
fn resolve_dispatch_route(
    opts: &DispatchOpts,
) -> Result<Option<(crate::role_inputs::ResolvedRole, crate::target::Target)>> {
    let Some(resolved) = crate::role_inputs::resolve_role(opts)? else {
        return Ok(None); // let the main path raise the canonical "role not found"
    };
    let target = resolve_target(
        &resolved.role,
        opts.profile_name.as_deref(),
        opts.config_path.as_deref(),
        opts.allow_utility_model,
    )?;
    Ok(target.map(|t| (resolved, t)))
}

/// The system prompt of a HOSTED dispatch: the caller's override verbatim,
/// else the role's prompt (with the specialist preamble for a specialist),
/// plus the operator identity when the brain stays on this machine
/// (`leaves_this_machine` false). Never the identity for a lab dispatch.
fn hosted_system_prompt(
    opts: &DispatchOpts,
    resolved: &crate::role_inputs::ResolvedRole,
    leaves_this_machine: bool,
) -> Result<(String, crate::role_inputs::PromptProvenance)> {
    // (#1698 Packet B2) `system_prompt_override` is honored HERE too, not
    // just in `dispatch_local_single_shot` — a caller-supplied override
    // must be sent verbatim regardless of which underlying path a profile
    // happens to resolve to (local single-shot vs remote endpoint). Without
    // this, an override caller whose resolved profile targets a remote
    // endpoint would silently get the UNSUBSTITUTED loader-resolved prompt
    // instead (e.g. a literal `{{humor}}` placeholder) plus the specialist
    // preamble the override caller explicitly opted out of — see that
    // field's own doc on `DispatchOpts`. An override is sent verbatim, so it
    // gets no identity either.
    if let Some(text) = &opts.system_prompt_override {
        return Ok((text.clone(), crate::role_inputs::PromptProvenance::default()));
    }
    // (#1550 cluster item 3) The role prompt honors an explicit
    // `role.prompt_path` (if the manifest set one) before falling to the
    // conventional sibling-file/embedded search (`load_role_prompt_for`).
    let (system_prompt, mut provenance) = resolved.role_and_preamble(": hosted dispatch requires one")?;
    // (#316) A brain that stays on this machine (the default engine on
    // loopback) gets the operator's identity, as LM Studio does.
    let system_prompt =
        resolved.with_identity(system_prompt, identity_augmentation_allowed(leaves_this_machine), &mut provenance);
    Ok((system_prompt, provenance))
}

/// `crate::dispatch::one_call_context`: the same route resolution
/// `dispatch` makes, stopped before anything is sent. A one-call dispatch is
/// an unmanaged target with a role that needs no container.
pub fn one_call_context(opts: &DispatchOpts) -> Result<Option<crate::dispatch::OneCallContext>> {
    Ok(match route_dispatch(opts)? {
        Some(DispatchRoute::Unmanaged { role, system_prompt, target, .. })
            if !container_path_required(&role, opts.force_container) =>
        {
            Some(crate::dispatch::OneCallContext {
                model: target.model.id.clone(),
                n_ctx: target.model.n_ctx,
                max_output_tokens: target.model.max_output_tokens,
                system_prompt_bytes: system_prompt.len(),
                system_prompt_chars: system_prompt.chars().count(),
            })
        }
        _ => None,
    })
}

/// How a dispatch's resolved target routes: hosted (an endpoint darkmux only
/// sends requests to) or through the container/local path (a managed one).
enum DispatchRoute {
    Unmanaged {
        role: Box<crate::types::Role>,
        system_prompt: String,
        /// (#3363) What `system_prompt` was built from, for `dispatch.start`.
        provenance: Box<crate::role_inputs::PromptProvenance>,
        target: Box<crate::target::Target>,
    },
    Managed(Box<crate::target::Target>),
}

/// [`resolve_dispatch_route`], classified by the target's kind and, for a
/// hosted one, with its system prompt. `Ok(None)` ⇒ no role or registry.
fn route_dispatch(opts: &DispatchOpts) -> Result<Option<DispatchRoute>> {
    let Some((resolved, target)) = resolve_dispatch_route(opts)? else { return Ok(None) };
    // (#2902 review C4) An exhaustive match on the kind, so a new kind
    // (#2916's fleet machine) is a compile error here, not a silent
    // fall onto one arm.
    Ok(Some(match target.kind {
        darkmux_types::EndpointKind::Unmanaged => {
            let (system_prompt, provenance) =
                hosted_system_prompt(opts, &resolved, brain_leaves_this_machine(&target))?;
            DispatchRoute::Unmanaged {
                role: Box::new(resolved.role),
                system_prompt,
                provenance: Box::new(provenance),
                target: Box::new(target),
            }
        }
        // (#3448) A server darkmux starts takes the request path of an
        // endpoint it sends to (its `chat_url` is the server's loopback
        // port), local for the data boundary since it is a managed kind; the
        // dispatch makes the model resident after its `dispatch.start`
        // (`engine_dispatch::prepare`). Never the LM Studio route. (#3453)
        // Flint, rec's server, takes the same path.
        darkmux_types::EndpointKind::Managed(
            darkmux_types::ManagedBackend::Tensorfold | darkmux_types::ManagedBackend::Flint,
        ) => {
            let (system_prompt, provenance) =
                hosted_system_prompt(opts, &resolved, brain_leaves_this_machine(&target))?;
            DispatchRoute::Unmanaged {
                role: Box::new(resolved.role),
                system_prompt,
                provenance: Box::new(provenance),
                target: Box::new(target),
            }
        }
        darkmux_types::EndpointKind::Managed(_) => DispatchRoute::Managed(Box::new(target)),
    }))
}

/// If this dispatch's resolved model is REMOTE (an unmanaged endpoint),
/// return the pieces the hosted path needs (role, system prompt, target).
/// `None` ⇒ the container path.
fn try_resolve_unmanaged_target(
    opts: &DispatchOpts,
) -> Result<Option<(crate::types::Role, String, crate::target::Target)>> {
    Ok(match route_dispatch(opts)? {
        Some(DispatchRoute::Unmanaged { role, system_prompt, target, .. }) => Some((*role, system_prompt, *target)),
        Some(DispatchRoute::Managed(_)) | None => None,
    })
}

/// (#316) [`darkmux_types::endpoint::brain_leaves_this_machine`] for a
/// resolved dispatch target, against this machine's live `default_engine`.
fn brain_leaves_this_machine(t: &crate::target::Target) -> bool {
    darkmux_types::endpoint::brain_leaves_this_machine(
        t.kind,
        t.model.endpoint.as_ref(),
        &darkmux_types::config_access::default_engine(),
    )
}

/// Data-boundary predicate: operator identity (`~/.darkmux/identity.md`)
/// never leaves the machine — identity augmentation applies only when the
/// dispatch's resolved brain is locally served (data-boundary decision,
/// #1405 review). `remote_brained` is true when the resolved target is a
/// remote endpoint, whether single-shot or agentic-remote container.
fn identity_augmentation_allowed(remote_brained: bool) -> bool {
    !remote_brained
}

/// (#1698 Packet B2 gate) Would a dispatch with this (role, profile) send the
/// conversation off this machine ([`brain_leaves_this_machine`]: an unmanaged
/// endpoint, other than the default engine on loopback, #316)? Answers the question a caller must ask BEFORE it
/// assembles the payload — the identity gate above can decide late because
/// it owns the augmentation, but a caller that composes its own message
/// (the radio answering seat's grounding bundle) has to know the boundary
/// while it is still choosing what to put IN that message.
///
/// Deliberately reuses `resolve_target` — the SAME
/// resolution `try_resolve_unmanaged_target` routes on — so the predicate
/// cannot drift from where the dispatch actually goes. A cheap alternative
/// (reading `radio.answerer_profile` and looking it up directly) would
/// re-implement the role-aware/`default_profile` precedence and silently
/// disagree with routing the first time that precedence changed.
///
/// **Fails CLOSED**: an unresolvable profile answers `true` (treat as
/// remote, withhold). Uncertainty never degrades to permissiveness — the
/// cost of a false `true` is a thinner grounding bundle; the cost of a
/// false `false` is private data on someone else's server.
pub fn dispatch_leaves_this_machine(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
) -> bool {
    let Ok(roles) = load_roles() else {
        return true;
    };
    let Some(role) = roles.iter().find(|r| r.id == role_id) else {
        return true;
    };
    // (#2914) A work question: the utility model is set aside here too.
    match resolve_target(role, profile_name, config_path, false) {
        // (#2902 review C4) Exhaustive on the kind; see `try_resolve_unmanaged_target`.
        // (#316) The one data-boundary predicate, so this cannot drift from
        // what the dispatch itself decides.
        Ok(Some(t)) => brain_leaves_this_machine(&t),
        // The registry did not load. The dispatch itself is about to hard-fail.
        Ok(None) => false,
        // No profile resolves, or a quarantined profile (#1282): the dispatch
        // itself is about to hard-fail, but answer conservatively rather than
        // assuming local.
        Err(_) => true,
    }
}

/// (#2917) The LOCAL LM Studio instance a dispatch would send to: the
/// namespaced identifier that goes on the wire (#2240) and the bare model
/// key it was loaded from. A caller that wants to know whether that
/// instance is BUSY before sending (radio, whose request would otherwise
/// queue inside LM Studio until its timeout) checks `identifier` against
/// `lms ps` and the residency-lease registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTarget {
    /// The instance identifier on the wire and in `lms ps`: `darkmux:<key>`,
    /// or the profile's explicit `identifier` opt-out.
    pub identifier: String,
    /// The bare catalog key the instance was loaded from.
    pub model_key: String,
}

impl LocalTarget {
    /// Whether a model string RECORDED elsewhere (a flow record's `model`)
    /// names this instance. Since #2240 a record carries the wire
    /// identifier, so that is matched exactly: a record naming
    /// `darkmux:<key>` is a DIFFERENT instance from a target with a custom
    /// `identifier` loaded from the same key, and must not match it.
    /// Older archives recorded the bare key; darkmux then addressed only
    /// the namespaced instance, so a bare key matches a `darkmux:<key>`
    /// target — and never a custom-identifier one, which it cannot be
    /// told apart from (saying less beats naming the wrong run).
    pub fn matches_recorded_model(&self, recorded: &str) -> bool {
        recorded == self.identifier
            || (recorded == self.model_key
                && self.identifier == darkmux_gestalt::namespaced_identifier(&self.model_key, None))
    }
}

/// (#2917) The local instance a dispatch with this (role, profile) would
/// send to, or `None` when it would not target one at all: a remote
/// endpoint, no resolvable profile model (the container path's own
/// fallback), or a quarantined profile — in each case there is no local
/// instance to check. Resolves through `resolve_target`,
/// the SAME resolution the dispatch itself routes on (as
/// [`dispatch_leaves_this_machine`] does), and mints the identifier the way
/// the wire does (`Target::wire_model`), so the instance checked is the
/// instance sent to.
pub fn dispatch_local_target(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
) -> Option<LocalTarget> {
    let roles = load_roles().ok()?;
    let role = roles.iter().find(|r| r.id == role_id)?;
    // (#2914) A work question: the utility model is set aside here too.
    let t = resolve_target(role, profile_name, config_path, false).ok().flatten()?;
    // (#2902 review C4) Exhaustive on the kind.
    match t.kind {
        darkmux_types::EndpointKind::Managed(_) => {}
        darkmux_types::EndpointKind::Unmanaged => return None,
    }
    Some(LocalTarget { identifier: t.wire_model(), model_key: bare_model_key(&t.model.id).to_string() })
}

/// (#2917) The machine utility model's instance, addressed exactly as
/// `crate::utility::run_utility_single_shot` addresses it
/// ([`compactor_wire_model_id`] over the `internal.utility` binding). `None`
/// when no binding is registered — the utility job itself then fails with
/// the fix named, and there is nothing to check. (#3207) `None` too when the
/// binding is on an endpoint darkmux does not manage (there is no local
/// instance), or names one that does not resolve (the job refuses it).
/// (#3698) `None` too when it is on a server darkmux starts (Flint,
/// Tensorfold): `utility_target_in` refuses that binding, and so does the job.
pub fn utility_local_target(config_path: Option<&str>) -> Option<LocalTarget> {
    let target = resolve_utility_target_internal(config_path).ok()??;
    if !target.is_managed() {
        return None;
    }
    let binding_id = target.id;
    Some(LocalTarget {
        identifier: compactor_wire_model_id(&binding_id),
        model_key: bare_model_key(&binding_id).to_string(),
    })
}

// (#2902 step 3) The chat-completions URL is `ModelEndpoint::chat_url` and
// the route label is `crate::target::endpoint_route_label`: one builder and
// one host extraction for every path (`step_kinds::endpoint_conformance`).

/// Read the endpoint's auth secret from the Keychain and build the header
/// `(name, value)`. Read via `security find-generic-password`; NEVER logged or
/// placed on any argv. `None` ⇒ no auth (valid for an unauthenticated proxy).
/// `pub(crate)` (#1260) — reused by `single_shot.rs`'s hosted single-shot
/// path, same secret-handling discipline (Keychain read at call time, 0600
/// curl config, never on argv, never logged).
pub(crate) fn remote_auth_header(ep: &darkmux_types::ModelEndpoint) -> Result<Option<(String, String)>> {
    let Some(auth) = &ep.auth else {
        return Ok(None);
    };
    let Some(kind) = auth.auth_type else {
        return Ok(None);
    };
    // (#1312 root fix + #1311 floor) Resolve the secret via the operator-declared
    // env var (`auth.key_env`) > per-dispatch cache > bounded Keychain read
    // (`auth.keychain`). The env tier is the headless-runner escape hatch — when
    // its var is present, `security` is NEVER spawned. NEVER logs the value.
    let secret = resolve_endpoint_secret(auth)?;
    let value = match kind {
        darkmux_types::EndpointAuthType::ApiKey => secret,
        darkmux_types::EndpointAuthType::Bearer => format!("Bearer {secret}"),
    };
    Ok(Some((kind.header_name().to_string(), value)))
}

/// (#1312 — the ROOT fix for the locked-keychain class) Resolve an
/// endpoint's auth secret. Precedence, mirroring darkmux's other secrets
/// (`redis_url`/`serve_token`): the operator-declared env var (`auth.key_env`)
/// VERBATIM > per-dispatch in-memory cache > bounded Keychain read
/// (`auth.keychain`, #1311, via `darkmux_flow::read_keychain_bounded`).
///
/// The env tier is the escape hatch a headless runner needs — the operator
/// names WHICH variable holds the key (any provider: `OPENAI_API_KEY`,
/// `AZURE_OPENAI_KEY`, …) and the CI job exports it from its secret store;
/// with the var present, `security` is NEVER spawned, so there is zero
/// keychain-read hang risk. The cache collapses the per-call reads (this runs on
/// every probe draw + judge ruling + verify) to ONE Keychain read per item per
/// process. NEVER logs the value; the `credential-read` liveness marker records
/// only the resolution TIER (`env:<var>` / `keychain:<item>`) + elapsed.
fn resolve_endpoint_secret(auth: &darkmux_types::EndpointAuth) -> Result<String> {
    // (#2902 step 3) The ORDER is `EndpointAuth::credential_source`, written
    // once in darkmux-types and shared with doctor's presence check.
    let keychain = match auth.credential_source() {
        // Tier 1: operator-declared env var — verbatim, no cache, no keychain.
        // THE root fix for a runner whose env already carries the key (no
        // `security` spawn ⇒ no hang).
        darkmux_types::CredentialSource::Env(var) => {
            if let Ok(v) = std::env::var(var) {
                if !v.is_empty() {
                    darkmux_types::dispatch_liveness::liveness_detail(
                        &format!("credential-read:{var}"),
                        "endpoint-auth",
                        &format!("resolved tier=env:{var}"),
                    );
                    return Ok(v);
                }
            }
            // The var vanished between the check and the read: fall to the
            // Keychain item when one is declared, exactly as an absent var does.
            match auth.keychain.as_deref().filter(|s| !s.is_empty()) {
                Some(item) => item,
                None => bail!("endpoint auth: env var `{var}` was unset before it could be read"),
            }
        }
        darkmux_types::CredentialSource::Keychain(item) => item,
        // If neither a present env var nor a keychain item is configured,
        // there's no credential source — bail with both names.
        darkmux_types::CredentialSource::Missing { key_env } => bail!(
            "endpoint auth type is set but no credential resolved: the declared env var{} is not \
             present in the environment, and no `endpoint.auth.keychain` (macOS Keychain item \
             name) is configured. Set one. Run `darkmux doctor` to see the gap.",
            key_env.map(|v| format!(" `{v}`")).unwrap_or_default()
        ),
        darkmux_types::CredentialSource::NoHeader => {
            bail!("endpoint auth: no `auth.type`, so there is no credential to read")
        }
    };

    // Tier 2: per-dispatch (process-lifetime) in-memory cache. Without it a
    // single review spawns DOZENS of `security` subprocesses for the same item.
    // IN-MEMORY ONLY — the secret is already in process memory during use;
    // NEVER written to disk (that would defeat the Keychain's at-rest
    // protection + access control).
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().unwrap().get(keychain).cloned() {
        return Ok(hit);
    }

    // Tier 3: bounded Keychain read (#1311). The liveness marker BEFORE the read
    // makes a hang here visible as the last-alive phase.
    let env_hint = auth
        .key_env
        .as_deref()
        .map(|v| format!(" set + export `{v}` in the runner's env (no Keychain read needed) or"))
        .unwrap_or_else(|| " declare `endpoint.auth.key_env` and export that var, or".to_string());
    darkmux_types::dispatch_liveness::liveness_case(
        &format!("credential-read:{keychain}"),
        "endpoint-auth",
    );
    let start = Instant::now();
    let outcome =
        darkmux_flow::read_keychain_bounded(keychain, None, darkmux_flow::KEYCHAIN_READ_TIMEOUT);
    let ms = start.elapsed().as_millis();
    let secret = match outcome {
        darkmux_flow::KeychainRead::Found(v) => v.trim_end_matches('\n').to_string(),
        darkmux_flow::KeychainRead::Absent => bail!(
            "Keychain item `{keychain}` not found on this machine (this machine is the keymaster \
             for the endpoint). Add it with:\n  \
             security add-generic-password -s {keychain} -a <account> -w\n\
             Or{env_hint} provide the key that way (#1312)."
        ),
        darkmux_flow::KeychainRead::TimedOut => bail!(
            "Keychain read for `{keychain}` timed out after {}s — is the login keychain locked on \
             the runner? A keychain read should be instant; a hang here freezes the dispatch \
             before any flow record (#1311). Unlock it \
             (`security unlock-keychain`), run on an interactive login session, or{env_hint} skip \
             the Keychain entirely (#1312).",
            darkmux_flow::KEYCHAIN_READ_TIMEOUT.as_secs()
        ),
        darkmux_flow::KeychainRead::Unavailable => bail!(
            "Could not run `security find-generic-password` to read Keychain item `{keychain}` \
             (is this macOS?). Or{env_hint} provide the key that way (#1312)."
        ),
    };
    darkmux_types::dispatch_liveness::liveness_detail(
        &format!("credential-read:{keychain}"),
        "endpoint-auth",
        &format!("resolved tier=keychain:{keychain} elapsed_ms={ms}"),
    );
    cache.lock().unwrap().insert(keychain.to_string(), secret.clone());
    Ok(secret)
}

/// (#1177 `doctor --probe`) Outcome of a live endpoint probe — everything the
/// operator needs to trust the endpoint, nothing secret.
#[derive(Debug)]
pub struct ProbeReport {
    /// The endpoint label (`azure:host/model-id` form — host + model, no auth).
    pub label: String,
    /// Round-trip wall time.
    pub wall_ms: u64,
    /// The model identifier the ENDPOINT says served the request
    /// (`response.model`). May differ from the profile's model id — Azure
    /// routes by deployment name, so this names what actually answered
    /// (the #1135 "healthy while broken" class of check).
    pub served_model: Option<String>,
    /// What the probe itself cost (the reply's total, by the one total
    /// rule): tokens only, never a currency figure; surfaced so the opt-in
    /// cost is visible.
    pub total_tokens: Option<u64>,
}

/// The `handle` of the usage record a `doctor --probe` leaves.
const PROBE_HANDLE: &str = "doctor-probe";

/// (#1177 `doctor --probe`) Live credential/routing probe: ONE minimal chat
/// completion through the EXACT same URL/auth/POST path a real hosted
/// dispatch uses (`ModelEndpoint::chat_url` + `remote_auth_header` +
/// `remote_chat_completion`). Verifies the whole chain — DNS, TLS,
/// credential validity, deployment routing, api-version — not just Keychain
/// presence (which `darkmux doctor` checks offline for free). Costs a few
/// real tokens on a paid endpoint, which is why it only runs under the
/// opt-in `doctor --probe`, never by default.
pub fn probe_unmanaged_endpoint(
    ep: &darkmux_types::ModelEndpoint,
    model_id: &str,
    timeout_seconds: u32,
) -> Result<ProbeReport> {
    let label = crate::target::endpoint_route_label(ep, model_id);
    let url = ep.chat_url()?;
    let auth = remote_auth_header(ep)?;
    // The endpoint's own dialect, through the one body builder. Small cap —
    // the probe verifies the ROUND-TRIP, not the content: a reasoning model
    // may spend the whole budget thinking and return empty content, and the
    // response shape still proves credential + routing.
    let req_body = crate::single_shot::chat_body(&crate::single_shot::ChatBody {
        dialect: ep.resolved_dialect()?,
        model: model_id,
        messages: serde_json::json!([
            { "role": "user",
              "content": "Connectivity probe from `darkmux doctor --probe`. Reply with the single word: ok" },
        ]),
        max_tokens: 64,
        temperature: None,
        reasoning_effort: None,
    });
    let t0 = SystemTime::now();
    let resp = remote_chat_completion(&url, auth.as_ref(), &req_body, timeout_seconds, None)?;
    let wall_ms = t0.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0);
    let counts = darkmux_trajectory::UsageCounts::of_reply(&resp);
    let served_model = resp.get("model").and_then(|m| m.as_str()).map(str::to_string);
    // (#3067) A probe spends real tokens: it leaves the one usage record every
    // model call leaves, on no run (it has no session and no bookends).
    let payload = crate::usage::usage_payload(
        &crate::usage::CallFacts {
            call_kind: crate::usage::CallKind::SingleShot,
            role_id: None,
            requested_model: model_id,
            reported_model: served_model.as_deref(),
            endpoint: &label,
            endpoint_id: ep.named_id(),
        },
        &counts,
    );
    let _ = darkmux_flow::record(crate::usage::sessionless_usage_record(
        PROBE_HANDLE,
        model_id,
        &darkmux_types::execution_id::ExecutionId::mint(),
        payload,
    ));
    Ok(ProbeReport { label, wall_ms, served_model, total_tokens: counts.total_tokens() })
}

/// POST the chat-completions request via `curl`, keeping the auth secret OFF
/// the process argv (a `ps` leak vector): url + headers + body go into a 0600
/// curl config file (`-K`), removed immediately after the call.
/// Process-local counter so concurrent same-process hosted dispatches never
/// share the secret-bearing curl config filename.
static REMOTE_CFG_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Hosted-call failure, split so the retry wrapper can tell a rate limit
/// (retryable: the endpoint SAYS try later) from everything else (fail loud
/// immediately — retrying an auth error or a malformed body just burns time).
///
/// `pub(crate)` (#1222 Phase B packet 2) — `single_shot.rs` reuses the
/// classification directly in its own tests rather than duplicating the
/// error-shape corpus.
#[derive(Debug)]
pub(crate) enum HostedCallError {
    /// 429 / RESOURCE_EXHAUSTED: the endpoint rejected the call, retryable.
    RateLimited(String),
    /// 503 / UNAVAILABLE / "high demand": the endpoint shed load, retryable.
    /// Kept apart from `RateLimited` only for the exhausted message: neither
    /// is charged ([`call_may_have_spent`]).
    ServerShed(String),
    Other(anyhow::Error),
}

/// How a failed hosted call failed, as far as the budget cares: whether the
/// endpoint may have processed it. Carried inside the error as a
/// [`HostedFailureError`]; read back by [`call_may_have_spent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostedFailure {
    /// Failed before the request was sent (config, spawn, DNS, connect, TLS).
    NotSent,
    /// Sent, and the answer never came whole: a timeout, a dropped or empty
    /// reply, an unreadable body.
    Unanswered,
    /// The endpoint refused it: 4xx (400, 401, 403, ...), never processed.
    Rejected,
    /// 429: rejected for rate, never processed.
    RateLimited,
    /// 5xx other than 503: the endpoint failed after taking the call.
    ServerError,
    /// 503 / UNAVAILABLE / "high demand": the endpoint shed the load. Not
    /// billed, and charging it can push the window into a false `wait` in an
    /// outage, so it is never charged.
    Shed,
}

/// A hosted-call error tagged with its [`HostedFailure`] class.
#[derive(Debug)]
pub(crate) struct HostedFailureError {
    kind: HostedFailure,
    message: String,
}

impl std::fmt::Display for HostedFailureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HostedFailureError {}

/// [`failure`] for another module's tests, which classify an error without a
/// live endpoint.
#[cfg(test)]
pub(crate) fn failure_for_test(kind: HostedFailure, message: &str) -> anyhow::Error {
    failure(kind, message)
}

/// An error carrying its [`HostedFailure`] class, with `message` as its text.
fn failure(kind: HostedFailure, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(HostedFailureError { kind, message: message.into() })
}

/// (#2925) THE one policy for a hosted call that failed: did the endpoint
/// possibly process it, so that it may have been billed? A timeout or dropped
/// reply after the request was sent, and a 5xx other than 503, may have been;
/// a failure before sending, a 4xx (400, 401, 403, ...), a 429 and a 503
/// (shed load) never were. An error
/// with no class (anything not raised by the hosted call itself) is not
/// charged: a false budget wait costs more than one missed call. Every hosted
/// path (`dispatch_unmanaged`, the `dispatch.single_shot` and `dispatch.map`
/// steps) charges through [`unanswered_hosted_spend`], which asks this.
pub(crate) fn call_may_have_spent(err: &anyhow::Error) -> bool {
    let kind = err.chain().find_map(|c| c.downcast_ref::<HostedFailureError>()).map(|e| e.kind);
    matches!(kind, Some(HostedFailure::Unanswered | HostedFailure::ServerError))
}

/// What a failed hosted call charges: the conservative charge of a reply with
/// no usage ([`crate::budget::conservative_hosted_spend`]) when the endpoint
/// may have processed it, else nothing.
pub(crate) fn unanswered_hosted_spend(err: &anyhow::Error, granted_max_tokens: u32, request: &serde_json::Value) -> u64 {
    if call_may_have_spent(err) {
        crate::budget::conservative_hosted_spend(None, granted_max_tokens, request)
    } else {
        0
    }
}

/// curl exit codes that mean the request went out and no whole answer came
/// back: 18 partial file, 28 timeout, 52 empty reply, 55 send failure, 56
/// receive failure. Every other nonzero exit (DNS 6, connect 7, TLS 35/60, a
/// bad URL 3, ...) failed before the endpoint could have processed anything.
/// A 28 can also be a connect timeout, which curl does not distinguish here;
/// it is charged, the conservative side.
fn curl_failure_kind(exit: i32) -> HostedFailure {
    match exit {
        18 | 28 | 52 | 55 | 56 => HostedFailure::Unanswered,
        _ => HostedFailure::NotSent,
    }
}

/// Backoff ladder for endpoint rate limits (free tiers especially: Gemini's
/// free tier 429s under normal sequential bench load, 2026-07-05). Attempt,
/// then retry after each delay — bounded, loud on every wait, and only for
/// 429-shaped errors.
const RATE_LIMIT_BACKOFF_SECONDS: [u64; 3] = [30, 60, 120];

/// `pub(crate)` (#1222 Phase B packet 2) — `single_shot.rs` reuses this
/// hardened curl machinery (0600 secret-bearing config file, 429 backoff)
/// for the local single-shot chat primitive.
///
/// Once the run is stopped no request is sent: the check runs before every
/// attempt, and a stop during a backoff wakes it at once
/// ([`darkmux_types::interrupt::sleep`]) rather than holding the stopped run
/// for up to two minutes and then sending one more request. The error
/// carries the interrupt marker and no failure class, so it is never charged.
pub(crate) fn remote_chat_completion(
    url: &str,
    auth_header: Option<&(String, String)>,
    body: &serde_json::Value,
    timeout_seconds: u32,
    // (#3211) For a body that asks to stream: called as the reply arrives,
    // with what has streamed so far. `None` for a call that does not stream.
    mut progress: Option<&mut dyn FnMut(&crate::direct_stream::SseProgress)>,
) -> Result<serde_json::Value> {
    let attempts = RATE_LIMIT_BACKOFF_SECONDS.len() + 1;
    let mut last: Option<HostedCallError> = None;
    for (i, delay) in std::iter::once(0u64)
        .chain(RATE_LIMIT_BACKOFF_SECONDS.iter().copied())
        .enumerate()
    {
        if delay > 0 {
            eprintln!(
                "darkmux: hosted endpoint rate-limited or unavailable, retry {i}/{} in {delay}s",
                attempts - 1
            );
            darkmux_types::interrupt::sleep(std::time::Duration::from_secs(delay));
        }
        if darkmux_types::interrupt::is_set() {
            anyhow::bail!("{}: the request to {url} was not sent", darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL);
        }
        match remote_chat_attempt(url, auth_header, body, timeout_seconds, progress.as_deref_mut()) {
            Ok(v) => return Ok(v),
            Err(e @ (HostedCallError::RateLimited(_) | HostedCallError::ServerShed(_))) => last = Some(e),
            Err(HostedCallError::Other(e)) => return Err(e),
        }
    }
    Err(exhausted_hosted_error(last, attempts))
}

/// (#3211) Read a streaming reply's file while curl writes it, reporting
/// each time a read completes an event, until curl exits; the exit itself
/// is collected by the caller. A file that cannot be read reports nothing,
/// and the reply is still read whole once curl is done.
///
/// (#3296) Once the first body byte has arrived, if no byte (keepalive
/// comments included) then arrives for `silence_limit`, curl is killed and
/// the limit is returned: a server that died with the connection open would
/// otherwise hold the call until curl's TOTAL timeout. Before the first byte
/// the total timeout stays the bound, because LM Studio sends nothing while
/// it prefills and a long prefill can outlast the limit (#3145, #3301).
/// `None` is unbounded.
fn follow_streamed_reply(
    child: &mut std::process::Child,
    body_path: &std::path::Path,
    shape: crate::direct_stream::Shape,
    on: Option<&mut (dyn FnMut(&crate::direct_stream::SseProgress) + '_)>,
    silence_limit: Option<Duration>,
) -> Option<Duration> {
    use std::io::Read;
    let on = on?;
    let mut tail = crate::direct_stream::SseTail::sent_at(Instant::now(), shape);
    let mut file = std::fs::File::open(body_path).ok();
    let mut buf = vec![0u8; 16 * 1024];
    // When the last body byte arrived; `None` until the first one, so the
    // cutoff is not armed during a silent prefill.
    let mut last_byte: Option<Instant> = None;
    loop {
        let exited = !matches!(child.try_wait(), Ok(None));
        while let Some(n) = file.as_mut().and_then(|f| f.read(&mut buf).ok()).filter(|n| *n > 0) {
            last_byte = Some(Instant::now());
            if tail.feed(&buf[..n]) {
                on(&tail.progress);
            }
        }
        if exited {
            return None;
        }
        if silence_limit.is_some_and(|limit| last_byte.is_some_and(|t| t.elapsed() >= limit)) {
            let _ = child.kill();
            return silence_limit;
        }
        std::thread::sleep(STREAM_POLL);
    }
}

/// (#3296) The no-data cutoff for a streamed reply: the runtime's own
/// inactivity limit (`runtime.inactivity_timeout_seconds`), `0` unbounded.
fn stream_silence_limit() -> Option<Duration> {
    match darkmux_types::config_access::inactivity_timeout_seconds() {
        0 => None,
        secs => Some(Duration::from_secs(secs)),
    }
}

/// (#3296) The error for a streamed call ended by [`follow_streamed_reply`]
/// after `limit` with no data: the request was sent, so it may have been
/// processed (charged as `Unanswered`).
fn silent_stream_error(url: &str, limit: Duration) -> HostedCallError {
    let source = darkmux_types::config_access::inactivity_timeout_seconds_with_source().1.as_str();
    HostedCallError::Other(failure(
        HostedFailure::Unanswered,
        format!(
            "no data from {url} for {}s (runtime.inactivity_timeout_seconds, from {source}): \
             the model server stopped streaming with the connection open, so the call was ended",
            limit.as_secs()
        ),
    ))
}

/// The hosted call's curl arguments; (#3211) a streamed reply is written to
/// its file as it arrives (`-N`).
fn curl_args(timeout_seconds: u32, cfg_path: &std::path::Path, streams: bool) -> Vec<String> {
    let mut args = vec!["-sS".to_string(), "-m".to_string(), timeout_seconds.to_string()];
    if streams {
        args.push("-N".to_string());
    }
    args.extend(["-K".to_string(), cfg_path.to_string_lossy().into_owned()]);
    args
}

/// (#3211) A streamed reply, put back together as the unstreamed one; any
/// other reply as it came. A stream cut off before it finished is a call
/// whose answer never came whole (`Unanswered`): failed, and charged as one
/// the endpoint may have processed, never read as a complete reply.
fn streamed_reply_as_chat(
    streams: bool,
    shape: crate::direct_stream::Shape,
    response: Vec<u8>,
) -> std::result::Result<Vec<u8>, HostedCallError> {
    if !streams {
        return Ok(response);
    }
    match crate::direct_stream::assemble(&response, shape) {
        None => Ok(response),
        Some(Ok(reply)) => Ok(reply),
        Some(Err(why)) => Err(HostedCallError::Other(failure(HostedFailure::Unanswered, why))),
    }
}

/// (#3211) An endpoint refusing the streamed request itself: a 4xx naming
/// `stream` (an older API version rejecting `stream_options`, a server with
/// no streaming). Never charged (a 4xx was not processed), and asked again
/// unstreamed.
fn refused_stream_request(err: &anyhow::Error) -> bool {
    let kind = err.chain().find_map(|c| c.downcast_ref::<HostedFailureError>()).map(|e| e.kind);
    let text = format!("{err:#}").to_ascii_lowercase();
    // A whole word, never a substring: "upstream" is not about streaming.
    let names_streaming = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|w| matches!(w, "stream" | "stream_options" | "streaming"));
    matches!(kind, Some(HostedFailure::Rejected)) && names_streaming
}

/// How often a streaming reply's file is read while curl writes it: well
/// under the 2 s heartbeat coalescing, so the first event shows promptly.
const STREAM_POLL: Duration = Duration::from_millis(100);

/// The error for a hosted call whose retries ran out on 429s or shed load,
/// each with its own text and class (a 503 is not "rate-limited (429)").
fn exhausted_hosted_error(last: Option<HostedCallError>, attempts: usize) -> anyhow::Error {
    match last {
        Some(HostedCallError::ServerShed(msg)) => failure(
            HostedFailure::Shed,
            format!("hosted endpoint unavailable (503 / UNAVAILABLE) after {attempts} attempts: {msg}"),
        ),
        Some(HostedCallError::RateLimited(msg)) => failure(
            HostedFailure::RateLimited,
            format!("hosted endpoint rate-limited (429) after {attempts} attempts: {msg}"),
        ),
        Some(HostedCallError::Other(e)) => e,
        None => anyhow!("hosted endpoint call made no attempt"),
    }
}

fn remote_chat_attempt(
    url: &str,
    auth_header: Option<&(String, String)>,
    body: &serde_json::Value,
    timeout_seconds: u32,
    mut progress: Option<&mut (dyn FnMut(&crate::direct_stream::SseProgress) + '_)>,
) -> std::result::Result<serde_json::Value, HostedCallError> {
    use std::io::Write;
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    // (#1177) pid + a process-local counter — a unique name per call, so
    // parallel same-process dispatches (e.g. a crawl's units) can't race the
    // same secret-bearing file.
    let n = REMOTE_CFG_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let cfg_path =
        std::env::temp_dir().join(format!("darkmux-remote-{}-{}.curl", std::process::id(), n));
    let mut cfg = String::new();
    cfg.push_str(&format!("url = \"{}\"\n", esc(url)));
    cfg.push_str("request = \"POST\"\n");
    cfg.push_str("header = \"Content-Type: application/json\"\n");
    if let Some((h, v)) = auth_header {
        cfg.push_str(&format!("header = \"{}: {}\"\n", esc(h), esc(v)));
    }
    let messages = crate::messages_wire::speaks_messages(url);
    cfg.push_str(&crate::messages_wire::version_header_line(messages));
    cfg.push_str(&format!("data = \"{}\"\n", esc(&body.to_string())));
    // The response body goes to its own 0600 file and curl's `%{http_code}`
    // to stdout, so the status is read from a stream that never touches the
    // body, and the charging policy keys on it (HTTP status first).
    let body_path = cfg_path.with_extension("body");
    cfg.push_str(&format!("output = \"{}\"\n", esc(&body_path.to_string_lossy())));
    cfg.push_str("write-out = \"%{http_code}\"\n");
    // (#1177) Create the config 0600 ATOMICALLY (no world-readable window),
    // write the secret-bearing body, run curl — then ALWAYS remove the file,
    // even if the create/write/curl fails partway (a partial secret file must
    // never linger).
    let streams = progress.is_some();
    let mut silenced: Option<Duration> = None;
    let mut run = || -> Result<std::process::Output> {
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&cfg_path)
                .map_err(|e| failure(HostedFailure::NotSent, format!("creating curl config for hosted dispatch: {e}")))?
        };
        #[cfg(not(unix))]
        let mut f = std::fs::File::create(&cfg_path)
            .map_err(|e| failure(HostedFailure::NotSent, format!("creating curl config for hosted dispatch: {e}")))?;
        f.write_all(cfg.as_bytes())
            .map_err(|e| failure(HostedFailure::NotSent, format!("writing curl config body: {e}")))?;
        drop(f);
        // Pre-created 0600 so curl writes the response into a private file
        // (curl keeps an existing file's mode).
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&body_path)
                .map_err(|e| failure(HostedFailure::NotSent, format!("creating the response file: {e}")))?;
        }
        #[cfg(not(unix))]
        std::fs::File::create(&body_path)
            .map_err(|e| failure(HostedFailure::NotSent, format!("creating the response file: {e}")))?;
        let mut child = Command::new("curl")
            .args(curl_args(timeout_seconds, &cfg_path, streams))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failure(HostedFailure::NotSent, format!("spawning curl for hosted dispatch: {e}")))?;
        // (#2124) Registered the moment the child exists — BEFORE the
        // blocking wait below — so a signal-interrupted launcher (any of
        // the three `mission launch` launchers share this guard as of
        // #2131's `launch_guard::LaunchFinalizeGuard`, generalized from
        // the review-only `ReviewFinalizeGuard` this comment used to
        // name) can reap this EXACT pid on an interrupted run without
        // touching this process's own process group. `spawn()` + `wait_with_output()`
        // in place of the old single `.output()` call is what opens the
        // window to register the pid before the blocking wait — see
        // `darkmux_types::child_registry`'s own module doc for why a
        // process-group-based approach was tried here first and rejected
        // (proven, via a pty test, to silently break a terminal's Ctrl-C
        // delivery to the launcher in a real invocation shape).
        let child_pid = child.id();
        darkmux_types::child_registry::register(child_pid);
        silenced = follow_streamed_reply(
            &mut child,
            &body_path,
            crate::direct_stream::Shape::messages_if(messages),
            progress.as_deref_mut(),
            stream_silence_limit(),
        );
        let wait_result = child.wait_with_output().map_err(|e| {
            failure(HostedFailure::Unanswered, format!("running curl for hosted dispatch: {e}"))
        });
        darkmux_types::child_registry::deregister(child_pid);
        wait_result
    };
    let result = run();
    let _ = std::fs::remove_file(&cfg_path); // ALWAYS remove the secret-bearing file
    let response = std::fs::read(&body_path).unwrap_or_default();
    let _ = std::fs::remove_file(&body_path);
    let out = result.map_err(HostedCallError::Other)?;
    if let Some(e) = failed_curl_exit(url, &out, silenced) {
        return Err(e);
    }
    let status = String::from_utf8_lossy(&out.stdout).trim().parse::<u16>().ok();
    // (#3211) A streamed reply, put back together as the unstreamed one.
    finish_reply(streams, messages, status, response)
}

/// The error for a curl call that did not exit cleanly, `None` for one that
/// did: interrupted by the operator, (#3296) ended for a silent stream, or
/// curl's own failure.
fn failed_curl_exit(url: &str, out: &std::process::Output, silenced: Option<Duration>) -> Option<HostedCallError> {
    // (#2462) Gated on `!success()`, never overriding a clean exit — and
    // written as the SAME conjunction the docker container path's NEW-4
    // check uses (`is_set() && !status.success()`, a few thousand lines
    // below) rather than nested inside the failure block, so the claim
    // "same pattern as the docker path" is checkable at a glance instead
    // of by reasoning about an enclosing `if` (#2462 review, nit 4).
    // `interrupt::is_set()` is sticky, so a signal observed anywhere
    // during THIS dispatch is checked only once the underlying curl call
    // has already failed; a genuinely successful response is never
    // reclassified. Without this, a curl child SIGKILLed by
    // `launch_guard::spawn_reap_watchdog` (the reap-on-signal watchdog
    // every `dispatch`/`lab run`/etc. invocation arms) exits non-zero with
    // empty stderr, and `describe_curl_failure` below turns that into
    // "chat request to ... failed (curl exit -1): " — a bare,
    // empty-suffixed message that reads as the ENDPOINT breaking. It
    // didn't; darkmux killed its own child because the operator asked it
    // to stop.
    if darkmux_types::interrupt::is_set() && !out.status.success() {
        return Some(HostedCallError::Other(anyhow!(
            "hosted dispatch {} (SIGINT/SIGTERM/SIGHUP): \
             the request to {url} was killed mid-flight",
            darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL
        )));
    }
    if out.status.success() {
        return None;
    }
    // (#3296) darkmux ended a silent stream itself: say so, never curl's
    // bare kill exit. A curl that finished cleanly first keeps its reply.
    if let Some(limit) = silenced {
        return Some(silent_stream_error(url, limit));
    }
    let exit = out.status.code().unwrap_or(-1);
    Some(HostedCallError::Other(failure(
        curl_failure_kind(exit),
        describe_curl_failure(url, exit, &String::from_utf8_lossy(&out.stderr)),
    )))
}

/// A finished call's reply, classified: (#3211) a streamed one put back
/// together first, then a Messages one read as chat, then the HTTP status
/// and the body decide ([`classify_hosted_response`]).
fn finish_reply(
    streams: bool,
    messages: bool,
    status: Option<u16>,
    response: Vec<u8>,
) -> std::result::Result<serde_json::Value, HostedCallError> {
    let response = streamed_reply_as_chat(streams, crate::direct_stream::Shape::messages_if(messages), response)?;
    let response = crate::messages_wire::reply_bytes_as_chat(messages, response);
    classify_hosted_response(status, &response)
}

/// THE production mapping from a hosted reply to its result: the HTTP status
/// first, the body only when there is no usable status.
///
/// curl runs without `--fail`, so a 4xx/5xx still exits 0 with the error in
/// the body, and providers disagree on that body (OpenAI's 500 has
/// `"code":null`, Azure's `"code":"InternalServerError"`, a gateway returns
/// HTML). Keying the charge on `error.code` therefore missed real 500s and
/// charged an HTML 404. The status decides instead: 429 is rate-limited, 503
/// is shed load (both retried, neither charged), any other 5xx is a call the
/// endpoint may have processed (charged), any other 4xx was rejected
/// (not charged). A 2xx, or no status, falls through to the body's own shape
/// ([`parse_hosted_response`]), which still catches an error object in a 200
/// body (Google's "high demand").
pub(crate) fn classify_hosted_response(
    status: Option<u16>,
    body: &[u8],
) -> std::result::Result<serde_json::Value, HostedCallError> {
    let status = match status {
        // A 2xx, or no usable status: the body's own shape decides. A
        // non-JSON 2xx stays charged (the work may have happened).
        None | Some(200..=299) => return parse_hosted_response(body),
        Some(s) => s,
    };
    if (300..=399).contains(&status) {
        // curl does not follow redirects: nothing was processed.
        return Err(HostedCallError::Other(failure(
            HostedFailure::Rejected,
            format!("the endpoint redirected (HTTP {status}); check the base URL"),
        )));
    }
    if !(400..=599).contains(&status) {
        return Err(HostedCallError::Other(failure(
            HostedFailure::Rejected,
            format!("the endpoint answered with an unexpected HTTP status {status}; check the base URL"),
        )));
    }
    let message = || {
        let text = String::from_utf8_lossy(body);
        let from_body = serde_json::from_slice::<serde_json::Value>(body).ok().and_then(|v| {
            let err = v.get("error").or_else(|| v.as_array().and_then(|a| a.first()).and_then(|f| f.get("error")))?;
            Some(err.get("message")?.as_str()?.to_string())
        });
        from_body.unwrap_or_else(|| format!("HTTP {status}: {}", text.chars().take(200).collect::<String>()))
    };
    match status {
        429 => Err(HostedCallError::RateLimited(message())),
        // 529 is the overloaded status a Messages endpoint answers with:
        // shed load like 503, retried and never charged (#3162 review).
        503 | 529 => Err(HostedCallError::ServerShed(message())),
        500..=599 => Err(HostedCallError::Other(failure(
            HostedFailure::ServerError,
            format!("hosted endpoint returned HTTP {status}: {}", message()),
        ))),
        _ => Err(HostedCallError::Other(failure(
            HostedFailure::Rejected,
            format!("hosted endpoint returned HTTP {status}: {}", message()),
        ))),
    }
}

/// Classify a hosted endpoint's response body. Pure — unit-testable.
///
/// (#1177) curl (no --fail) exits 0 on HTTP 4xx/5xx — the endpoint returns
/// the error IN the body. Without this check a 401 / 429 / 400 (auth,
/// rate-limit, prompt-overflow) would parse cleanly and read as an EMPTY
/// successful review — the #1135 "healthy while broken" trap. The error may
/// be a top-level `{"error": {...}}` object (Azure/OpenAI) OR the first
/// element of an ARRAY (`[{"error": {...}}]` — Google's OpenAI-compat layer,
/// observed live 2026-07-05; the array shape previously fell through to the
/// confusing "missing choices" message). A 429 / RESOURCE_EXHAUSTED
/// classifies as retryable; every other error fails loud immediately.
/// `pub(crate)` (#1222 Phase B packet 2) — `single_shot.rs`'s tests reuse
/// this classification directly rather than re-deriving the error-shape
/// corpus (401/429/503/array-shaped/malformed/contentless).
pub(crate) fn parse_hosted_response(
    stdout: &[u8],
) -> std::result::Result<serde_json::Value, HostedCallError> {
    let head = || {
        String::from_utf8_lossy(stdout)
            .chars()
            .take(200)
            .collect::<String>()
    };
    let resp: serde_json::Value = serde_json::from_slice(stdout).map_err(|e| {
        HostedCallError::Other(failure(
            HostedFailure::Unanswered,
            format!("parsing hosted endpoint response as JSON: {e} (first 200 bytes: {:?})", head()),
        ))
    })?;
    let err_obj = resp.get("error").or_else(|| {
        resp.as_array()
            .and_then(|a| a.first())
            .and_then(|f| f.get("error"))
    });
    if let Some(err) = err_obj {
        // (#3270) A Messages error names its class in `error.type`, with no
        // `code`; it reaches this body reading inside a stream (HTTP 200), so
        // it is read as the HTTP status its unstreamed twin carries.
        // (#3271) A string `code` (OpenRouter's mid-stream `server_error`)
        // is read the same way, as the status its HTTP twin carries.
        let code = err
            .get("code")
            .and_then(|c| c.as_u64())
            .or_else(|| string_code_status(err))
            .or_else(|| messages_error_status(err));
        let status = err.get("status").and_then(|s| s.as_str()).unwrap_or("");
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("(no message)");
        // Retryable = the endpoint SAYS try later: rate limits (429 /
        // RESOURCE_EXHAUSTED) and transient capacity shedding (503 /
        // UNAVAILABLE / "high demand ... try again later" — Google sheds
        // load with that message in a 200-status body, observed live
        // 2026-07-05 on the paid tier; it killed whole bench runs that a
        // 30s wait survives).
        if code == Some(429) || status == "RESOURCE_EXHAUSTED" {
            return Err(HostedCallError::RateLimited(msg.to_string()));
        }
        if matches!(code, Some(503 | 529)) || status == "UNAVAILABLE" || (msg.contains("high demand") && msg.contains("try again")) {
            return Err(HostedCallError::ServerShed(msg.to_string()));
        }
        let kind = if code.is_some_and(|c| c >= 500) { HostedFailure::ServerError } else { HostedFailure::Rejected };
        return Err(HostedCallError::Other(failure(kind, format!("hosted endpoint returned an error: {msg}"))));
    }
    // Require the MESSAGE object, not the content field (#1222 packet 2):
    // some OpenAI-compat reasoning backends omit `content` entirely on
    // length-truncation, and both consumers already treat missing content
    // as "" (`dispatch_unmanaged`'s `.unwrap_or("")` extraction; the probe's
    // documented empty-content-still-proves-routing contract). The #1135
    // healthy-while-broken guard stays: a body with no choices at all
    // (an error page, an unexpected shape) is still loud.
    if resp.pointer("/choices/0/message").is_none() {
        return Err(HostedCallError::Other(anyhow!(
            "hosted endpoint response missing choices[0].message (unexpected shape) \
             — first 200 bytes: {:?}",
            head()
        )));
    }
    Ok(resp)
}

/// (#3271) The HTTP status a known string `error.code` stands for. OpenRouter
/// sends `server_error` on a mid-stream failure (its streaming guide); OpenAI
/// and OpenRouter name a rate limit `rate_limit_exceeded`; Azure's 500 carries
/// `InternalServerError`. An unknown string reads as no code, as before.
fn string_code_status(err: &serde_json::Value) -> Option<u64> {
    match err.get("code")?.as_str()? {
        "server_error" | "InternalServerError" => Some(500),
        "rate_limit_exceeded" => Some(429),
        _ => None,
    }
}

/// The HTTP status a Messages `error.type` is sent with when it is not inside
/// a stream: `overloaded_error` 529, `rate_limit_error` 429, `api_error` 500.
fn messages_error_status(err: &serde_json::Value) -> Option<u64> {
    match err.get("type")?.as_str()? {
        "overloaded_error" => Some(529),
        "rate_limit_error" => Some(429),
        "api_error" => Some(500),
        _ => None,
    }
}

/// (#2902 step 1a) Emit one single-shot call's usage record through the
/// process-wide sink — the same sink the bookends of `dispatch_unmanaged` and
/// `dispatch_local_single_shot` go through — with the SAME role, session
/// and phase those bookends carry, so the record joins its run.
fn emit_single_shot_usage(
    role_id: &str,
    session: &SessionId,
    execution: &ExecutionId,
    model: &str,
    phase_id: Option<&str>,
    payload: UsagePayload,
) {
    let _ = darkmux_flow::record(crate::dispatch::build_telemetry_record(
        darkmux_flow::Level::Info,
        darkmux_flow::FlowSource::Tokens,
        role_id,
        session,
        execution,
        Some(model),
        phase_id,
        darkmux_flow::Payload::TelemetryTokens(payload),
    ));
}

/// (#2925) A hosted call that was SENT and never answered (a timeout, a dropped
/// connection, a provider error) still happened, and may have been billed
/// before it failed, so it is charged like a reply that reported no usage:
/// an `absent` usage record, which the endpoint's window counts as a call,
/// and the conservative per-dispatch charge ([`crate::budget::conservative_hosted_spend`],
/// the granted cap plus the estimated prompt). Charging nothing let an
/// endpoint whose calls kept timing out run off the meter.
fn charge_unanswered_hosted_call(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    target: &crate::target::Target,
    label: &str,
    req_body: &serde_json::Value,
    bucket: &Mutex<crate::dispatch_budget::DispatchBudget>,
    caller: &crate::budget::BudgetCaller<'_>,
) {
    let (ep, model) = (&target.endpoint, &target.model.id);
    emit_single_shot_usage(
        &opts.role_id,
        &opts.session,
        execution,
        model,
        opts.phase_id.as_deref(),
        crate::usage::usage_payload(
            &crate::usage::CallFacts {
                call_kind: crate::usage::CallKind::SingleShot,
                role_id: Some(&opts.role_id),
                requested_model: model,
                reported_model: None,
                endpoint: label,
                endpoint_id: ep.named_id(),
            },
            &darkmux_trajectory::UsageCounts::default(),
        ),
    );
    crate::budget::settle_dispatch_live(
        bucket,
        crate::budget::conservative_hosted_spend(
            None,
            single_shot_cap(opts.max_completion_tokens, ep.reasoning_effort.as_deref()),
            req_body,
        ),
        &opts.role_id,
        caller,
    );
}

/// A one-call dispatch is over: stop the session's liveness beat so the live
/// view drops it instead of waiting out the TTL (#2344), then write the
/// terminal record through the bookend guard, which disarms it. One owner of
/// the order, shared by the hosted and local single-shot paths, so a terminal
/// is never written while the beat is still running.
fn finish_single_call<S: darkmux_flow::BookendSink + ?Sized>(
    session_emitter: &mut Option<darkmux_flow::session_presence::SessionEmitter>,
    bookend: &mut darkmux_flow::BookendGuard<'_, S>,
    terminal: darkmux_flow::FlowRecord,
) {
    if let Some(em) = session_emitter.take() {
        em.stop();
    }
    bookend.close("dispatch", terminal);
}

/// Build a dispatch flow record for a hosted call (#1230 Packet 0: split out
/// of the former `emit_remote_record` so the bookend guard's `open`/`close`
/// can emit it instead of this function emitting directly). Same builder +
/// tier as the container path — a dispatched model is a WORKER regardless
/// of where it runs, so the tier is NOT changed. A remote endpoint may
/// serve a frontier model OR an OSS service (opencode, a remote vLLM);
/// darkmux never infers a capability tier from remoteness. The only remote
/// signal is the `endpoint` in the payload — location + service live on the
/// endpoint axis, never in the tier. Always `Level::Info`, matching the
/// original `emit_remote_record`'s behavior on every action including
/// `"dispatch error"` — a hosted-call failure surfaces via
/// `payload.result_class`/`payload.error`, not the record level.
fn build_unmanaged_record(
    role_id: &str,
    session: &SessionId,
    execution: &ExecutionId,
    model: &str,
    phase_id: Option<&str>,
    payload: darkmux_flow::Payload,
) -> darkmux_flow::FlowRecord {
    crate::dispatch::build_dispatch_record(
        darkmux_flow::Level::Info,
        role_id,
        session,
        execution,
        Some(model),
        phase_id,
        payload,
    )
}

/// The `dispatch.complete` payload of one direct model call: one turn, no tools, no
/// compactions, its own wall clock and reply size, and the five token counts from the same
/// [`DirectTokens`](crate::dispatch_envelope::DirectTokens) the hosted envelope prints, so every
/// single-call producer (hosted, local, the `dispatch.single_shot` step kind, a `dispatch.map`
/// item) agrees on the key set and the total rule. Counts are absent when unreported.
pub(crate) fn single_call_complete(tokens: &crate::dispatch_envelope::DirectTokens, wall_ms: u64, reply_chars: u64) -> DispatchEndPayload {
    DispatchEndPayload {
        result_class: Some(ResultClass::Ok),
        exit_code: Some(0),
        total_tools: Some(0),
        total_compactions: Some(0),
        wall_ms: Some(wall_ms),
        stdout_chars: Some(reply_chars),
        prompt_tokens: tokens.prompt_tokens,
        completion_tokens: tokens.completion_tokens,
        total_tokens: tokens.total_tokens,
        reasoning_tokens: tokens.reasoning_tokens,
        cached_tokens: tokens.cached_tokens,
        ..DispatchEndPayload::new(1)
    }
}

/// The terminal of a single-shot dispatch whose call answered: `complete` as
/// `dispatch.complete`, unless (#3445) the call stopped at its output `cap`
/// with no answer
/// ([`SingleShotReply::hit_cap_with_no_answer`](crate::single_shot::SingleShotReply::hit_cap_with_no_answer)).
/// That is a failed dispatch, never a clean one whose result is empty: the
/// terminal is `dispatch.error`, keeping the call's counts, wall time and
/// endpoint (the tokens were spent), and the error, which names the cap and
/// how to raise it (the `fails_at_cap` remedy), is returned. `record` builds
/// the path's record.
///
/// `fails_at_cap` is `None` for a lab dispatch (`DispatchOpts::lab_inputs`):
/// a lab run records the reply as it came, so its grading reads the empty
/// answer and the `length` finish, and the run keeps its manifest (a lab
/// dispatch that errors writes none). It is `None` too for radio's answering
/// seat (`dispatch_local_single_shot`), which refuses an empty answer itself.
fn close_answered_call<S: darkmux_flow::BookendSink + ?Sized>(
    session_emitter: &mut Option<darkmux_flow::session_presence::SessionEmitter>,
    bookend: &mut darkmux_flow::BookendGuard<'_, S>,
    record: impl Fn(darkmux_flow::Payload) -> darkmux_flow::FlowRecord,
    reply: &crate::single_shot::SingleShotReply,
    complete: DispatchEndPayload,
    cap: u32,
    fails_at_cap: Option<&str>,
) -> Result<()> {
    if let Some(raise) = fails_at_cap.filter(|_| reply.hit_cap_with_no_answer()) {
        let e = cap_hit_error(cap, complete.completion_tokens, raise);
        let failed = DispatchEndPayload {
            result_class: Some(ResultClass::Error),
            exit_code: None,
            error: Some(e.to_string()),
            ..complete
        };
        finish_single_call(session_emitter, bookend, record(darkmux_flow::Payload::DispatchError(failed)));
        return Err(e);
    }
    finish_single_call(session_emitter, bookend, record(darkmux_flow::Payload::DispatchComplete(complete)));
    Ok(())
}

/// (#3445) The error of a direct model call that stopped at its output cap of
/// `cap` with no answer; `raise` is how this caller's cap is raised.
pub(crate) fn cap_hit_error(cap: u32, completion_tokens: Option<u64>, raise: &str) -> anyhow::Error {
    let spent = completion_tokens.map(|n| format!(" after {n} completion tokens")).unwrap_or_default();
    anyhow!(
        "the model stopped at its output cap of {cap} tokens{spent} without writing an answer; \
         a reasoning model can spend the whole cap thinking. Raise the cap: {raise}"
    )
}

/// (#3445) How a hosted single-shot dispatch's cap is raised. A dispatch run
/// here for another machine got the default: a cross-machine job carries no
/// cap (`WorkJob` has no field for it), so the flag cannot help there.
fn hosted_cap_remedy(opts: &DispatchOpts) -> &'static str {
    match opts.remote_origin {
        Some(_) => {
            "a dispatch sent from another machine runs at the default cap, which the job does not carry; \
             run it on the machine that serves this endpoint with `darkmux dispatch --max-completion-tokens <n>`"
        }
        None => {
            "set `max_completion_tokens` in the mission step's config, or pass `darkmux dispatch --max-completion-tokens <n>`"
        }
    }
}

/// A direct single-shot dispatch's route label and what serves it: a server
/// darkmux starts is labeled by where it serves (its loopback port), as
/// every other path labels it; an unmanaged endpoint by its host.
fn direct_route(target: &crate::target::Target) -> (String, &'static str) {
    match target.route_label() {
        Some(label) if crate::engine_dispatch::is_engine_server(target) => (label, "engine server"),
        Some(label) => (label, "hosted"),
        None => (crate::target::endpoint_route_label(&target.endpoint, &target.model.id), "hosted"),
    }
}

/// The direct single-shot dispatch (#1177). Precondition: `target` is one
/// `try_resolve_unmanaged_target` routes here: an unmanaged endpoint, or a
/// server darkmux starts (#3448, made resident between `dispatch.start` and
/// the call).
fn dispatch_unmanaged(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    system_prompt: &str,
    provenance: &crate::role_inputs::PromptProvenance,
    target: &crate::target::Target,
    fails_at_cap: bool,
) -> Result<DispatchResult> {
    // (#3574) Where the request goes, decided before any record names it:
    // rec's own server when it serves the model (contract 4).
    let own = crate::engine_dispatch::decide_own(target, &opts.session);
    let target = &own.routed(target);
    let ep = &target.endpoint;
    let pm = &target.model;
    let session = &opts.session;
    let (label, served_by) = direct_route(target);
    darkmux_types::diag_eprintln!(
        "darkmux dispatch: runtime=direct ({served_by}), endpoint: {label}, model={}",
        pm.id
    );

    // (#1177) Resolve the URL + auth BEFORE emitting `dispatch start` — an auth
    // failure (missing Keychain item) then bails WITHOUT leaving an orphaned
    // in-flight session in the viewer.
    let url = target.chat_url.clone();
    let auth = own.auth(remote_auth_header(ep)?);
    let phase = opts.phase_id.as_deref();

    // (#2902 step 5, #3035) The budgets, BEFORE any bookend is emitted: the
    // endpoint's rolling-window budget, then this dispatch's own token cap
    // (`limits.tokens_per_dispatch`). Neither refuses a valid config: a
    // breach warns, or under an endpoint `wait` this blocks until there is
    // room (the wait is reported and extends the run's wall-clock bound). A
    // wait whose run is stopped (Ctrl-C, `mission abort`) returns before
    // anything was sent.
    // (#2344) Session-liveness heartbeat, opened BEFORE the budget gate
    // (#2902 step 5 review): a call held by its endpoint's budget is live
    // work, so the run shows on live surfaces while it waits, though no
    // bookend opens until the model call itself (contract 2). The in-process
    // twin of the container path's emitter (#638), keyed on the SAME
    // `session_id` the bookends use. Self-disables when Redis is unset.
    // Stopped explicitly before each terminal record below; for a `?`/panic
    // in between (a stopped wait included), `SessionEmitter::drop` (#2344)
    // removes the presence key itself.
    let mut session_emitter = darkmux_flow::session_presence::spawn_session_emitter(
        session,
        Some(opts.role_id.clone()),
        Some(pm.id.clone()),
    );
    let budget_caller = crate::budget::BudgetCaller {
        role_id: Some(&opts.role_id),
        session,
        execution,
        model: Some(&pm.id),
        phase_id: phase,
        profiles_file: opts.config_path.as_deref(),
    };
    crate::budget::admit_endpoint(ep, &budget_caller)?;
    let dispatch_bucket = std::sync::Mutex::new(
        crate::dispatch_budget::DispatchBudget::for_endpoint(ep).map_err(|e| anyhow!(e))?,
    );

    // (#1230 Packet 0) `dispatch_unmanaged` previously had NO bookend guard at
    // all — a panic mid-hosted-call (or any future early return added
    // between `open` and the terminal records below) could orphan a
    // `dispatch start` with no terminal. Same shared guard as the container
    // path (`DispatchBookendGuard`), through the process-wide default sink.
    let mut remote_flow_sink = |r: darkmux_flow::FlowRecord| {
        let _ = darkmux_flow::record(r);
    };
    let role_id_for_abort = opts.role_id.clone();
    let session_for_abort = session.clone();
    let execution_for_abort = execution.clone();
    let model_for_abort = pm.id.clone();
    let phase_for_abort = phase.map(str::to_string);
    let label_for_abort = label.clone();
    let on_abort = move |_id: &str, _kind: &str| {
        crate::dispatch::build_dispatch_record(
            darkmux_flow::Level::Error,
            &role_id_for_abort,
            &session_for_abort,
            &execution_for_abort,
            Some(&model_for_abort),
            phase_for_abort.as_deref(),
            darkmux_flow::Payload::DispatchError(DispatchEndPayload::aborted(Some(label_for_abort.clone()))),
        )
    };
    let mut bookend = darkmux_flow::BookendGuard::new(&mut remote_flow_sink, on_abort);

    // (#1177) Cap the prompt in the record (a brief can be KB-long) — capped
    // text + full `prompt_chars`, matching the container path.
    let mut start = DispatchStartPayload {
        endpoint: Some(label.clone()),
        prompt: Some(crate::dispatch::capped_prompt(&opts.message)),
        prompt_chars: Some(opts.message.chars().count() as u64),
        // (#2295) Same field, same reason as the container path's
        // `dispatch_start_payload`: the prompt is capped in the
        // record, so which records a dispatch was briefed on has to be
        // its own key on EVERY dispatch path, not just one.
        brief_refs: Some(opts.brief_refs.clone()),
        // (#3125) Its emitter (above) published its first beat.
        beats: darkmux_flow::session_presence::beats(session_emitter.as_ref()),
        ..Default::default()
    };
    // (#3363) What the system prompt was built from, as on every path.
    crate::role_inputs::stamp_prompt_inputs(&mut start, system_prompt, provenance);
    bookend.open(
        "dispatch",
        "dispatch",
        build_unmanaged_record(&opts.role_id, session, execution, &pm.id, phase, darkmux_flow::Payload::DispatchStart(start)),
    );
    // (#3448) A model on a server darkmux starts is made resident now,
    // between `dispatch.start` and the call, with its `dispatch.model.*`
    // records; a refusal is this execution's `dispatch.error`, with its code.
    // (#3504) A busy model waits as `fleet.busy_policy` says, at most the
    // call's own timeout.
    let wait = crate::engine_dispatch::BusyWait::configured(u64::from(opts.timeout_seconds), budget_caller);
    let resident = engine_resident(target, &own, &wait, |p| {
        let _ = darkmux_flow::record(build_unmanaged_record(&opts.role_id, session, execution, &pm.id, phase, p));
    });
    let _engine = match resident {
        Ok(ready) => ready,
        Err(refusal) => {
            finish_single_call(
                    &mut session_emitter,
                    &mut bookend,
                    build_unmanaged_record(
                        &opts.role_id,
                        session,
                        execution,
                        &pm.id,
                        phase,
                        darkmux_flow::Payload::DispatchError(DispatchEndPayload {
                            endpoint: Some(label.clone()),
                            error: Some(refusal.message().to_string()),
                            code: refusal.code().map(str::to_string),
                            ..DispatchEndPayload::new(0)
                        }),
                    ),
                );
            return Err(refusal.into_error());
        }
    };

    // (#3211) The turn's live evidence, as a container turn has it: the
    // opener now (PROMPT), coalesced heartbeats while a streamed reply
    // arrives (GEN), and the turn's record when it is in.
    let mut evidence = crate::direct_stream::TurnEvidence::open(
        target.dialect,
        (system_prompt.chars().count() + opts.message.chars().count()) as u64,
        HEARTBEAT_MIN_INTERVAL,
        |payload| {
            let _ = darkmux_flow::record(build_unmanaged_record(&opts.role_id, session, execution, &pm.id, phase, payload));
        },
    );
    let plain_body = single_shot_body(
        target.dialect,
        &target.wire_model(),
        system_prompt,
        &opts.message,
        opts.max_completion_tokens,
        ep.reasoning_effort.as_deref(),
    );

    let t0 = SystemTime::now();
    let (resp, req_body) = evidence.send(
        plain_body,
        |body, progress| remote_chat_completion(&url, auth.as_ref(), body, opts.timeout_seconds, progress),
        refused_stream_request,
    );
    let wall_ms = t0.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0);

    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            if call_may_have_spent(&e) {
                charge_unanswered_hosted_call(opts, execution, target, &label, &req_body, &dispatch_bucket, &budget_caller);
            }
            // (#2344) The one HTTP call is over — stop the beat before the
            // terminal record, so the live view drops the session instead of
            // waiting out the TTL. Same ordering as the container path's own
            // stop site.
            finish_single_call(
                &mut session_emitter,
                &mut bookend,
                build_unmanaged_record(
                    &opts.role_id,
                    session,
                    execution,
                    &pm.id,
                    phase,
                    darkmux_flow::Payload::DispatchError(DispatchEndPayload {
                        endpoint: Some(label.clone()),
                        wall_ms: Some(wall_ms),
                        error: Some(e.to_string()),
                        ..DispatchEndPayload::new(0)
                    }),
                ),
            );
            return Err(e);
        }
    };

    // One reading of the reply, through the shared seam: its text and its
    // counts. The usage record, the budget settle, the completion record and
    // the envelope all take their numbers from `counts`.
    let reply = crate::single_shot::extract_reply(&resp);
    warn_on_channel_markup(&reply.content, &pm.id);
    let counts = reply.counts.clone();
    evidence.ended(&resp, &counts);

    // (#2902 step 1a) The one usage record for this one model call — before
    // the terminal, so a reader of the stream sees the call's cost no later
    // than its completion.
    emit_single_shot_usage(
        &opts.role_id,
        session,
        execution,
        &pm.id,
        phase,
        reply.usage_payload(
            crate::usage::CallKind::SingleShot,
            Some(&opts.role_id),
            &pm.id,
            &label,
            ep.named_id(),
        ),
    );
    crate::budget::settle_dispatch_live(
        &dispatch_bucket,
        crate::budget::conservative_hosted_spend(
            counts.total_tokens(),
            single_shot_cap(opts.max_completion_tokens, ep.reasoning_effort.as_deref()),
            &req_body,
        ),
        &opts.role_id,
        &budget_caller,
    );

    // (#1444) The counts and the one-turn shape are owned by `single_call_complete`,
    // so this producer, the local one and the step kinds cannot drift apart.
    let complete_payload = DispatchEndPayload {
        endpoint: Some(label.clone()),
        ..single_call_complete(&crate::dispatch_envelope::DirectTokens::of(&counts), wall_ms, reply.content.len() as u64)
    };

    // (#2344) See the error arm above — the call is done, so the session is
    // no longer running; stop the beat before the terminal record. (#3445)
    // An empty answer at the cap ends it in `dispatch.error`, after the usage
    // record and the budget settle above: the call was made, its tokens spent.
    let answered = close_answered_call(
        &mut session_emitter,
        &mut bookend,
        |payload| build_unmanaged_record(&opts.role_id, session, execution, &pm.id, phase, payload),
        &reply,
        complete_payload,
        single_shot_cap(opts.max_completion_tokens, ep.reasoning_effort.as_deref()),
        fails_at_cap.then(|| hosted_cap_remedy(opts)),
    );

    let stdout = if opts.json {
        serde_json::to_string(&crate::dispatch_envelope::DirectDispatchEnvelope {
            result: "stop".to_string(),
            final_assistant: reply.content.clone(),
            metrics: crate::dispatch_envelope::DirectMetrics {
                model: pm.id.clone(),
                endpoint: label.clone(),
                wall_ms,
                turns: 1,
                finish_reason: resp
                    .pointer("/choices/0/finish_reason")
                    .or_else(|| resp.get("stop_reason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                first_token_ms: evidence.first_token_ms(),
                output_chunks: evidence.output_events(),
                reported_model: reply.model.clone(),
                reasoning_effort: crate::dispatch_envelope::effort_sent_in(&req_body),
                tokens: crate::dispatch_envelope::DirectTokens::of(&counts),
            },
        })
        .unwrap_or_else(|_| reply.content.clone())
    } else {
        reply.content
    };

    answered.map(|()| DispatchResult {
        exit_code: 0,
        stdout,
        stderr: String::new(),
        session_id: session.clone(),
        execution: Some(execution.clone()),
        out_dir: None,
        trajectory: None,
    })
}

/// The system prompt of a LOCAL single-shot dispatch: the caller's override
/// verbatim, else the role's prompt with the specialist preamble; then the
/// operator identity, never for a lab dispatch.
fn local_single_shot_system_prompt(
    opts: &DispatchOpts,
    resolved: &crate::role_inputs::ResolvedRole,
) -> Result<(String, crate::role_inputs::PromptProvenance)> {
    // (#1698 Packet B2) `system_prompt_override` skips BOTH the loader
    // lookup and the specialist-preamble prepend below — see the field's
    // own doc on `DispatchOpts` for why an override caller wants the exact
    // text it built, verbatim.
    let (system_prompt, mut provenance) = match &opts.system_prompt_override {
        Some(text) => (text.clone(), crate::role_inputs::PromptProvenance::default()),
        None => resolved.role_and_preamble(" — single-shot dispatch requires one")?,
    };
    // (#147, fresh-review finding) Operator-identity augmentation — this
    // path is only reached once the resolved brain is known to be LOCAL (a
    // remote resolution returns earlier via `dispatch_unmanaged`), so
    // `identity_augmentation_allowed`'s own remote-vs-local gate is
    // trivially satisfied here, and it applies even to an override.
    // Load-bearing, not cosmetic: `radio-router` was TOOL-LESS pre-#1698
    // Packet B too, so it already rode `dispatch()`'s CONTAINER path (every
    // tool-less local dispatch is augmented there — `identity_augmentation_
    // allowed` has no specialist/utility carve-out, only remote-vs-local).
    // Wiring this LIGHTER path without it would have been a silent
    // behavior regression for radio-router's live production dispatch, not
    // just an omission for some hypothetical future caller.
    let system_prompt = resolved.with_identity(system_prompt, true, &mut provenance);
    Ok((system_prompt, provenance))
}

/// (#1698 Packet B carry-list item — the container-path fix named in the
/// issue's live dogfood comment: "the route rides the FULL internal-runtime
/// container dispatch (image/workspace/out-dir spin) for a tool-less
/// single-shot — the routing seat should take a direct single-shot HTTP
/// path.") Container-free single-shot dispatch to a LOCAL LMStudio-loaded
/// model — a LOCAL peer of [`dispatch_unmanaged`] above, built to replace
/// `dispatch::dispatch` as the `local_dispatch` primitive
/// `darkmux_fleet::routing::dispatch_routed_via` takes (the EXACT
/// substitution seam #1509 built for `dispatch_as_crew_of_one` — see that
/// function's own doc: "Every caller ... passes the raw `crew::dispatch::
/// dispatch` primitive ... the CLI verb passes `dispatch_as_crew_of_one`
/// ... which runs the SAME primitive wrapped in a ... graph"). Radio's
/// ANSWERING seat (`src/radio_answer.rs`) is this function's caller;
/// (#2914) the ROUTING seat, its first caller, moved to the lean utility
/// path (`crate::utility::run_utility_single_shot`).
///
/// Mirrors [`dispatch_unmanaged`]'s shape — bookended `dispatch start`/
/// `dispatch complete`/`dispatch error` flow records (contract 2, dispatch
/// liveness), one HTTP call, no agent loop — but resolves + calls a LOCAL
/// LMStudio model via `crate::single_shot::single_shot_chat` instead of a
/// remote endpoint's chat-completions URL. Model resolution reuses
/// [`resolve_dispatch_model_internal`] — the SAME #1135-safe path (loads
/// the selected model at the profile's DECLARED `n_ctx` before dispatch,
/// then cross-checks against what's actually resident) the container path
/// uses, so this lighter path inherits the same JIT-load-at-4096
/// protection rather than reintroducing that regression class for a
/// "faster" dispatch.
///
/// A resolved profile pointing at a REMOTE endpoint still takes the light
/// REMOTE path ([`dispatch_unmanaged`]) — this function does not itself speak
/// to LMStudio unconditionally; it decides local-vs-remote the same way
/// [`dispatch`] does, just without ever falling through to the container.
///
/// **Refuses (`Err`) for a role that grants any tools**
/// (`role_wants_agentic_remote`) — this primitive has no agent loop and no
/// container, so a tool-bearing role could never actually use its tools
/// here; the caller should use the ordinary [`dispatch`] for those.
/// `radio-host`'s own manifest declares an empty `tool_palette.allow`
/// (see `src/radio_answer.rs`), so this
/// refusal is not expected to fire for its own caller in practice — it's a
/// safety rail for any FUTURE caller of this primitive with a tool-bearing
/// role, not a live code path today.
///
/// `opts.force_container` is deliberately NOT honored here (unlike
/// [`dispatch`]'s own remote branch) — a caller wanting the bench-
/// consistent container substrate should call [`dispatch`] directly, not
/// this container-free primitive.
///
/// **`opts.json` is also NOT honored (fresh-review finding, named rather
/// than silently gapped).** [`dispatch_unmanaged`] builds the `{"result":
/// "stop", "final_assistant": ..., "metrics": {...}}` envelope when
/// `opts.json` is set; this function always returns the bare completion
/// text in `stdout`, regardless of `opts.json`. `radio-router` (this
/// packet's own caller) sets `json: false`, so this doesn't bite in
/// practice today — but a FUTURE caller of this general primitive that
/// sets `json: true` would silently get plain text with no error, not the
/// envelope it asked for. Wiring the envelope is a small, well-scoped
/// follow-up when a real second caller needs it; left unbuilt here rather
/// than adding speculative shape for a consumer that doesn't exist yet.
pub fn dispatch_local_single_shot(opts: DispatchOpts) -> Result<DispatchResult> {
    // One execution: the record of every call below names it.
    let execution = &ExecutionId::mint();
    // (#2947) Bad enum config refuses before anything, same as `dispatch`.
    crate::user_files::preflight_with(darkmux_types::config_enum::Scope::Dispatch, opts.config_path.as_deref())?;
    darkmux_flow::daemon_probe::nudge_if_daemon_unreachable("dispatch");
    let resolved =
        crate::role_inputs::resolve_role(&opts)?.ok_or_else(|| anyhow!("role not found: {}", opts.role_id))?;
    let role = &resolved.role;

    if role_wants_agentic_remote(role) {
        bail!(
            "darkmux dispatch: role `{}` grants tools — the container-free single-shot \
             primitive has no agent loop and cannot serve a tool-bearing role; dispatch \
             through the ordinary internal-runtime path instead",
            opts.role_id
        );
    }

    // A profile pinned to a remote endpoint still takes the light REMOTE
    // path — never this function's own local HTTP call, and (per this
    // function's own doc) never the container either, since the tool-less
    // check above already ruled out the one case `dispatch()` would force
    // through the container for a remote target.
    // (#3035) A managed target's endpoint carries limits like any other.
    let (hosted, managed_pm) = split_route(route_dispatch(&opts)?);
    if let Some((_remote_role, system_prompt, pm, provenance)) = hosted {
        // (#2580 follow-up, same class as `dispatch()`'s own guard a few
        // hundred lines below) `dispatch_unmanaged` never reads `resume_from`
        // — no checkpoint, no container, nothing to resume INTO. This
        // container-free primitive is `dispatch_routed_via`'s
        // substitutable `local_dispatch` seam (see this function's own
        // doc), not just radio's private helper, so a future caller that
        // passes `resume_from` through unexamined would hit the exact
        // #2561 bypass this refuses before `dispatch_unmanaged` is ever
        // called: no HTTP request, no `dispatch.start` record, no tokens
        // spent.
        if opts.resume_from.is_some() {
            bail!(
                "darkmux dispatch: --resume-from is not supported on the \
                 unmanaged-endpoint single-shot dispatch path (role `{}` resolved to a \
                 bare hosted chat-completions call via the container-free \
                 single-shot primitive: no Docker, no container, no \
                 checkpoint). darkmux never silently starts a dispatch \
                 fresh under a name that looked like a resume: resume \
                 needs the container path (the ordinary `dispatch()` entry \
                 point with a tool-granting role): or drop --resume-from \
                 to start this role fresh on purpose.",
                opts.role_id
            );
        }
        // (#3445) `false`: see the empty-answer note at this function's end.
        return dispatch_unmanaged(&opts, execution, &system_prompt, &provenance, &pm, false);
    }

    let (system_prompt, provenance) = local_single_shot_system_prompt(&opts, &resolved)?;

    // (#1135-safe) Resolves the profile's model AND ensures it's loaded at
    // the profile's declared n_ctx — the same path the container dispatch
    // uses, so this lighter path can't reintroduce the JIT-load-at-4096
    // regression. `skip_lmstudio_residency` mirrors `dispatch()`'s OWN call
    // site exactly (`opts.model_base_url_override.is_some()`): an operator
    // (or a test — see `mock_dispatch_proof.rs`'s own comment on why this
    // flag exists) pointing this dispatch at a NON-LMStudio base URL has no
    // real LMStudio instance to probe residency against in the first
    // place — skipping is both what makes the mock-model harness usable
    // here and the genuinely correct behavior (checking residency against
    // the wrong server would be nonsensical, not just untestable).
    let model_id = resolve_dispatch_model_internal(
        role,
        opts.profile_name.as_deref(),
        opts.config_path.as_deref(),
        opts.model_base_url_override.is_some(),
        opts.allow_utility_model,
    )?;

    let session = &opts.session;
    let phase = opts.phase_id.as_deref();

    // (#3035) The managed endpoint's limits, before any bookend: its
    // rolling window (a `wait` holds the call, reported) and this
    // dispatch's own token cap.
    let budget_caller = crate::budget::BudgetCaller {
        role_id: Some(&opts.role_id),
        session,
        execution,
        model: Some(&model_id),
        phase_id: phase,
        profiles_file: opts.config_path.as_deref(),
    };
    let dispatch_bucket = admit_local_single_shot(&opts, managed_pm.as_ref(), &model_id, &budget_caller)?;

    // (#2344) Session-liveness heartbeat — see the hosted path above for the
    // full reasoning. This is the primitive `darkmux acp`'s radio answering
    // seat runs on (`src/radio_answer.rs` via
    // `darkmux_fleet::routing::dispatch_routed_via`; #2914 moved the
    // routing seat to the lean utility path, which beats no presence), so
    // before this the
    // ONLY interactive local-AI surface darkmux ships was also the one the
    // live fleet view could never show as running.
    let mut session_emitter = darkmux_flow::session_presence::spawn_session_emitter(
        session,
        Some(opts.role_id.clone()),
        Some(model_id.clone()),
    );
    // (#3125) Spawned before the `dispatch.start` below, which promises the
    // beat only once it published.

    let mut flow_sink = |r: darkmux_flow::FlowRecord| {
        let _ = darkmux_flow::record(r);
    };
    let role_id_for_abort = opts.role_id.clone();
    let session_for_abort = session.clone();
    let execution_for_abort = execution.clone();
    let model_for_abort = model_id.clone();
    let phase_for_abort = phase.map(str::to_string);
    let on_abort = move |_id: &str, _kind: &str| {
        crate::dispatch::build_dispatch_record(
            darkmux_flow::Level::Error,
            &role_id_for_abort,
            &session_for_abort,
            &execution_for_abort,
            Some(&model_for_abort),
            phase_for_abort.as_deref(),
            darkmux_flow::Payload::DispatchError(DispatchEndPayload::aborted(None)),
        )
    };
    let mut bookend = darkmux_flow::BookendGuard::new(&mut flow_sink, on_abort);

    bookend.open(
        "dispatch",
        "dispatch",
        build_unmanaged_record(
            &opts.role_id,
            session,
            execution,
            &model_id,
            phase,
            darkmux_flow::Payload::DispatchStart({
                let mut start = DispatchStartPayload {
                    prompt: Some(crate::dispatch::capped_prompt(&opts.message)),
                    prompt_chars: Some(opts.message.chars().count() as u64),
                    // (#2295) Same field, same reason — see the hosted path above.
                    brief_refs: Some(opts.brief_refs.clone()),
                    beats: darkmux_flow::session_presence::beats(session_emitter.as_ref()),
                    ..Default::default()
                };
                // (#3363) What the system prompt was built from, as on every path.
                crate::role_inputs::stamp_prompt_inputs(&mut start, &system_prompt, &provenance);
                start
            }),
        ),
    );


    let t0 = SystemTime::now();
    let req = crate::single_shot::SingleShotRequest {
        base_url: opts.model_base_url_override.as_deref(),
        model: &model_id,
        system: &system_prompt,
        user: &opts.message,
        // (#1256 dialect note) local single-shot temperature — a bounded
        // classification task benefits from a low-variance decision, same
        // spirit as the review pipeline's own probe/judge seats (0.2).
        temperature: 0.2,
        max_tokens: opts.max_completion_tokens.unwrap_or(4096),
        timeout_seconds: opts.timeout_seconds,
    };
    let result = crate::single_shot::single_shot_chat(&req);
    let wall_ms = t0.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0);

    let reply = match result {
        Ok(r) => r,
        Err(e) => {
            // (#2240) `model_id` is now darkmux's namespaced IDENTIFIER, which
            // LMStudio 400s on when the instance is gone instead of silently
            // JIT-loading a fresh copy the way a bare key did. Say what that
            // actually means before handing the raw error on.
            let e = with_residency_lost_context(&model_id, e);
            // (#2344) The call is over — stop the beat before the terminal.
            finish_single_call(
                &mut session_emitter,
                &mut bookend,
                build_unmanaged_record(
                    &opts.role_id,
                    session,
                    execution,
                    &model_id,
                    phase,
                    darkmux_flow::Payload::DispatchError(DispatchEndPayload {
                        wall_ms: Some(wall_ms),
                        error: Some(e.to_string()),
                        ..DispatchEndPayload::new(0)
                    }),
                ),
            );
            return Err(e);
        }
    };
    warn_on_channel_markup(&reply.content, &model_id);

    // (#2902 step 1a) The one usage record for this one model call. The
    // endpoint is the LMStudio base `single_shot_chat` just called (the
    // override when set, else the configured `lmstudio_url`).
    emit_single_shot_usage(
        &opts.role_id,
        session,
        execution,
        &model_id,
        phase,
        reply.usage_payload(
            crate::usage::CallKind::SingleShot,
            Some(&opts.role_id),
            &model_id,
            &crate::usage::lmstudio_endpoint(opts.model_base_url_override.as_deref()),
            tailer_endpoint_id(managed_pm.as_ref()).as_deref(),
        ),
    );
    settle_local_single_shot(
        dispatch_bucket.as_ref(),
        crate::budget::conservative_spend(
            reply.counts.total_tokens(),
            req.max_tokens,
            &format!("{system_prompt}{}", opts.message),
        ),
        &opts.role_id,
        &budget_caller,
    );

    // The call's own counts, the ones its usage record carries, through the
    // same `single_call_complete` as `dispatch_unmanaged`.
    let complete_payload = single_call_complete(
        &crate::dispatch_envelope::DirectTokens::of(&reply.counts),
        wall_ms,
        reply.content.len() as u64,
    );

    // (#2344) See the error arm above — stop the beat before the terminal.
    // (#3445) Unlike `dispatch_unmanaged`, an empty answer at the cap
    // completes here: this path's one caller is radio's answering seat (on
    // this machine, or a peer's `single_shot` job), which refuses an empty
    // answer itself, naming the setting that raises its cap.
    finish_single_call(
        &mut session_emitter,
        &mut bookend,
        build_unmanaged_record(
            &opts.role_id,
            session,
            execution,
            &model_id,
            phase,
            darkmux_flow::Payload::DispatchComplete(complete_payload),
        ),
    );

    Ok(DispatchResult {
        exit_code: 0,
        stdout: reply.content,
        stderr: String::new(),
        session_id: session.clone(),
        execution: Some(execution.clone()),
        out_dir: None,
        trajectory: None,
    })
}

/// (#2131 review round 2, NEW-2) RAII wrapper around one `child_registry`
/// registration — `Drop` deregisters unconditionally, so an early `?`
/// return or a panic between registering the container child's pid
/// (`dispatch`, right after `cmd.spawn()`) and the point its wait normally
/// completes can no longer leak the registration. A leaked pid is worse
/// than a missed deregister: once THIS process's child has exited and the
/// OS recycles the pid number, a later `kill_all` (an armed launcher's
/// watchdog, or the trajectory tailer's own interrupt check) would signal
/// an unrelated process that happens to have reused it. Holding the guard
/// alive for the pid's whole registered lifetime — rather than pairing
/// explicit `register`/`deregister` calls by hand at every exit path —
/// makes that structurally impossible instead of a discipline every new
/// early return has to remember.
struct PidRegistration(u32);

impl PidRegistration {
    fn new(pid: u32) -> Self {
        darkmux_types::child_registry::register(pid);
        Self(pid)
    }
}

impl Drop for PidRegistration {
    fn drop(&mut self) {
        darkmux_types::child_registry::deregister(self.0);
    }
}

/// (#2234) RAII backstop for a background dispatch-lifetime thread's "stop"
/// flag — an `Arc<AtomicBool>` a spawned thread polls to learn the dispatch
/// is over. `dispatch()` has three of these: the trajectory tailer's
/// `stop_flag`, the telemetry sampler's `sampler_stop`, and (#2641
/// follow-up review, MUST FIX 2) the inactivity watchdog's
/// `watchdog_abandoned` — deliberately NOT `watchdog_done` (see
/// `run_watchdog`'s own doc for why guarding `watchdog_done` itself was
/// wrong: it is the ONLY signal that licenses the watchdog to skip its
/// kill entirely, and a panicked main thread has proven nothing about
/// whether the container is actually gone). All three follow the
/// identical broken shape this guard exists to close: every EXPLICIT
/// `.store(true, …)` call on each flag sits on a normal-return path in
/// `dispatch()` (the `wait_with_output` error arm, the
/// interrupt-and-non-success branch, the natural end-of-function success
/// path — see each thread's own spawn site for its specific set), so a
/// PANIC unwinding through the lines between a flag's creation and those
/// stores skips every one of them. The flag stays false, and the thread
/// it gates — a SEPARATE OS thread that does NOT die with a caught panic
/// — keeps running forever in any process that survives the panic, which
/// is the common case, not the rare one: `darkmux_fleet::execute_job` (the
/// serve daemon's fleet listener runs every submitted job through it — ONE
/// `catch_unwind`, not two independent ones) wraps a dispatch in `catch_unwind` for
/// exactly this reason, so one bad dispatch doesn't take the whole
/// long-lived process down. Catching the panic kills only the panicking
/// thread; each of these three threads is separate and survives it. Left
/// unguarded: the tailer keeps polling `trajectory.jsonl` every 250ms
/// forever; the sampler keeps shelling out to enumerate loaded models,
/// sampling host telemetry, and running the thermal governor every 2s
/// forever — against a dead dispatch's session/role/mission, and able to
/// write `pace.json` or a crawl mission's STOP file for a run that no
/// longer exists; and (pre-#2641) the watchdog kept polling to its FULL
/// inactivity deadline — which can be minutes — before firing the
/// persistent kill, leaving `ContainerKillGuard` (#2233)'s single
/// fire-and-forget `docker kill` as the only thing actually trying to
/// stop the container for the whole gap. `watchdog_abandoned` closes that
/// gap: the watchdog's poll loop checks it every 500ms and, once set,
/// breaks out of the deadline wait immediately and runs the SAME
/// persistent, retrying, probe-confirmed kill (`watchdog_finalize_kill`)
/// a genuine timeout would — no watered-down substitute, just sooner.
///
/// Same shape as `PidRegistration` / `ContainerKillGuard` above: Drop fires
/// unconditionally, including on unwind, so there is no exit path left to
/// enumerate by hand. Setting an already-true flag (every happy/error path
/// already does this explicitly) is a harmless idempotent store — this
/// guard is a backstop for the panic case, not a replacement for the
/// existing explicit stores, which stay so each flag flips the instant its
/// deciding branch is known rather than waiting on scope unwind.
struct StopFlagGuard(Arc<AtomicBool>);

impl Drop for StopFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Best-effort `docker kill <name>` — the ONE place that knows how darkmux
/// stops a container by its deterministic name, shared by the inactivity
/// watchdog, the `wait_with_output()` error teardown, and the interrupt
/// teardown (#2131 review round 2, NEW-1 — before this, the interrupt
/// branch killed only the registered `docker run` CLIENT pid, which does
/// NOT stop the container: `docker run` in attached/foreground mode
/// cannot forward an unforwardable `SIGKILL` to it, so the container ran
/// on, orphaned, while the error text falsely claimed it had been killed
/// — measured live via `docker ps` still showing it `Up`). Fire-and-forget:
/// a failure (docker not running, the container already gone) is silently
/// swallowed, matching every call site's prior behavior — there is
/// nowhere left to report it to at a teardown point, and the caller
/// (`dispatch`) still returns its own real error either way.
///
/// (#3112 review, round 3) `sandbox` is the handle the backend returned at
/// spawn, so the stop goes to the backend the sandbox was started in, never
/// to whatever `runtime.sandbox` says at kill time: a `config set` while a
/// Docker dispatch runs must not send its kill to Seatbelt and leave the
/// container running. Every stop, probe and watchdog kill in this file takes
/// that handle.
fn kill_dispatch_sandbox(sandbox: &darkmux_sandbox::SandboxHandle) {
    let _ = darkmux_sandbox::for_handle(sandbox).kill(sandbox).output();
}

/// (#2925) A stop that ends ONE dispatch: the budget pacer saw this run's
/// own mission aborted or finalized, or its own phase abandoned
/// (`budget::run_stop_reason`). Deliberately NOT `interrupt::mark_interrupted`:
/// that flag is process-global and sticky, so a mission launch running steps
/// of other phases concurrently had every dispatch killed when one phase was
/// abandoned. The global flag stays for Ctrl-C and SIGTERM. The sampler
/// requests the stop; the tailer kills this dispatch's container and the
/// teardown after the wait reports it, exactly as an interrupt would, for
/// this dispatch only.
#[derive(Clone)]
struct DispatchStop {
    reason: Arc<Mutex<Option<String>>>,
    /// (#3112) The sandbox as spawned: see [`kill_dispatch_sandbox`].
    sandbox: darkmux_sandbox::SandboxHandle,
    /// The watchdog's "main thread is gone, kill now" flag (its retried,
    /// probe-confirmed kill). Set when this stop's own single `docker kill`
    /// fails, so a stuck container is never left to the inactivity timeout,
    /// which is off when the timeout is 0.
    watchdog_handoff: Arc<AtomicBool>,
}

impl DispatchStop {
    fn new(sandbox: darkmux_sandbox::SandboxHandle) -> Self {
        Self {
            reason: Arc::new(Mutex::new(None)),
            sandbox,
            watchdog_handoff: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Record why this dispatch must end. The first reason wins.
    fn request(&self, reason: String) {
        let mut slot = self.reason.lock().unwrap_or_else(|p| p.into_inner());
        slot.get_or_insert(reason);
    }

    fn reason(&self) -> Option<String> {
        self.reason.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn is_requested(&self) -> bool {
        self.reason().is_some()
    }

    /// Stop this dispatch's container, and only it. A failed `docker kill`
    /// hands the container to the watchdog's retried kill at once.
    fn kill_container(&self) {
        let killed = darkmux_sandbox::for_handle(&self.sandbox)
            .kill(&self.sandbox)
            .output()
            .is_ok_and(|o| o.status.success());
        if !killed {
            self.watchdog_handoff.store(true, Ordering::SeqCst);
        }
    }

    /// The flag the watchdog is built on, so [`Self::kill_container`] can wake it.
    fn watchdog_handoff(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.watchdog_handoff)
    }
}

/// (#3559) A sandbox on the host can listen beyond the loopback, which its
/// kernel sandbox cannot prevent ([`crate::sandbox_listeners`]): while the
/// dispatch runs, its listeners are read every second, and one past the
/// loopback (or a listing that cannot be read twice running) requests this
/// dispatch's own stop with the reason. The tailer then kills the sandbox,
/// and the stop's teardown closes the run with a `dispatch.error` naming
/// the address and port, as any stop scoped to a dispatch does. `leader` is
/// the process the backend's command started (its launcher, which leads
/// the sandbox's process group). `None` for a container.
/// `way_back` is the dispatch's own way back to Docker, from its one read.
fn watch_dispatch_listeners(
    sandbox: &darkmux_sandbox::SandboxHandle,
    leader: u32,
    local_stop: &DispatchStop,
    way_back: String,
) -> Option<crate::sandbox_listeners::ListenerWatch> {
    let stop = local_stop.clone();
    crate::sandbox_listeners::watch(sandbox, leader, "a dispatch", way_back, move |why| stop.request(why))
}

/// The terminal record's payload and level for a container dispatch: a clean
/// exit is a `dispatch.complete` at info, any other a `dispatch.error`. The
/// one rule is `ResultClass::of_exit`, which a `darkmux dispatch` run's own
/// envelope reads too (`dispatch_as_crew_of_one`).
fn terminal_payload(exit_code: i32, payload: DispatchEndPayload) -> (darkmux_flow::Payload, darkmux_flow::Level) {
    match ResultClass::of_exit(exit_code) {
        ResultClass::Ok => (darkmux_flow::Payload::DispatchComplete(payload), darkmux_flow::Level::Info),
        ResultClass::Error | ResultClass::Unknown => (darkmux_flow::Payload::DispatchError(payload), darkmux_flow::Level::Error),
    }
}

/// Whether a container dispatch that did not exit cleanly was ended by a
/// signal or by a stop scoped to it. Gated on a failed exit: both signals are
/// sticky, so one that arrived at any point must not turn a genuinely clean
/// exit-0 result into a discarded "interrupted" error (#2131 NEW-4).
fn run_was_killed(local_stop: &DispatchStop, exited_cleanly: bool) -> bool {
    !exited_cleanly && (darkmux_types::interrupt::is_set() || local_stop.is_requested())
}

/// The error for a dispatch ended mid-run: by a signal (the launcher reads
/// [`darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL`] as "the whole run was
/// interrupted"), or by a stop scoped to this dispatch, which is reported as
/// itself, because a phase stop is not a run-wide interrupt. It names the
/// container, or for a sandbox on the host the sandbox (#3567).
fn killed_mid_run_error(sandbox: &darkmux_sandbox::SandboxHandle, local_stop: &DispatchStop) -> anyhow::Error {
    let (what, ended) = if sandbox.backend.on_host() {
        (on_host_named(sandbox), "ended")
    } else {
        (format!("the container `{}`", sandbox.id), "killed")
    };
    let dispatch = if sandbox.backend.on_host() { "darkmux-runtime dispatch" } else { "darkmux-runtime container dispatch" };
    match (darkmux_types::interrupt::is_set(), local_stop.reason()) {
        (false, Some(reason)) => anyhow!("{dispatch} was stopped ({reason}) : {what} was {ended} mid-run"),
        _ => anyhow!(
            "{dispatch} {} (SIGINT/SIGTERM/SIGHUP): {what} was {ended} mid-run",
            darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL
        ),
    }
}

/// (#3121) The terminal of a container dispatch that ended mid-run, by a
/// signal or scoped stop ([`killed_mid_run_error`]) or a failed wait: a
/// `dispatch.error` at `Error` level carrying that error, and what the
/// execution did before it, read from the same trajectory fold the clean
/// path's [`build_dispatch_complete_payload`] reads. Without it the bookend
/// guard's Drop wrote "early return or panic" with 0 turns for a run someone
/// deliberately stopped. The container did not finish, so there is no exit
/// code or output to report, and the host window is not read (the sampler
/// is stopped and its window dropped at teardown).
fn ended_mid_run_terminal(
    error: &str,
    wall_ms: u64,
    summary: &TrajectorySummary,
    endpoint: Option<&str>,
    resume_from: Option<&std::path::Path>,
    workspace_changes: Option<darkmux_flow::payload::WorkspaceChanges>,
) -> (darkmux_flow::Payload, darkmux_flow::Level) {
    let payload = DispatchEndPayload {
        error: Some(error.to_string()),
        stdout_chars: None,
        stderr_chars: None,
        stderr_excerpt: None,
        exit_code: None,
        host_window: None,
        // A non-zero exit code is what makes the builder's `result_class`
        // `Error`; the code itself is cleared above.
        ..build_dispatch_complete_payload(
            wall_ms,
            "",
            "",
            1,
            summary,
            endpoint,
            &HostStats::default(),
            &HostExtras::default(),
            resume_from,
            None,
            workspace_changes,
        )
    };
    (darkmux_flow::Payload::DispatchError(payload), darkmux_flow::Level::Error)
}

type SamplerOutcome = (HostStats, HostExtras, crate::thermal_governor::ThermalLadderSummary);

/// (#3074) Join `handle`, giving up after `bound`. `None` means the thread was
/// still running at the deadline and is detached, never waited on again.
fn join_within<T>(handle: thread::JoinHandle<T>, bound: Duration) -> Option<thread::Result<T>> {
    let deadline = Instant::now() + bound;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(JOIN_POLL);
    }
    Some(handle.join())
}

/// How often [`join_within`] checks whether the thread has finished.
const JOIN_POLL: Duration = Duration::from_millis(10);

/// (#3074) How long dispatch completion waits for the telemetry sampler after
/// asking it to stop: the longest single tick it can be inside. A tier-5 eject
/// lists residents (`lms ps`, run twice, each bounded by `DEFAULT_LIST_BOUND`)
/// and unloads one (bounded by the model-load timeout), so the bound is
/// `model_load_timeout_seconds() + 2 x DEFAULT_LIST_BOUND + 5s of slack`
/// (665s by default). Derived from the same knobs those calls read, so raising
/// the load timeout cannot leave this bound shorter than the call it waits on.
/// Past it something is hung.
fn sampler_join_bound() -> Duration {
    darkmux_profiles::gestalt_host::resolved_load_deadline().0
        + 2 * darkmux_profiles::gestalt_host::DEFAULT_LIST_BOUND
        + SAMPLER_JOIN_SLACK
}

/// (#3074) Slack on top of the calls [`sampler_join_bound`] sums, for the
/// sampler's own work around them.
const SAMPLER_JOIN_SLACK: Duration = Duration::from_secs(5);

/// (#3074) The sampler thread as its two exits hand it over: the stop flag
/// that ends its loop, the handle to join, and how long to wait for it.
struct SamplerThread<'a> {
    stop: &'a AtomicBool,
    handle: thread::JoinHandle<SamplerOutcome>,
    bound: Duration,
}

/// (#3074) The sampler's readings once it has stopped. A panicked sampler and
/// one still running at the deadline both yield `None` for the ladder, not a
/// zeroed summary (#2774 review C3: `0 episodes / 0 ms` is not a possible live
/// reading, so zeros would read as "never throttled").
fn join_sampler(
    handle: thread::JoinHandle<SamplerOutcome>,
    bound: Duration,
) -> (HostStats, HostExtras, Option<crate::thermal_governor::ThermalLadderSummary>) {
    match join_within(handle, bound) {
        Some(Ok((stats, extras, ladder))) => (stats, extras, Some(ladder)),
        _ => (HostStats::default(), HostExtras::default(), None),
    }
}

/// (#889, #2131) The teardown both early exits of `dispatch()` share (the
/// failed wait and the interrupted or stopped run): tell the watchdog the
/// wait is over, kill the container by name, stop and join the watchdog and
/// the sampler, then stop and join the tailer. The tailer needs `stop_flag`
/// on the failed-wait path, where nothing else ends its loop.
fn teardown_container_threads(
    sandbox: &darkmux_sandbox::SandboxHandle,
    watchdog_done: &AtomicBool,
    watchdog_handle: thread::JoinHandle<WatchdogWake>,
    sampler: SamplerThread<'_>,
    stop_flag: &AtomicBool,
    tailer_handle: thread::JoinHandle<TrajectorySummary>,
) -> TrajectorySummary {
    watchdog_done.store(true, Ordering::SeqCst);
    kill_dispatch_sandbox(sandbox);
    let _ = watchdog_handle.join();
    sampler.stop.store(true, Ordering::SeqCst);
    let _ = join_within(sampler.handle, sampler.bound);
    stop_flag.store(true, Ordering::SeqCst);
    tailer_handle.join().unwrap_or_default()
}

// (#2232) The inactivity watchdog is the UNATTENDED safety net, and its kill
// used to be one fire-and-forget `docker kill` after which the thread
// RETURNED. A single transient docker failure (dockerd busy or restarting, an
// API hiccup) therefore retired the watchdog while the main thread sat in
// `wait_with_output()` — which has no timeout of its own — so a genuinely hung
// container hung the dispatch forever: the net failing open in exactly the
// case it exists for. The constants below make the kill persistent instead.
/// Total kill attempts before the watchdog admits defeat (loudly). Five with
/// the backoff below spans ~3.75s of daemon trouble, which covers the
/// transient class this exists for (a busy or restarting dockerd) while
/// staying an order of magnitude under the inactivity budget it fires from —
/// and, since `dispatch` joins this thread, bounding how long any teardown
/// path can wait on it. A container a healthy daemon cannot remove in five
/// escalating attempts is not a retry problem; it is an operator problem, and
/// the warning says so rather than looping forever. (#2232)
const CONTAINER_KILL_MAX_ATTEMPTS: u32 = 5;
/// Doubles each attempt (250ms · 500ms · 1s · 2s between the five tries).
/// Starts short because most kills succeed on the first try and a retry that
/// waits a full second before its second attempt would add latency to the
/// common transient case; doubles so the tail of the window is spent waiting
/// rather than hammering a daemon that is already struggling. (#2232)
const CONTAINER_KILL_BASE_BACKOFF: Duration = Duration::from_millis(250);
/// Attempts 1..=2 use `docker kill`; the rest escalate to `docker rm -f`.
/// Two tries of the gentler verb, because a `kill` that failed once on a busy
/// daemon usually succeeds on the retry; after that, repeating a verb that is
/// still failing is not a strategy, so escalate to the one that also removes a
/// container stuck in a state `kill` will not touch. (#2232)
const CONTAINER_KILL_ESCALATE_AFTER: u32 = 2;

/// (#2232) What the persistent kill actually established — the distinction
/// the old fire-and-forget kill could not make, because it discarded the very
/// exit status that carries it.
#[derive(Debug, PartialEq, Eq)]
enum KillOutcome {
    /// The container was OBSERVED — a successful `docker kill`, a `docker
    /// rm -f` that really removed something, or a probe that saw it running —
    /// and is now stopped.
    Confirmed { attempts: u32 },
    /// docker answered every probe conclusively and NEVER showed the
    /// container at all: not running, and no attempt ever proved it existed.
    /// Distinct from `Confirmed` because "never seen" is not "seen stopped" —
    /// a container being created right now (an `--image` still being pulled)
    /// looks exactly like this. (#2232, round 2)
    ///
    /// **This is the pull window (#2252).** When the inactivity deadline
    /// fires while `docker run` is still pulling a BYO `--image`, the watchdog
    /// burns its budget against a container that does not exist yet and
    /// settles here. It does NOT retire: `rearm_after_absent_kill` re-arms the
    /// deadline for a full budget and the watchdog keeps watching, so the
    /// container that eventually starts is still covered. The pull's own time
    /// is therefore never charged against the dispatch, and a container that
    /// never appears ends the watchdog when `docker run` returns and the main
    /// thread sets `watchdog_done`.
    ///
    /// Before #2252 the thread returned here, the pull finished, and the
    /// container ran UNWATCHED with the main thread parked in
    /// `wait_with_output()` and nothing left that could kill it. The outcome
    /// used to read `Confirmed { attempts: 1 }` at ~0s and lie (#2232 round 2).
    ///
    /// [#2252]: https://github.com/kstrat2001/darkmux/issues/2252
    Absent { attempts: u32 },
    /// Every attempt was exhausted and the container could NEVER be shown to
    /// be stopped. It may still be running.
    Unconfirmed { attempts: u32, last_error: String },
}

impl KillOutcome {
    /// The operator-facing warning for a give-up — `None` when the kill was
    /// confirmed. Giving up is allowed; giving up QUIETLY is the failure mode
    /// #2232 is about, so the give-up path carries its own message as a value
    /// rather than trusting a call site to remember to print one. (#2232)
    fn warning(&self, sandbox: &darkmux_sandbox::SandboxHandle) -> Option<String> {
        if sandbox.backend.on_host() {
            self.on_host_warning(sandbox)
        } else {
            self.container_warning(&sandbox.id)
        }
    }

    /// (#3567) [`KillOutcome::warning`] for a sandbox on the host: no
    /// container and no docker command.
    fn on_host_warning(&self, sandbox: &darkmux_sandbox::SandboxHandle) -> Option<String> {
        let named = on_host_named(sandbox);
        match self {
            KillOutcome::Confirmed { .. } => None,
            KillOutcome::Absent { attempts } => Some(format!(
                "darkmux dispatch: ⚠ the inactivity watchdog did not find {named} across {attempts} \
                 attempts — nothing was ended. It may not have started yet, or have ended as the \
                 deadline fired, so the watchdog re-arms for a full budget and keeps watching it. \
                 (#2232, #2252)"
            )),
            KillOutcome::Unconfirmed { attempts, last_error } => Some(format!(
                "darkmux dispatch: ⚠ the inactivity watchdog could not confirm {named} stopped \
                 after {attempts} attempts (its kill, then its remove) — it may still be running \
                 and holding its model load. Stop its processes by hand. Last error: {last_error} \
                 (#2232)"
            )),
        }
    }

    /// [`KillOutcome::warning`] for the container `container_name`.
    fn container_warning(&self, container_name: &str) -> Option<String> {
        match self {
            KillOutcome::Confirmed { .. } => None,
            // Deliberately NOT the "may still be running and holding its
            // model load" alarm: docker told us, conclusively and repeatedly,
            // that there is no such container. What the operator needs to
            // know is the other thing — the watchdog had nothing to kill, so
            // whatever the deadline fired against is not accounted for yet.
            KillOutcome::Absent { attempts } => Some(format!(
                "darkmux dispatch: ⚠ the inactivity watchdog found NO container named \
                 `{container_name}` across {attempts} attempts — nothing was killed. Its \
                 container is probably still being created (an `--image` pulled inline by \
                 `docker run` can take longer than the inactivity budget), so the watchdog \
                 re-arms for a full budget and keeps watching it. (#2232, #2252)"
            )),
            KillOutcome::Unconfirmed { attempts, last_error } => Some(format!(
                "darkmux dispatch: ⚠ the inactivity watchdog could not confirm container \
                 `{container_name}` stopped after {attempts} attempts (`docker kill`, then \
                 `docker rm -f`) — it may still be running and holding its model load. Check \
                 `docker ps` and stop it by hand. Last docker error: {last_error} (#2232)"
            )),
        }
    }

    /// The three-state summary the watchdog thread hands to the main thread
    /// through an atomic. (#2232)
    fn disposition(&self) -> KillDisposition {
        match self {
            KillOutcome::Confirmed { .. } => KillDisposition::Confirmed,
            KillOutcome::Absent { .. } => KillDisposition::Absent,
            KillOutcome::Unconfirmed { .. } => KillDisposition::Unconfirmed,
        }
    }
}

/// (#2232) What the persistent kill established, in the form the main thread
/// reads back out of an `AtomicU8` after joining the watchdog. A single
/// three-state value rather than a pair of bools so the impossible fourth
/// state ("confirmed AND absent") is unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillDisposition {
    Confirmed,
    Absent,
    Unconfirmed,
}

impl KillDisposition {
    fn code(self) -> u8 {
        match self {
            KillDisposition::Confirmed => 0,
            KillDisposition::Absent => 1,
            KillDisposition::Unconfirmed => 2,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            0 => KillDisposition::Confirmed,
            1 => KillDisposition::Absent,
            // FAIL CLOSED. Every other byte is a state we cannot account for
            // — an atomic never written because the watchdog panicked before
            // reaching its store, a future variant an older reader does not
            // know. `Confirmed` is the only value that licenses the marker to
            // claim a kill happened, so it must never be something a surprise
            // byte can decay into; `Unconfirmed` merely tells the operator to
            // check `docker ps`, which is the safe thing to be wrong about.
            // Unreachable today (the watchdog writes only 0/1/2) and costless
            // to keep that way. (#2232, round 3)
            _ => KillDisposition::Unconfirmed,
        }
    }
}

/// (#2232) What one `docker ps` probe established about `container_name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Liveness {
    /// A successful `docker ps` listed it — it is running RIGHT NOW.
    Running,
    /// A successful `docker ps` listed nothing. docker answered, and its
    /// answer is "there is no running container by that name". Note what this
    /// does NOT distinguish (measured on docker 29.1.3): a container that ran
    /// and exited, one still in `created` state, and one that has never been
    /// created all produce exit 0 + empty stdout. So this is "not running",
    /// never "was running and stopped" — the caller supplies that half from
    /// whether it ever observed the container itself. Round 1 of #2232
    /// collapsed the two and re-opened the fail-open it was fixing.
    NotPresent,
    /// The probe itself failed — a non-zero exit, a docker binary that will
    /// not spawn. *Absence of evidence*, and reading it as "gone" would
    /// reintroduce the exact fail-open this issue is about: a dockerd that is
    /// down fails this probe for the same reason it failed the kill.
    Unknown,
}

fn probe_container_liveness(sandbox: &darkmux_sandbox::SandboxHandle) -> Liveness {
    // A listing by exact name, running containers only. The backend
    // anchors the name and escapes it (Docker's `name` filter is a Go
    // regexp, and the sanitizer upstream lets `.` through), so only this
    // container matches. Do NOT move this toward `stopped_too` or a prefix
    // listing: a stopped container would read as alive, and a prefix would
    // match every container whose name merely STARTS with this one's.
    // (#2232, #3552)
    let backend = darkmux_sandbox::for_handle(sandbox);
    let running = darkmux_sandbox::Query {
        having: darkmux_sandbox::Having::Name(sandbox.id.clone()),
        stopped_too: false,
        read: Vec::new(),
    };
    match backend.list(&running).output() {
        Ok(o) if !o.status.success() => Liveness::Unknown,
        Ok(o) if backend.parse_list(&running, &String::from_utf8_lossy(&o.stdout)).is_empty() => Liveness::NotPresent,
        Ok(_) => Liveness::Running,
        Err(_) => Liveness::Unknown,
    }
}

/// (#3567) A step of the watchdog's kill: the kill, or the remove it
/// escalates to.
#[derive(Clone, Copy)]
enum KillStep {
    Kill,
    Remove,
}

impl KillStep {
    /// How the step is named: `docker`'s own verb for a container, the
    /// backend's for a sandbox on the host.
    fn name(self, on_host: bool) -> &'static str {
        match (self, on_host) {
            (KillStep::Kill, _) => "kill",
            (KillStep::Remove, true) => "remove",
            (KillStep::Remove, false) => "rm -f",
        }
    }

    /// The error for a step that failed and said nothing.
    fn exited_silently(self, sandbox: &darkmux_sandbox::SandboxHandle, status: &std::process::ExitStatus) -> String {
        let on_host = sandbox.backend.on_host();
        if on_host {
            format!("the {} of {} exited without a message ({status})", self.name(on_host), on_host_named(sandbox))
        } else {
            format!("`docker {} {}` exited without a message ({status})", self.name(on_host), sandbox.id)
        }
    }

    /// The error for a step whose program could not be run.
    fn could_not_run(self, sandbox: &darkmux_sandbox::SandboxHandle, e: &std::io::Error) -> String {
        if sandbox.backend.on_host() {
            format!("could not run the {} of {}: {e}", self.name(true), on_host_named(sandbox))
        } else {
            format!("could not run `docker`: {e}")
        }
    }
}

/// (#3567) A sandbox on the host, as a message names it.
fn on_host_named(sandbox: &darkmux_sandbox::SandboxHandle) -> String {
    format!("the `{}` sandbox `{}`", darkmux_sandbox::setting_value(sandbox.backend), sandbox.id)
}

/// One attempt of [`kill_container_persistently`]: the kill, or past the
/// escalation the remove. `Ok(true)` when it proved the sandbox stopped,
/// `Ok(false)` when it exited 0 having proved nothing, `Err` with the error
/// the give-up message reports otherwise.
///
/// A successful `docker kill` is itself an observation: it only succeeds
/// against a RUNNING container. A successful `docker rm -f` is not: it exits
/// 0 for a container that never existed. What separates the two is stdout,
/// which carries the removed container's name and is empty in the
/// no-such-container case.
fn kill_attempt(
    backend: &dyn darkmux_sandbox::SandboxBackend,
    sandbox: &darkmux_sandbox::SandboxHandle,
    killing: bool,
) -> Result<bool, String> {
    let (verb, mut cmd) = if killing { (KillStep::Kill, backend.kill(sandbox)) } else { (KillStep::Remove, backend.remove(sandbox)) };
    match cmd.output() {
        Ok(o) if o.status.success() => Ok(killing || !String::from_utf8_lossy(&o.stdout).trim().is_empty()),
        Ok(o) => {
            let said = String::from_utf8_lossy(&o.stderr).trim().to_string();
            Err(if said.is_empty() { verb.exited_silently(sandbox, &o.status) } else { said })
        }
        Err(e) => Err(verb.could_not_run(sandbox, &e)),
    }
}

/// (#2232) Stop `container_name` and keep trying until it is confirmed
/// stopped or the attempts run out — the persistent replacement for the
/// watchdog's single fire-and-forget `docker kill`.
///
/// Why a failed kill is not simply retried with the same verb: `docker kill`
/// fails for two very different reasons that share an exit code — a daemon
/// problem (retry helps) and "container is not running / no such container"
/// (retrying is pointless and would end in a false alarm). The liveness probe
/// after each failure is what separates them, so a container that was seen
/// running and then exits in the watchdog's final race window settles as soon
/// as the probe says so instead of burning the whole budget and crying wolf.
///
/// Why the loop tracks whether it EVER OBSERVED the container (#2232, round
/// 2): every "the container is gone" signal docker offers is also emitted for
/// a container that has never been created, so none of them is proof on its
/// own. Measured on docker 29.1.3:
///
/// - `docker ps --quiet --filter name=^X$` → exit 0, empty stdout, whether X
///   exited, is still in `created`, or has never existed.
/// - `docker rm -f X` → **exit 0** for a container that never existed (empty
///   stdout; the name is echoed on stdout only when something was removed).
/// - `docker kill X` → exit 1 unless X is genuinely running, which is what
///   makes ITS success an observation.
///
/// Treating any of those as "confirmed stopped" retires the watchdog over a
/// container that may be seconds from starting — the case where `docker run`
/// is pulling a BYO `--image` inline while the inactivity deadline is already
/// armed. So `Confirmed` requires an observation; without one the loop keeps
/// watching for the whole budget and reports `Absent`.
///
/// `base_backoff` is a parameter rather than a read of the constant so tests
/// pin the retry BEHAVIOR without paying its production CADENCE; the one
/// production call site passes `CONTAINER_KILL_BASE_BACKOFF`. It is
/// deliberately not an operator knob — nothing about a transient dockerd
/// failure is engagement-specific.
fn kill_container_persistently(sandbox: &darkmux_sandbox::SandboxHandle, base_backoff: Duration) -> KillOutcome {
    let backend = darkmux_sandbox::for_handle(sandbox);
    let mut last_error = String::new();
    // Has anything in THIS loop proved the container actually exists?
    let mut observed = false;
    // Did any probe fail to answer? A `NotPresent` reading only means
    // "absent" when docker was reachable for every probe; one `Unknown` and
    // we know nothing, so the outcome must stay `Unconfirmed` (fail closed).
    let mut probe_inconclusive = false;
    for attempt in 1..=CONTAINER_KILL_MAX_ATTEMPTS {
        match kill_attempt(backend, sandbox, attempt <= CONTAINER_KILL_ESCALATE_AFTER) {
            Ok(true) => return KillOutcome::Confirmed { attempts: attempt },
            // Exit 0 that proved nothing. Not an error, so `last_error` is
            // left alone; fall through to the probe and keep watching.
            Ok(false) => {}
            Err(e) => last_error = e,
        }
        // The attempt settled nothing — and "already gone", "not created
        // yet" and "daemon trouble" all look identical from the exit code
        // alone. Ask.
        match probe_container_liveness(sandbox) {
            Liveness::Running => observed = true,
            // Only meaningful once we have seen the container ourselves:
            // then, and only then, does "not running" mean "stopped".
            Liveness::NotPresent if observed => {
                return KillOutcome::Confirmed { attempts: attempt };
            }
            Liveness::NotPresent => {}
            Liveness::Unknown => probe_inconclusive = true,
        }
        if attempt < CONTAINER_KILL_MAX_ATTEMPTS {
            thread::sleep(base_backoff * 2u32.pow(attempt - 1));
        }
    }
    let attempts = CONTAINER_KILL_MAX_ATTEMPTS;
    if !observed && !probe_inconclusive {
        // docker answered every probe and never once showed this container.
        // Honest state, and NOT the "it may still be running" alarm.
        return KillOutcome::Absent { attempts };
    }
    if last_error.is_empty() {
        // UNREACHABLE with `CONTAINER_KILL_ESCALATE_AFTER >= 1`, and kept
        // anyway so a future constant change cannot print an empty "Last
        // docker error:". Attempts 1..=ESCALATE_AFTER run `docker kill`,
        // which either succeeds (and returns `Confirmed` from inside the
        // loop) or sets `last_error`; so by the time the loop can fall out
        // here, `last_error` is always non-empty. Proven, round 3: replacing
        // this body with `unreachable!()` left the whole crate suite green.
        // Set `ESCALATE_AFTER` to 0 and it comes alive — every attempt would
        // be `rm -f`, which exits 0 with empty stdout for a container that
        // never existed, leaving no error text behind while a mute probe
        // keeps the outcome `Unconfirmed`. (#2232)
        last_error =
            "no attempt reported an error, and `docker ps` never answered conclusively"
                .to_string();
    }
    KillOutcome::Unconfirmed { attempts, last_error }
}

/// (#2232) The operator-visible stderr the harness prepends when the
/// inactivity watchdog fired.
///
/// Extracted from the inline `format!` it used to be so the honest/dishonest
/// branch is unit-testable. The old text asserted flatly that the container
/// "was killed by the watchdog" — a claim with no evidence behind it, and
/// false in precisely the case that matters. Only `KillDisposition::Confirmed`
/// may claim a kill happened; the other two say what actually happened
/// instead of telling the operator a comforting thing that is not true.
///
/// (#2480 review, finding 5) `source` is the same reason: the closing
/// sentence used to advise `DARKMUX_INACTIVITY_TIMEOUT_SECONDS=<N>`
/// unconditionally, which on a dispatch whose budget came from
/// `--timeout 45` pointed the operator at a knob that would NOT have
/// changed the number they just watched expire — `--timeout` outranks it.
/// The remedy has to name the mechanism that actually set the value.
fn inactivity_timeout_stderr(
    sandbox: &darkmux_sandbox::SandboxHandle,
    inactivity_secs: u64,
    source: InactivityBudgetSource,
    kill: KillDisposition,
    stderr: &str,
) -> String {
    let disposition = if sandbox.backend.on_host() { on_host_kill_disposition(sandbox, kill) } else { container_kill_disposition(&sandbox.id, kill) };
    inactivity_marker(inactivity_secs, source, &disposition, stderr)
}

/// (#3567) What the watchdog's kill of a sandbox on the host came to, named
/// as that sandbox: no container and no docker command.
fn on_host_kill_disposition(sandbox: &darkmux_sandbox::SandboxHandle, kill: KillDisposition) -> String {
    let named = on_host_named(sandbox);
    match kill {
        KillDisposition::Confirmed => format!("{named} was ended by the watchdog"),
        KillDisposition::Absent => format!(
            "the watchdog did not find {named} to end across {CONTAINER_KILL_MAX_ATTEMPTS} attempts — nothing was stopped"
        ),
        KillDisposition::Unconfirmed => format!(
            "the watchdog COULD NOT CONFIRM {named} stopped after {CONTAINER_KILL_MAX_ATTEMPTS} attempts — it may \
             still be running and holding its model load"
        ),
    }
}

/// What the watchdog's kill of the container `container_name` came to.
fn container_kill_disposition(container_name: &str, kill: KillDisposition) -> String {
    match kill {
        KillDisposition::Confirmed => {
            format!("container `{container_name}` was killed by the watchdog")
        }
        // (#2232, round 2) No kill happened and no alarm is warranted: docker
        // answered conclusively and never showed the container. Say exactly
        // that, and name the case that produces it.
        KillDisposition::Absent => format!(
            "the watchdog found NO container named `{container_name}` to kill across \
             {CONTAINER_KILL_MAX_ATTEMPTS} attempts — nothing was stopped, and the deadline may \
             have fired while `docker run` was still pulling the image"
        ),
        KillDisposition::Unconfirmed => format!(
            "the watchdog COULD NOT CONFIRM container `{container_name}` stopped after \
             {CONTAINER_KILL_MAX_ATTEMPTS} attempts (`docker kill`, then `docker rm -f`) — it \
             may still be running and holding its model load; check `docker ps`"
        ),
    }
}

/// The inactivity-timeout marker and its remedy, before the run's own
/// stderr, given what the kill came to.
fn inactivity_marker(inactivity_secs: u64, source: InactivityBudgetSource, disposition: &str, stderr: &str) -> String {
    // (#2480 review, finding 5) Name the knob that set THIS budget, and say
    // where it came from — an operator told to raise an env var they already
    // set to 1200 has been sent to the wrong place.
    let remedy = match source {
        InactivityBudgetSource::Cli => {
            "This dispatch's budget came from `--timeout`; pass a larger \
             `--timeout <N>` (it outranks DARKMUX_INACTIVITY_TIMEOUT_SECONDS \
             and config.runtime.inactivity_timeout_seconds for this one \
             dispatch)"
        }
        InactivityBudgetSource::Resolved(darkmux_types::config_access::Source::Env) => {
            "This dispatch's budget came from DARKMUX_INACTIVITY_TIMEOUT_SECONDS; \
             raise it, or pass `--timeout <N>` for one dispatch"
        }
        InactivityBudgetSource::Resolved(darkmux_types::config_access::Source::Config) => {
            "This dispatch's budget came from config.runtime.inactivity_timeout_seconds; \
             raise it with `darkmux config set`, or pass `--timeout <N>` for one dispatch"
        }
        InactivityBudgetSource::Resolved(darkmux_types::config_access::Source::BuiltIn) => {
            "Override the built-in default with DARKMUX_INACTIVITY_TIMEOUT_SECONDS=<N>, \
             `darkmux config set runtime.inactivity_timeout_seconds <N>`, or `--timeout <N>` \
             for one dispatch"
        }
    };
    format!(
        "{INACTIVITY_TIMEOUT_MARKER} — no proof-of-work signal in {inactivity_secs}s — \
         {disposition}. The inactivity timer resets on each successful tool call (read / bash / \
         edit / write) and on each compaction event. Genuine thinking-mode hangs and total \
         stalls trigger this; productive dispatches making any tool calls stay alive. \
         Pathological tool patterns are caught by their dedicated detectors (cycle / cascade / \
         cadence-drift) so the deadline can trust activity. \
         {remedy}. (#363, #457, #464, #2232, #2480)\n{stderr}"
    )
}

/// (#2232, round 3) The watchdog's entire give-up sequence, as one unit a test
/// can drive: run the persistent kill, PUBLISH what it established to the main
/// thread through `kill_disposition`, and RETURN the operator-facing warning
/// instead of printing it.
///
/// Extracted because the previous shape put three consecutive statements
/// inline in a `thread::spawn` closure, which no unit test can reach — and
/// those three statements are the whole decision. `KillOutcome::warning` and
/// `inactivity_timeout_stderr` were already unit-tested as pure functions,
/// which pinned the BRANCHES while leaving the code that CHOOSES between them
/// unpinned: two mutations here (storing a hardcoded `Confirmed`, dropping the
/// `eprintln!`) each re-opened the exact defect this issue exists to fix and
/// left the whole 1029-test crate suite green. Both die against the two tests
/// beside this function now.
///
/// Returning the warning rather than printing it is deliberate: it makes the
/// "did we warn, and about what" decision an asserted VALUE, so the test never
/// has to capture the process's stderr to see it. The one production caller
/// does the `eprintln!`.
fn watchdog_finalize_kill(
    sandbox: &darkmux_sandbox::SandboxHandle,
    base_backoff: Duration,
    kill_disposition: &AtomicU8,
) -> Option<String> {
    let outcome = kill_container_persistently(sandbox, base_backoff);
    kill_disposition.store(outcome.disposition().code(), Ordering::SeqCst);
    outcome.warning(sandbox)
}

/// Why `run_watchdog` stopped waiting, and therefore what it did next. The
/// thread returns it, so the cause of an exit is an asserted value rather
/// than something inferred from how long the thread took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogWake {
    /// `watchdog_done` was set: the main thread proved the wait is over.
    /// No kill ran.
    Done,
    /// `watchdog_abandoned` was set: the scope holding the guard exited
    /// without proving anything. The persistent kill ran; `timeout_fired`
    /// was left alone.
    Abandoned,
    /// The inactivity deadline passed first. `timeout_fired` was set and
    /// the persistent kill ran.
    DeadlineExpired,
}

/// (#2641 follow-up review, MUST FIX 2) The inactivity watchdog's poll loop,
/// extracted to a standalone function so `spawn_guarded_watchdog` can prove
/// it's wired to a real thread (same reason `run_tailer` is standalone
/// rather than inline in `spawn_guarded_tailer`'s closure).
///
/// Two flags gate the wait (`wait_for_watchdog_wake`), and they are NOT
/// interchangeable:
///
/// - `watchdog_done` — set only by `dispatch()`'s own explicit
///   `.store(true, …)` calls on a normal-return path, once the main thread
///   has PROVEN the wait is over (`wait_with_output()` returned, an error
///   arm ran, an interrupt was handled). Seeing it true means "there is
///   nothing left to kill, or something else already handled it" — the
///   watchdog returns WITHOUT running `watchdog_finalize_kill` at all.
/// - `watchdog_abandoned` — set by `spawn_guarded_watchdog`'s
///   `StopFlagGuard`, whose Drop fires on ANY exit from the scope that
///   holds it, panic included. Seeing it true proves nothing about the
///   container's state (a panicked main thread never got the chance to
///   prove anything) — it means "the thing that was supposed to prove it is
///   gone, stop waiting on the deadline and go find out now" via the SAME
///   persistent, retrying, probe-confirmed kill a genuine timeout runs.
///
/// This is why `watchdog_done` itself must NEVER be the flag a panic-only
/// guard sets (the #2234-follow-up shape this replaces did exactly that):
/// `watchdog_done = true` on an unproven panic path would make the loop
/// return at the top with NO kill at all — worse than the pre-#2234
/// baseline, which at least eventually timed out and killed. Guarding
/// `watchdog_abandoned` instead can only ever ADD urgency (skip the
/// deadline wait, kill sooner) and never SUPPRESS the one kill this thread
/// exists to guarantee.
fn run_watchdog(
    sandbox: darkmux_sandbox::SandboxHandle,
    inactivity_deadline: Arc<Mutex<Instant>>,
    watchdog_done: Arc<AtomicBool>,
    watchdog_abandoned: Arc<AtomicBool>,
    timeout_fired: Arc<AtomicBool>,
    kill_disposition: Arc<AtomicU8>,
    inactivity_secs: u64,
) -> WatchdogWake {
    loop {
        let wake = wait_for_watchdog_wake(&inactivity_deadline, &watchdog_done, &watchdog_abandoned);
        // Race window: a natural exit can land in the final 500ms sleep of
        // the wait. Re-check before firing to avoid stamping a spurious
        // timeout on a clean exit (QA finding 2026-05-25).
        if watchdog_done.load(Ordering::SeqCst) {
            return WatchdogWake::Done;
        }
        match wake {
            WatchdogWake::Done => return WatchdogWake::Done,
            // Only a genuine deadline expiry earns the "no proof-of-work
            // signal" framing that `inactivity_timeout_stderr` builds from
            // `timeout_fired`. Mark it BEFORE the kill so the post-wait
            // detection sees the flag.
            WatchdogWake::DeadlineExpired => timeout_fired.store(true, Ordering::SeqCst),
            // A different cause (the main thread panicked, not that the
            // dispatch stalled). No in-process reader ever inspects
            // `timeout_fired` on this path, but this function stays honest
            // about WHY it is killing regardless of who, if anyone, later
            // looks.
            WatchdogWake::Abandoned => {}
        }
        // (#2232) PERSISTENT, not fire-and-forget. This thread stays alive
        // until the container is confirmed stopped or the attempts are
        // exhausted; it used to fire one swallowed `docker kill` and return, so
        // a single transient docker failure retired the only thing that could
        // unblock the main thread's `wait_with_output()` — leaving a hung
        // dispatch hung forever.
        //
        // Deliberately does NOT bail out on `watchdog_done`: the main thread
        // sets that flag when its WAIT returns, which proves the docker CLI
        // process ended, not that the container did (#2233's whole finding).
        // Abandoning the kill there would re-open the orphan. The bound is the
        // attempt budget instead, which keeps `dispatch`'s
        // `watchdog_handle.join()` bounded WHENEVER THE DOCKER CLI RETURNS:
        // ~3.75s of backoff plus however long the subprocesses take, and only
        // on a dispatch that already timed out or was abandoned (a healthy one
        // returns from the wait above without ever reaching this line).
        //
        // It is NOT a hard ceiling, and the ~3.75s figure covers only the
        // sleeps. Every attempt is a blocking `Command::output()` and the
        // docker CLI has no client-side timeout of its own, so a daemon that
        // ACCEPTS a connection and never answers blocks this join for as long
        // as the CLI hangs (measured against such a socket: `docker ps` still
        // blocked at 41s, `docker kill` at 25s). Unchanged from before #2232 —
        // in that hang class attempt 1 blocks and the retries are never
        // reached, so the worst case is exactly the single fire-and-forget
        // kill's. Bounding it means spawn-poll-kill instead of `output()`;
        // `LmsHost`'s `DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS` handling (#1276)
        // already does exactly that and is the pattern to copy. (#2232)
        //
        // The kill + publish + warn sequence lives in `watchdog_finalize_kill`
        // rather than inline here, because a `thread::spawn` closure is
        // unreachable from a unit test and these were the three statements
        // that decided whether the operator is told the truth. (#2232, round
        // 3)
        if let Some(warning) =
            watchdog_finalize_kill(&sandbox, CONTAINER_KILL_BASE_BACKOFF, &kill_disposition)
        {
            eprintln!("{warning}");
        }
        if !rearm_after_absent_kill(
            wake,
            &kill_disposition,
            &watchdog_done,
            &timeout_fired,
            &inactivity_deadline,
            inactivity_secs,
        ) {
            return wake;
        }
    }
}

/// (#2252) The deadline fired and the kill found NO container: `docker run` is
/// still creating it (an inline `--image` pull can outlast the budget). Ending
/// the watchdog there would leave the container, once it starts, with nothing
/// able to stop it, so the deadline is re-armed for a full budget and the
/// watchdog keeps watching. Returns whether it did; `false` for every other
/// outcome (the container was killed, the kill is unconfirmed, the scope was
/// abandoned) and once the main thread has proved the wait is over, in which
/// case there is nothing left to watch.
///
/// `timeout_fired` is cleared on a re-arm: nothing has timed out yet, so the
/// dispatch must not report an inactivity kill that never happened. The
/// persistent kill itself is unchanged (see `run_watchdog`'s comment on why
/// it must not bail on `watchdog_done`); only the decision to keep going is
/// new.
fn rearm_after_absent_kill(
    wake: WatchdogWake,
    kill_disposition: &AtomicU8,
    watchdog_done: &AtomicBool,
    timeout_fired: &AtomicBool,
    inactivity_deadline: &Mutex<Instant>,
    inactivity_secs: u64,
) -> bool {
    let absent = kill_disposition.load(Ordering::SeqCst) == KillDisposition::Absent.code();
    if wake != WatchdogWake::DeadlineExpired || !absent || watchdog_done.load(Ordering::SeqCst) {
        return false;
    }
    timeout_fired.store(false, Ordering::SeqCst);
    *lock_deadline(inactivity_deadline) = inactivity_deadline_after(inactivity_secs, Duration::ZERO);
    true
}

/// `run_watchdog`'s wait: poll every 500ms until the main thread is done,
/// the guard reports the scope abandoned, or the inactivity deadline passes.
/// Each iteration reads the CURRENT deadline, which the tailer may have
/// just reset on a compaction event.
///
/// The deadline is read BEFORE the abandonment flag, so an iteration that
/// sees an expired deadline also sees any abandonment that happened before
/// the deadline was last written, and abandonment wins the tie. That makes
/// the returned cause exact rather than a race, which is what lets
/// `spawn_guarded_watchdog_wiring_survives_a_real_thread_spawn` assert the
/// cause instead of timing the thread.
fn wait_for_watchdog_wake(
    inactivity_deadline: &Mutex<Instant>,
    watchdog_done: &AtomicBool,
    watchdog_abandoned: &AtomicBool,
) -> WatchdogWake {
    loop {
        if watchdog_done.load(Ordering::SeqCst) {
            return WatchdogWake::Done;
        }
        let expired = Instant::now() >= *lock_deadline(inactivity_deadline);
        if watchdog_abandoned.load(Ordering::SeqCst) {
            return WatchdogWake::Abandoned;
        }
        if expired {
            return WatchdogWake::DeadlineExpired;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// (#2641 follow-up review, MUST FIX 1) Construct the watchdog's panic-safe
/// `StopFlagGuard` AND spawn the real `run_watchdog` thread together, as ONE
/// function — see `spawn_guarded_tailer`'s own doc for why this shape
/// matters: a test that calls THIS exact function (not a hand-rolled
/// `StopFlagGuard` stand-in) proves `dispatch()`'s own wiring, that the
/// guard returned here really wraps the SAME `watchdog_abandoned` flag the
/// really-spawned thread reads. `dispatch()` calls this one function to get
/// both; there is no second, guard-less way in this file to obtain a
/// watchdog thread. See
/// `spawn_guarded_watchdog_wiring_survives_a_real_thread_spawn` in the test
/// module for the red-prove: it calls this function with an inactivity
/// deadline far in the future, panics immediately after, and asserts the
/// real spawned thread woke because of the abandonment (not the deadline)
/// and ran the persistent kill — the specific regression MUST FIX 2 found
/// and this shape closes.
#[allow(clippy::too_many_arguments)]
fn spawn_guarded_watchdog(
    watchdog_abandoned: &Arc<AtomicBool>,
    sandbox: darkmux_sandbox::SandboxHandle,
    inactivity_deadline: Arc<Mutex<Instant>>,
    watchdog_done: Arc<AtomicBool>,
    timeout_fired: Arc<AtomicBool>,
    kill_disposition: Arc<AtomicU8>,
    inactivity_secs: u64,
) -> (StopFlagGuard, thread::JoinHandle<WatchdogWake>) {
    // Armed the moment this function is called — see `StopFlagGuard`'s own
    // doc. The caller holds the returned guard to the natural end of its
    // own scope (never dropped early), so it backstops every panic between
    // this point and the caller's return.
    let guard = StopFlagGuard(Arc::clone(watchdog_abandoned));
    let abandoned = Arc::clone(watchdog_abandoned);
    // (#2643) Named via `spawn_detached_named` — see its doc comment — so an
    // env read inside `run_watchdog` attributes back to the spawning
    // thread's name instead of logging `<unnamed>`.
    let handle = crate::concurrent_dispatch::spawn_detached_named(move || {
        run_watchdog(
            sandbox,
            inactivity_deadline,
            watchdog_done,
            abandoned,
            timeout_fired,
            kill_disposition,
            inactivity_secs,
        )
    });
    (guard, handle)
}

/// (#2233) RAII backstop for the container itself, over the window between a
/// successful `cmd.spawn()` and the point `wait_with_output()` takes
/// responsibility for it. Same shape `DispatchBookendGuard` uses for the
/// flow records, applied to the process the dispatch just started.
///
/// The gap it closes: the remote-auth stdin block runs IMMEDIATELY after
/// spawn (before the tailer, the watchdog, and the sampler exist) and carries
/// two `?` early returns — a missing stdin handle, and a failed/partial
/// `write_remote_auth_header_stdin`. Both used to return an error to the
/// caller while the container it had just started was still ALIVE, with
/// nothing scheduled to stop it: `PidRegistration`'s Drop deregisters only
/// (its own doc, and `dispatch`'s spawn-site comment, both say a `Child` is
/// not killed on drop), and the inactivity watchdog — the thing that would
/// eventually `docker kill` it — has not been spawned yet at that point. The
/// container went on running (blocked on the stdin it never got, or looping
/// without auth after the dropped pipe delivered EOF) and held its LMStudio
/// model load the whole time, which the NEXT dispatch's residency planning
/// assumes is free. Every `?` BEFORE the spawn is clean — the bookend guard
/// is armed at `bookend.open` and no container exists yet.
///
/// `disarm()` at the hand-off is what keeps a HEALTHY dispatch from killing
/// its own container at scope exit; see the disarm call site's comment for
/// why that specific point is the hand-off.
///
/// Double-kill is a non-issue: the Drop routes through `kill_dispatch_sandbox`,
/// which is fire-and-forget (`let _ = …output()`), so killing a container the
/// watchdog already SIGKILLed — or one that exited on its own — is a docker
/// CLI error nobody reads, exactly as it already is for the watchdog and the
/// wait-error teardown racing each other today. No liveness/exit check is
/// added here on purpose: any such check would be a TOCTOU read on state the
/// container can change between the check and the kill.
///
/// Panic paths come free with the shape (Drop runs on unwind), same as the
/// bookend guard's — no extra machinery for it.
struct ContainerKillGuard {
    /// (#3112) The sandbox as spawned: see [`kill_dispatch_sandbox`].
    sandbox: darkmux_sandbox::SandboxHandle,
    armed: bool,
}

impl ContainerKillGuard {
    /// Armed on construction — call this the moment the spawn succeeds, so
    /// there is no window the container exists unguarded.
    fn new(sandbox: darkmux_sandbox::SandboxHandle) -> Self {
        Self { sandbox, armed: true }
    }

    /// Hand the container off — call this ONLY once the container is known
    /// to have exited, which in practice means a `wait_with_output()` result
    /// whose `status.success()` is true.
    ///
    /// Deliberately NOT "call this when the wait returns": `wait_with_output`
    /// returning `Ok` proves the docker CLI process ended, not the container.
    /// A SIGKILL on the CLI pid closes the pipes and returns `Ok` with a
    /// signal-killed status while the container stays `Up` under dockerd
    /// (measured — see the NEW-1 comment at the wait site). Disarming on the
    /// bare `Ok` therefore forfeits exactly the orphan this guard exists to
    /// catch.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ContainerKillGuard {
    fn drop(&mut self) {
        if self.armed {
            kill_dispatch_sandbox(&self.sandbox);
        }
    }
}

/// (#2614 review, "Also fix" — wrong problem surfaced) A `--resume-from`
/// aimed at a role that resolves to the bare hosted single-shot path (a
/// remote profile + a tool-less role, per `container_path_required`) can
/// NEVER be honored — that path has no container, no workspace, no
/// checkpoint to resume into (see `dispatch()`'s own copy of this refusal
/// a few lines down for the full "why not built" reasoning). Before this
/// existed, `StepKind::resume_precheck`'s scheduler-level gate validated
/// checkpoint CONTENT first and unconditionally — so an invalid/missing
/// checkpoint on exactly this role shape surfaced "RESUME CHECKPOINT NOT
/// FOUND", the operator would go fix the checkpoint, redispatch, and only
/// THEN hit this refusal. Two rounds of confusion for what is really one,
/// more fundamental blocker — the same misattribution class #2585 exists
/// to close, reached from the opposite direction (right problem surfaced
/// too LATE instead of the wrong problem surfaced too EARLY).
///
/// Called from `StepKind::resume_precheck` BEFORE
/// `validate_resume_checkpoint_content`, so this refusal wins regardless of
/// whether a checkpoint even exists under `resume_from`. `Ok(())` for every
/// other case: no `resume_from` set, a local dispatch, or a remote dispatch
/// that resolves to the agentic-remote CONTAINER path (a tool-granting
/// role) — all of which either have nothing to check here or go on to the
/// ordinary checkpoint gate. Role + profile resolution only (`load_roles`,
/// the profile registry) — no LMStudio call, no residency action, cheap
/// enough to run ahead of the wave the same way the checkpoint content
/// check itself is.
pub(crate) fn refuse_resume_on_bare_hosted_path(opts: &DispatchOpts) -> Result<()> {
    if opts.resume_from.is_none() {
        return Ok(());
    }
    let Some((role, _system_prompt, _pm)) = try_resolve_unmanaged_target(opts)? else {
        return Ok(()); // local — the ordinary container/checkpoint path applies
    };
    if container_path_required(&role, opts.force_container) {
        return Ok(()); // agentic-remote container — resume goes through the normal gate
    }
    bail!(resume_from_bare_hosted_refusal(&opts.role_id));
}

/// (#2614 review, Also-fix — duplication) Single source of truth for the
/// refusal text `refuse_resume_on_bare_hosted_path` above and `dispatch()`'s
/// own inline `dispatch_unmanaged` guard below both emit — before this, the
/// two sites carried a byte-identical ten-line message hand-copied twice,
/// which is exactly the drift risk this same commit's own rationale (for
/// deleting the CLI wrapper's duplicate resume-checkpoint hoist) argues
/// against. `dispatch()`'s own call site still duplicates the CALL to this
/// function (`bail!(resume_from_bare_hosted_refusal(&opts.role_id))`), not
/// the message text — `every_dispatch_unmanaged_call_site_is_guarded_
/// against_resume_from`'s textual scanner requires the guard's `if` block
/// to contain a diverging construct naming the anchor phrase, and
/// deliberately does not chase that anchor into an ordinary helper
/// function a block merely calls (see that test's own doc for why); its
/// escape valve for exactly this case — "extend this test to also scan
/// the helper" — is what `resume_from_guard_precedes` does for THIS named
/// function specifically, so both call sites can share one string without
/// silently defeating that scan.
pub(crate) fn resume_from_bare_hosted_refusal(role_id: &str) -> String {
    format!(
        "darkmux dispatch: --resume-from is not supported on the \
         unmanaged-endpoint single-shot dispatch path (role `{role_id}` grants no \
         tools, so this dispatch resolved to a bare hosted \
         chat-completions call: no Docker, no container, no \
         checkpoint). darkmux never silently starts a dispatch \
         fresh under a name that looked like a resume: resume \
         needs the container path, which a tool-granting role \
         (e.g. a coder or reviewer role with a non-empty \
         tool_palette) resolves to: or drop --resume-from to \
         start this role fresh on purpose."
    )
}

/// (#2902 step 5, #3035) The `endpoints` id a container dispatch's per-turn
/// usage records carry: the brain's endpoint, when it was named by id (hosted
/// or managed alike); `None` when the profile model names none. What an
/// endpoint's window budget sums those turns by.
fn tailer_endpoint_id(target: Option<&crate::target::Target>) -> Option<String> {
    target.and_then(|t| t.endpoint.named_id().map(str::to_string))
}

/// The runtime's built-in per-call completion cap (`loop_runner::
/// MAX_TOKENS_PER_CALL`), what a container turn that reports no usage is
/// charged when `runtime.max_tokens_per_call` is unset.
const RUNTIME_MAX_TOKENS_PER_CALL: u32 = 10_000;

/// (#3035) The bucket for one container dispatch's token cap
/// (`limits.tokens_per_dispatch` on its brain's endpoint), when the target
/// has one that counts. The tailer settles each model call into it.
fn dispatch_cap_for(
    target: Option<&crate::target::Target>,
) -> Result<Option<Mutex<crate::dispatch_budget::DispatchBudget>>> {
    let Some(t) = target else { return Ok(None) };
    let bucket = crate::dispatch_budget::DispatchBudget::for_endpoint(&t.endpoint).map_err(|e| anyhow!(e))?;
    Ok(bucket.counts().then(|| Mutex::new(bucket)))
}

/// `e` with [`residency_lost_detail`]'s explanation attached when its
/// message says darkmux's own namespaced instance went away (#2240).
fn with_residency_lost_context(model_id: &str, e: anyhow::Error) -> anyhow::Error {
    match residency_lost_detail(model_id, &format!("{e:#}")) {
        Some(msg) => e.context(msg),
        None => e,
    }
}

/// (#3035) A managed endpoint's limits ahead of the container-free local
/// single-shot: its window gate (behind a heartbeat for the hosted path's
/// reason: a call the gate holds is live work, and only an endpoint that HAS
/// a window budget can hold one), then this dispatch's token cap bucket.
fn admit_local_single_shot(
    opts: &DispatchOpts,
    target: Option<&crate::target::Target>,
    model_id: &str,
    caller: &crate::budget::BudgetCaller<'_>,
) -> Result<Option<Mutex<crate::dispatch_budget::DispatchBudget>>> {
    let Some(t) = target else { return Ok(None) };
    let ep = &t.endpoint;
    let _gate_beat = matches!(crate::budget::EndpointBudget::of(ep), Ok(Some(_))).then(|| {
        darkmux_flow::session_presence::spawn_session_emitter(
            &opts.session,
            Some(opts.role_id.clone()),
            Some(model_id.to_string()),
        )
    });
    crate::budget::admit_endpoint(ep, caller)?;
    dispatch_cap_for(target)
}

/// (#3035) Settle the local single-shot's reply into its dispatch cap, when
/// the managed endpoint sets one that counts.
fn settle_local_single_shot(
    bucket: Option<&Mutex<crate::dispatch_budget::DispatchBudget>>,
    charge: u64,
    role_id: &str,
    caller: &crate::budget::BudgetCaller<'_>,
) {
    if let Some(bucket) = bucket {
        crate::budget::settle_dispatch_live(bucket, charge, role_id, caller);
    }
}

/// (#2902 step 5, #3035) The in-run half of a container brain's window budget:
/// a pacer that pauses the runtime BETWEEN turns through the thermal governor's
/// pace file (reason `budget`), for a managed brain and a hosted one alike. At
/// the start, and on a single-shot call, the same budget is held by the
/// polling gate (`crate::budget::admit_endpoint`) instead. `None` when the
/// endpoint has no counting window.
fn pacer_for(
    target: Option<&crate::target::Target>,
    config_path: Option<&str>,
) -> Result<Option<crate::budget::BudgetPacer>> {
    let Some(t) = target else { return Ok(None) };
    Ok(crate::budget::EndpointBudget::of(&t.endpoint)
        .map_err(|e| anyhow!(e))?
        .map(|b| crate::budget::BudgetPacer::new(b, config_path.map(str::to_string))))
}

/// A classified route as its two halves: the hosted pieces
/// (role, system prompt, target) and the managed target.
type SplitRoute = (Option<HostedRoute>, Option<crate::target::Target>);

/// A hosted route's pieces: the role, its system prompt, the target, and
/// what the prompt was built from (#3363).
type HostedRoute = (crate::types::Role, String, crate::target::Target, crate::role_inputs::PromptProvenance);

/// [`DispatchRoute`] as its hosted and managed halves (at most one is set).
/// (#3448) Make `target`'s model resident when it runs on a server darkmux
/// starts, recording each `dispatch.model.*` (and `dispatch.queue.*`) step
/// through `record`; `None` for any other target. (#3504) A busy model
/// waits as `wait` says. (#3574) Nothing is made resident for a model
/// rec's own server serves, and a refusal `own` decided is returned, both
/// as `own` (decided before `dispatch.start`) says.
fn engine_resident(
    target: &crate::target::Target,
    own: &crate::engine_dispatch::OwnRoute,
    wait: &crate::engine_dispatch::BusyWait<'_>,
    mut record: impl FnMut(darkmux_flow::Payload),
) -> Result<Option<crate::engine_dispatch::EngineReady>, crate::engine_dispatch::NotResident> {
    if !crate::engine_dispatch::is_engine_server(target) {
        return Ok(None);
    }
    crate::engine_dispatch::prepare(target, own, wait, &mut |n, p| record(model_record(n, p)))
}

/// (#3448) The `dispatch.error` payload of a container dispatch whose model
/// could not be made resident, carrying the refusal's code (none for a
/// queued wait its run's stop ended).
fn refusal_terminal(
    refusal: &crate::engine_dispatch::NotResident,
    wall_ms: u64,
    endpoint: Option<&str>,
    resume_from: Option<&std::path::Path>,
) -> darkmux_flow::Payload {
    let (mut payload, _) = ended_mid_run_terminal(refusal.message(), wall_ms, &TrajectorySummary::default(), endpoint, resume_from, None);
    if let darkmux_flow::Payload::DispatchError(p) = &mut payload {
        p.code = refusal.code().map(str::to_string);
    }
    payload
}

/// The `dispatch.error` of a container that never started because darkmux
/// refused a load it needs (its compactor's, for memory), carrying the
/// refusal's code; `None` for any other launch failure, which the bookend
/// guard closes.
fn refused_launch_terminal(err: &anyhow::Error, wall_ms: u64, endpoint: Option<&str>, resume_from: Option<&std::path::Path>) -> Option<darkmux_flow::Payload> {
    let code = crate::engine_dispatch::refusal_code(err)?;
    let (mut payload, _) = ended_mid_run_terminal(&format!("{err:#}"), wall_ms, &TrajectorySummary::default(), endpoint, resume_from, None);
    if let darkmux_flow::Payload::DispatchError(p) = &mut payload {
        p.code = Some(code.to_string());
    }
    Some(payload)
}

/// Close `bookend` with `refused`, the terminal of a refused launch; the
/// guard closes any other.
fn close_if_refused(bookend: &mut DispatchBookendGuard<'_>, refused: Option<darkmux_flow::FlowRecord>) {
    if let Some(record) = refused {
        bookend.close(record);
    }
}

/// (#3448) The flow payload of one `engine_dispatch` note.
fn model_record(note: crate::engine_dispatch::Note, p: darkmux_flow::payload::DispatchModelPayload) -> darkmux_flow::Payload {
    use crate::engine_dispatch::Note;
    match note {
        Note::Start => darkmux_flow::Payload::DispatchModelStart(p),
        Note::Loading => darkmux_flow::Payload::DispatchModelLoading(p),
        Note::Ready => darkmux_flow::Payload::DispatchModelReady(p),
        Note::Queued => darkmux_flow::Payload::DispatchQueueWait(p),
        Note::Resumed => darkmux_flow::Payload::DispatchQueueResume(p),
    }
}

fn split_route(route: Option<DispatchRoute>) -> SplitRoute {
    // (#316) Every dispatch is split here once, so a model on an engine that
    // loads on request is announced once.
    if let Some(DispatchRoute::Unmanaged { target, .. }) = &route {
        if let Some(notice) = engine_switch_notice(&target.model) {
            eprintln!("{notice}");
        }
    }
    match route {
        Some(DispatchRoute::Unmanaged { role, system_prompt, provenance, target }) => {
            (Some((*role, system_prompt, *target, *provenance)), None)
        }
        Some(DispatchRoute::Managed(target)) => (None, Some(*target)),
        None => (None, None),
    }
}

/// (#2902 step 5, #3035) A container brain calls its endpoint from inside
/// the container, turn after turn, whether that endpoint is hosted or a
/// managed local one: either carries limits. Its window budget is checked
/// HERE, before the container (or its image) is touched: a `wait` holds the
/// start, reported, and a stopped run (Ctrl-C, `mission abort`) returns
/// before anything was sent. Between turns the host sampler's budget pacer
/// takes over, pausing the runtime through the pace file the way the thermal
/// governor does.
fn admit_container_start(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    target: Option<&crate::target::Target>,
) -> Result<()> {
    let Some(t) = target else { return Ok(()) };
    // (#2902 step 5 review) A held start is live work: a heartbeat while
    // the gate may wait (no bookend: contract 2 keeps those around model
    // work). Only for an endpoint that HAS a budget, the one case the
    // gate can hold (a heartbeat costs a spawn and a Redis round trip,
    // ~250 ms, on every hosted start). Dropped when the gate returns;
    // the container path's own emitter takes over from there.
    let _gate_beat = matches!(crate::budget::EndpointBudget::of(&t.endpoint), Ok(Some(_))).then(|| {
        darkmux_flow::session_presence::spawn_session_emitter(
            &opts.session,
            Some(opts.role_id.clone()),
            Some(t.model.id.clone()),
        )
    });
    crate::budget::admit_endpoint(
        &t.endpoint,
        &crate::budget::BudgetCaller {
            role_id: Some(&opts.role_id),
            session: &opts.session,
            execution,
            model: Some(&t.model.id),
            phase_id: opts.phase_id.as_deref(),
            profiles_file: opts.config_path.as_deref(),
        },
    )
}

/// (#3682) Whether `opts`' workspace is mounted read-only: when asked
/// (`--workspace-read-only`, a step's `workspace_read_only`), or when its
/// role's palette grants neither `write` nor `edit` ([`palette_is_read_only`]).
/// A role that doesn't resolve here keeps what was asked; its dispatch
/// refuses it later, as before.
pub(crate) fn workspace_read_only_for(opts: &DispatchOpts) -> bool {
    opts.workspace_read_only
        || crate::role_inputs::resolve_role(opts)
            .ok()
            .flatten()
            .is_some_and(|r| palette_is_read_only(&r.role.tool_palette))
}

/// (#3682) A palette whose tools the model gets include neither `write` nor
/// `edit`. An empty palette is the runtime's whole catalog, so it is not.
pub(crate) fn palette_is_read_only(palette: &crate::types::ToolPalette) -> bool {
    compute_runtime_allowed_tools(palette).is_some_and(|tools| !tools.iter().any(|t| t == "write" || t == "edit"))
}

/// A container dispatch end to end: the refusals and the route first, then
/// everything the container needs before its `dispatch.start`, then the run
/// itself ([`run_container`]), which owns the bookends.
pub fn dispatch(mut opts: DispatchOpts) -> Result<DispatchResult> {
    // A stopped run starts nothing: no container, no model call, and no
    // record (an execution that never started opens no `dispatch.start`, as
    // a `dispatch.map` item the stop kept from starting opens none). Every
    // host-side caller comes through here, so a crawl unit's next draw, a lab
    // repeat or a mission step that reaches it after the stop is refused
    // before anything is spawned.
    if darkmux_types::interrupt::is_set() {
        bail!("{}: the dispatch of role `{}` did not start", darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL, opts.role_id);
    }
    // (#2947) Bad enum config refuses FIRST: before the daemon nudge, the
    // ack gate, any session id or flow record. Every host-side dispatch
    // (radio, acp, mission steps, crawl units, lab providers, the fleet
    // runner) comes through here or `dispatch_local_single_shot`, so this
    // is the one place that covers them all. Deliberately NOT gated on
    // `opts.skip_preflight`: that flag skips the Docker/daemon probe, and a
    // bad config value is not a probe result that could be stale.
    crate::user_files::preflight_with(darkmux_types::config_enum::Scope::Dispatch, opts.config_path.as_deref())?;
    // (#3682) A role that may neither write nor edit runs with its workspace
    // mounted read-only, so `exec` can't write there either. Decided here,
    // before anything reads the flag (the resume gate, the mount, the
    // execution record), for every host-side dispatch.
    opts.workspace_read_only = workspace_read_only_for(&opts);
    // 0. Pre-flight: nudge the operator if the daemon isn't up. The
    //    dispatch will still write flow records to disk, but they
    //    won't be observable in the viewer until the daemon comes up.
    //    Non-blocking; the dispatch proceeds either way (#104 S3).
    darkmux_flow::daemon_probe::nudge_if_daemon_unreachable("dispatch");

    // (#2162) A pure `SystemTime::now()` read with no dependency on anything
    // computed after it. Needed by the resume-checkpoint hoist below (to name
    // the intended no-`--workdir` workspace path) and (#2902 step 5) by the
    // agentic-remote budget gate just below, which names the session id.
    let unix_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    // One execution, whichever way this dispatch runs (hosted single-shot or
    // container): every record of it below names this id.
    let execution = execution_for(opts.resume_from.as_deref());
    let brain = match route_hosted_or_container(&opts, &execution)? {
        ControlFlow::Break(hosted) => return Ok(hosted),
        ControlFlow::Continue(brain) => brain,
    };
    let run = prepare_container_run(&opts, &execution, unix_micros, brain)?;
    run_container(&opts, &execution, run)
}

/// The brain a container dispatch runs with: a hosted endpoint's model
/// staffing the container (agentic-remote, #1187), or a managed target
/// (#3035), or neither (a local LMStudio model resolved later).
struct ContainerBrain {
    /// (#1187) The resolved remote model, carried past the route.
    agentic_pm: Option<crate::target::Target>,
    managed_pm: Option<crate::target::Target>,
}

impl ContainerBrain {
    /// (#3035) The endpoint whose limits this container run is held to:
    /// its window gate, its per-dispatch cap and its `endpoint_id` stamp.
    fn limits_pm(&self) -> Option<&crate::target::Target> {
        self.agentic_pm.as_ref().or(self.managed_pm.as_ref())
    }
}

/// (#1177 / #1187) A resolved model naming a remote OpenAI-compatible
/// endpoint forks two ways, decided by whether the ROLE grants any tools:
///
///   - Tool-less role (e.g. `pr-reviewer`, empty `tool_palette.allow`) →
///     the light single-shot `dispatch_unmanaged` path: one chat-completions
///     call, no Docker, no container. Structurally can't use tools
///     anyway, so the heavier container path would add cost for nothing.
///   - Tool-granting role (e.g. `code-reviewer`) → falls through to the
///     SAME container path local dispatches use, just with the remote
///     endpoint's URL + auth threaded into the container as its "brain"
///     instead of local LMStudio (#1187 — agentic-remote). `agentic_pm`
///     carries the resolved remote model forward past this point.
///
/// `Break` carries the finished hosted single-shot result; `Continue` the
/// container path's brain.
fn route_hosted_or_container(
    opts: &DispatchOpts,
    execution: &ExecutionId,
) -> Result<ControlFlow<DispatchResult, ContainerBrain>> {
    // (#3035) A managed target's endpoint carries limits like any other: its
    // window gate, its per-dispatch cap and its `endpoint_id` stamp.
    let (hosted, managed_pm) = split_route(route_dispatch(opts)?);
    let mut agentic_pm: Option<crate::target::Target> = None;
    if let Some((role, system_prompt, pm, provenance)) = hosted {
        // (#1199) `force_container` routes even a tool-less role through the
        // container/agentic path so benches get one consistent substrate
        // (trajectory + per-turn telemetry) regardless of where the brain is.
        if container_path_required(&role, opts.force_container) {
            agentic_pm = Some(pm);
        } else {
            // (#2561) `dispatch_unmanaged` never reads `resume_from` — it has
            // no checkpoint, no container, nothing to resume INTO. Before
            // #2561 this fell straight through to the HTTP call below,
            // silently starting a fresh single-shot dispatch (real token
            // spend, success exit) under a flag that looked like it would
            // resume. Refuse HERE, before `dispatch_unmanaged` is even
            // called — no HTTP request goes out, no `dispatch.start`
            // record is emitted, no tokens spend. This is the same
            // promise `validate_resume_checkpoint` states for the container
            // path ("darkmux never silently starts a dispatch fresh under
            // a name that looked like a resume"); this is what makes it
            // true here too. Supporting resume on this path is a design
            // question, not a bug fix — the checkpoint records a
            // CONTAINER workspace, and this path has none — so it is
            // deliberately NOT built; the fix is refusal.
            if opts.resume_from.is_some() {
                // (#2614 review, Also-fix — duplication) The message text
                // itself lives in ONE place, `resume_from_bare_hosted_
                // refusal` (see its own doc). This call site still
                // duplicates the CALL, not the string — see that
                // function's doc and `resume_from_guard_precedes`'s own
                // "named helper" chase for why the conformance scan below
                // still covers this guard.
                bail!(resume_from_bare_hosted_refusal(&opts.role_id));
            }
            return dispatch_unmanaged(opts, execution, &system_prompt, &provenance, &pm, opts.lab_inputs.is_none())
                .map(ControlFlow::Break);
        }
    }
    Ok(ControlFlow::Continue(ContainerBrain { agentic_pm, managed_pm }))
}

/// Everything a container dispatch settles before its `dispatch.start`.
struct ContainerRun {
    // Field order is drop order: the workspace cleanup, then the execution
    // lock, as when both were `dispatch()`'s own locals.
    /// (#888) Reclaims an auto workspace on an early exit; disarmed once the
    /// terminal record is written.
    workspace_cleanup: AutoWorkspaceCleanup,
    /// Held, with this dispatch's own, until the run returns; see
    /// [`resume_preflight`].
    _execution_lock: ExecutionLock,
    brain: ContainerBrain,
    image: RuntimeImage,
    role: crate::types::Role,
    system_prompt: String,
    /// (#3363) What `system_prompt` was built from, for `dispatch.start`.
    provenance: crate::role_inputs::PromptProvenance,
    allowed_tools: Option<Vec<String>>,
    model: String,
    resolved_profile: String,
    /// (#1187 follow-up) The hosted brain's route label, raw.
    unmanaged_endpoint_raw_label: Option<String>,
    workspace: PathBuf,
    host_out: PathBuf,
    /// (#1187) The hosted brain's auth header, held only here until it is
    /// piped over the container's stdin.
    remote_auth: Option<(String, String)>,
    /// (#3574) What rec's own server means for this run, decided before
    /// its `dispatch.start` ([`container_brain_route`]).
    own_route: crate::engine_dispatch::OwnRoute,
    /// (#3507) Held for the whole run, on the LM Studio job model and then
    /// the compactor ([`crate::lms_room::hold_dispatch_models`]).
    lease: darkmux_types::residency_lease::LeaseGuard,
    /// The job model the lease holds: an LM Studio load darkmux made for
    /// this dispatch, `None` on any other route.
    leased_job: Option<String>,
    /// (#3561) The sandbox's managed Node, set once `dispatch.start` is
    /// written (a first use fetches it, recorded on the run's session);
    /// empty in a container.
    toolchain: darkmux_sandbox::toolchain::Toolchain,
    /// The dispatch's one read of `runtime.sandbox` ([`dispatch_sandbox`]),
    /// for every message after the launch (the listener watch's way back).
    sandbox: darkmux_sandbox::Selection,
    /// (#3236) The workspace as it was right before the sandbox started,
    /// read in `run_container`; what the terminal record and the envelope
    /// describe its changes against.
    workspace_baseline: Option<crate::workspace_changes::WorkspaceBaseline>,
}

/// The one read of `runtime.sandbox` for a container dispatch: the read
/// the caller already made and rendered the message for
/// (`DispatchOpts::sandbox`, a refusal included), else the setting now.
/// Everything after it (the resume check, the origin stamp, the prompt, the
/// runtime image and its Docker remedies, the model URLs, the launch) takes
/// this value, so they agree by construction. Within one process every read
/// returns the same value today (`config.json` is cached once per process,
/// and nothing in darkmux sets `DARKMUX_SANDBOX`), so this is not a race
/// fix: it keeps the agreement from resting on that cache. A setting that
/// names no backend this host can run refuses the dispatch here (contract 9).
fn dispatch_sandbox(opts: &DispatchOpts) -> Result<darkmux_sandbox::Selection> {
    match &opts.sandbox {
        Some(read) => read.clone().map_err(|why| anyhow!(why)),
        None => darkmux_sandbox::selection().map_err(|why| anyhow!(why)),
    }
}

/// The dispatch's sandbox ([`dispatch_sandbox`]), then, for a resume, the
/// image it runs on and its origin's lock, checked against that sandbox
/// ([`resume_preflight`]).
fn sandbox_and_resume(opts: &DispatchOpts) -> Result<(darkmux_sandbox::Selection, Option<String>, ExecutionLock)> {
    let sandbox = dispatch_sandbox(opts)?;
    let (image_arg, lock) = resume_preflight(opts.resume_from.as_deref(), opts.image.as_deref(), sandbox.kind)?;
    Ok((sandbox, image_arg, lock))
}

/// The container path up to its `dispatch.start`: the resume preflight and
/// the budget gate, the workdir's git check, the image, the role and its
/// prompt, the workdir and any resume checkpoint, (#3574) where the hosted
/// brain sends and its credential, the model, the workspace and the
/// out-dir. The first refusal wins, and none of them emits a bookend.
fn prepare_container_run(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    unix_micros: u128,
    brain: ContainerBrain,
) -> Result<ContainerRun> {
    // A resume runs on the image its origin recorded and is the only live
    // execution of that origin; see [`resume_preflight`]. Settled BEFORE the
    // budget gate: a resume that is going to be refused must not first sit in
    // a `wait` on the endpoint's window, behind the very run it collides with.
    // The lock is held, with this dispatch's own, until the run returns.
    let (sandbox, image_arg, mut execution_lock) = sandbox_and_resume(opts)?;
    let kind = sandbox.kind;
    admit_container_start(opts, execution, brain.limits_pm())?;
    let workdir_split_gitdirs = warn_split_gitdirs(opts, kind);
    warn_writable_git_dir(opts);
    let image = resolve_runtime_image(image_arg.as_deref(), opts.skip_preflight, sandbox)?;
    let (role, system_prompt, allowed_tools, provenance) = container_role(
        opts,
        brain.agentic_pm.as_ref().is_some_and(brain_leaves_this_machine),
        &workdir_split_gitdirs,
        kind,
    )?;
    let workspace_plan = plan_workspace(opts, unix_micros)?;
    // (#3574) Where the hosted brain sends, decided before anything names it.
    let (brain, own_route, remote_auth) = container_brain_route(opts, brain)?;
    let (model, resolved_profile, unmanaged_endpoint_raw_label, preflight_hold) =
        resolve_container_model(&role, opts, brain.agentic_pm.as_ref())?;
    let (lease, leased_job) = lease_lmstudio_job(opts, &brain, &model)?;
    // The run's own lease holds the job model now.
    drop(preflight_hold);
    record_split_gitdirs(opts, execution, &model, &workdir_split_gitdirs, kind);
    let (workspace, workspace_cleanup, host_out) = materialize_dirs(
        opts,
        unix_micros,
        workspace_plan,
        &mut execution_lock,
        (image_arg.as_deref(), kind),
        execution,
    )?;
    let system_prompt = run_system_prompt(system_prompt, &image, &workspace);

    Ok(ContainerRun {
        workspace_cleanup,
        _execution_lock: execution_lock,
        brain,
        image,
        role,
        system_prompt,
        provenance,
        allowed_tools,
        model,
        resolved_profile,
        unmanaged_endpoint_raw_label,
        workspace,
        host_out,
        remote_auth,
        own_route,
        lease,
        leased_job,
        toolchain: Default::default(),
        sandbox,
        workspace_baseline: None,
    })
}

/// (contract 6) The system prompt as a `kind` sandbox's runtime sends it:
/// `/workspace` named as that sandbox's model sees `workspace` (a container:
/// unchanged; a sandbox on the host: the current directory, #3654, never the
/// workspace's host path), by the runtime's path-boundary rule. The dispatch
/// records the hash of this text and passes it as `--system`, which the
/// runtime sends byte for byte, so `system_sha256` is the hash of the bytes
/// sent on every backend.
pub(crate) fn system_prompt_as_sent(prompt: String, kind: Option<darkmux_sandbox::BackendKind>, workspace: &Path) -> String {
    use crate::mission_config::workspace_paths::{model_root, named_as};
    named_as(&prompt, model_root(kind, workspace))
}

/// (contract 6) [`system_prompt_as_sent`] for the backend `image` was
/// resolved for, the one that runs the dispatch.
fn run_system_prompt(prompt: String, image: &RuntimeImage, workspace: &Path) -> String {
    system_prompt_as_sent(prompt, Some(image.kind), workspace)
}

/// The backend that launches a dispatch on `image`: the one it was resolved
/// for, never the setting read again (a model load can sit between them).
fn run_backend(image: &RuntimeImage) -> &'static dyn darkmux_sandbox::SandboxBackend {
    darkmux_sandbox::backend_of(image.kind)
}

/// The container brain after [`container_brain_route`]: the brain, the route
/// it was decided on, and the credential for the server it now names.
type RoutedBrain = (ContainerBrain, crate::engine_dispatch::OwnRoute, Option<(String, String)>);

/// (#3574) The container's hosted brain as the run sends to it, what rec's
/// own server means for it, and the auth header it sends: decided before the
/// run's records name the brain, so its route label, its `--chat-url` and
/// its credential all name the same server.
///
/// (#1187) Agentic-remote: resolve the auth header from Keychain (host-side,
/// same `remote_auth_header` the light single-shot path uses). Deliberately
/// held ONLY in this local variable, never written to any file or env var
/// — `bash` has no `/workspace`-escape check (unlike `read`/`write`/`edit`;
/// it's the deliberate general-purpose escape hatch), so a mounted
/// secret-bearing file is reachable by a model-issued `cat`, and an env var
/// is reachable even more trivially (`env`, visible to every process, no
/// permission gate at all). Instead, once the container spawns, the
/// secret is piped over its STDIN — a channel the container reads exactly
/// once at startup, before the agent loop (and any chance of a tool call)
/// exists, and which leaves no artifact on any filesystem afterward.
fn container_brain_route(
    opts: &DispatchOpts,
    brain: ContainerBrain,
) -> Result<RoutedBrain> {
    let own = brain.agentic_pm.as_ref().map_or_else(Default::default, |t| crate::engine_dispatch::decide_own(t, &opts.session));
    let agentic_pm = brain.agentic_pm.map(|t| own.routed(&t));
    let theirs = agentic_pm.as_ref().map(|t| remote_auth_header(&t.endpoint)).transpose()?.flatten();
    let remote_auth = own.auth(theirs);
    Ok((ContainerBrain { agentic_pm, ..brain }, own, remote_auth))
}

/// (#3507) The LM Studio route's job model, leased as soon as it is
/// resident, for the life of the run; on any other route the lease starts
/// empty (the compactor may join it).
fn lease_lmstudio_job(
    opts: &DispatchOpts,
    brain: &ContainerBrain,
    model: &str,
) -> Result<(darkmux_types::residency_lease::LeaseGuard, Option<String>)> {
    let lease = darkmux_types::residency_lease::LeaseGuard::acquire();
    let leased_job = (brain.agentic_pm.is_none() && opts.model_base_url_override.is_none()).then(|| model.to_string());
    crate::lms_room::hold_dispatch_models(&lease, leased_job.as_deref(), None)?;
    Ok((lease, leased_job))
}

/// (#2294) PREFLIGHT: does this workdir's git directory live outside
/// what gets bind-mounted? A `.git` that is a POINTER FILE (`gitdir:
/// <path>`) rather than the ordinary directory means yes — the real git
/// directory sits somewhere only the host can see, while
/// `volume_mounts` mounts `workspace` and `host_out` and nothing
/// else. Every git command the dispatch runs then fails with a
/// confusing `fatal: not a git repository: <host path>` deep inside the
/// sandbox, naming a path the operator never typed.
///
/// TWO producers of this shape live in this repo, not one:
///   - `src/coder_phase.rs` creates a git WORKTREE per phase and
///     dispatches the coder into it via the workdir.
///   - `crates/darkmux-lab/src/crawl/unit_step.rs` mounts the
///     materialized snapshot dir `tree/<snapshot>` (#3188; so the container's
///     `/workspace/<source>/…` paths resolve), and each `<snapshot>/<source>`
///     under it is a detached worktree of a bare mirror outside the
///     mount. Hence `find_split_gitdirs`'s one-level child scan — the
///     mount root itself has no `.git` at all, so a workdir-only check
///     is structurally blind to the crawl, which is the case that hurts
///     most: `templates/builtin/roles/crawler.md` INSTRUCTS the model to
///     run `git log` and `git show`. That scan returns EVERY sibling
///     checkout, not the first: `crawl::unit_step` passes the shared
///     `tree/` root for every unit regardless of which source the unit
///     works on, so naming one arbitrary sibling would describe a
///     directory this dispatch isn't touching.
///
/// Deliberately NOT refused: both producers above are ordinary darkmux
/// work, so hard-refusing would break the coder and crawl workflows
/// outright. Also deliberately NOT auto-mounted: making git "just work"
/// for a worktree needs the WHOLE main repository's `.git` mounted
/// (git's `commondir` indirection needs objects/refs/HEAD alongside the
/// worktree's own `worktrees/<name>` subdir), which exposes every
/// sibling worktree's refs/branches/index to the container — a real
/// widening of what the sandbox can see, for a capability the role has
/// a fallback for.
///
/// What happens instead, in three places, all fed by this one detection:
///   1. here — a loud host warning naming the shape and its remedy;
///   2. the system prompt ([`container_system_prompt`]) — the model is TOLD
///      git is unavailable, so it stops retrying (the operator-facing
///      warning alone leaves the model burning turns, and on the
///      coder-phase/crawl paths the operator has no available action anyway);
///   3. a `Level::Warn` flow record once the session id exists
///      ([`record_split_gitdirs`]), so the run record answers "why did this
///      run spend eight turns on git?" later. Record exhaustively, display
///      selectively.
fn warn_split_gitdirs(opts: &DispatchOpts, kind: darkmux_sandbox::BackendKind) -> Vec<darkmux_types::workdir::SplitGitdir> {
    let workdir_split_gitdirs = opts
        .workdir
        .as_deref()
        .map(darkmux_types::workdir::find_split_gitdirs)
        .unwrap_or_default();
    if let Some(workdir) = opts.workdir.as_deref() {
        if !workdir_split_gitdirs.is_empty() {
            // Once per process for an identical message — a crawl grows one
            // task per unit against the same tree root; see the sink's doc.
            emit_preflight_warning_once(&split_gitdir_warning(workdir, &workdir_split_gitdirs, kind));
        }
    }
    workdir_split_gitdirs
}

/// (#3457, #3461) PREFLIGHT: is the workdir a checkout whose `.git` is a
/// real directory? Then say how it was mounted. By default (#3461) it is
/// bound read-only over the writable work tree, so the run can edit files
/// but not the repository; the note names the opt-in for a role meant to
/// commit in place. With `--workdir-git-writable` it is read-write, and the
/// run can write that repository's config and hooks: darkmux's own later
/// git calls there go through `darkmux_types::host_git` (the settings that
/// run a command are switched off), but a clean or smudge filter the repo's
/// own config names still runs under any git that reads the work tree, and
/// git the operator runs by hand reads all of it, so the note says so. A
/// worktree workdir (the coder phase's shape) has a pointer file, not a
/// directory, and is not noted: its git dir is outside the mount, and
/// darkmux reads it only through the main repository.
fn warn_writable_git_dir(opts: &DispatchOpts) {
    let Some(workdir) = opts.workdir.as_deref() else { return };
    let mount = workdir_git_mount(Some(workdir), opts.workspace_read_only, opts.workdir_git_writable);
    if let Some(msg) = writable_git_dir_note(workdir, mount) {
        emit_preflight_warning_once(&msg);
    }
}

/// (#3461) How a `--workdir` checkout's own `.git` directory is mounted:
/// read-only by default, read-write only when the dispatch opted in
/// (`--workdir-git-writable`, a step's `workdir_git_writable`). `None` when
/// there is no such directory to decide about: no `--workdir`, no `.git`, a
/// worktree's or submodule's pointer file (its git dir is outside the mount;
/// the coder phase's shape), a `.git` that is a symlink, or a workspace
/// mounted read-only as a whole.
pub(crate) fn workdir_git_mount(
    workdir: Option<&Path>,
    workspace_read_only: bool,
    git_writable: bool,
) -> Option<WorkdirGitMount> {
    let git = workdir?.join(".git");
    let is_own_dir = std::fs::symlink_metadata(git).is_ok_and(|m| m.is_dir());
    if workspace_read_only || !is_own_dir {
        return None;
    }
    Some(if git_writable {
        WorkdirGitMount::ReadWrite
    } else {
        WorkdirGitMount::ReadOnly
    })
}

/// (#3461) The host `.git` directory to bind read-only over the workspace
/// mount, for a [`WorkdirGitMount::ReadOnly`] workdir.
pub(crate) fn read_only_git_dir(
    workspace: &Path,
    mount: Option<WorkdirGitMount>,
) -> Option<PathBuf> {
    (mount == Some(WorkdirGitMount::ReadOnly)).then(|| workspace.join(".git"))
}

/// (#3461) `dispatch.start`'s `workdir_git`: how the `--workdir`
/// checkout's own `.git` was mounted, the opt-in named by `read_write`.
pub(crate) fn stamp_workdir_git(payload: &mut DispatchStartPayload, opts: &DispatchOpts) {
    payload.workdir_git =
        workdir_git_mount(opts.workdir.as_deref(), opts.workspace_read_only, opts.workdir_git_writable);
}

/// (#3461) Record in this dispatch's host-only resume-origin record whether
/// its `.git` was writable, so a resume can refuse to escalate it.
pub(crate) fn record_origin_git_mount(host_out: &Path, git_writable: bool) -> Result<(), String> {
    set_origin_field(host_out, "workdir_git_writable", serde_json::Value::Bool(git_writable))
}

/// (#3461) A resume may not mount a writable `.git` when the run that wrote
/// the checkpoint had a read-only one. (review F3) It fails closed: an origin
/// with no record of the mount (one from before #3461, or whose record could
/// not be written) reads as read-only, so resuming it read-write needs a
/// fresh dispatch instead.
pub(crate) fn check_resume_git_mount(resume_from: &Path, git_writable: bool) -> Result<()> {
    let origin: Option<serde_json::Value> =
        read_resume_origin(resume_from).ok().and_then(|text| serde_json::from_str(&text).ok());
    let origin_writable = origin
        .as_ref()
        .and_then(|o| o.get("workdir_git_writable"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if git_writable && !origin_writable {
        bail_resume!(
            "darkmux dispatch: RESUME GIT MOUNT ESCALATION — the checkpoint at {} was written \
             with the workdir's `.git` mounted READ-ONLY, but this dispatch asks for \
             `--workdir-git-writable`; refusing to grant a resumed dispatch write access to the \
             repository the run that wrote the checkpoint never had",
            resume_from.display()
        );
    }
    Ok(())
}

/// The [`warn_writable_git_dir`] note, or `None` when there is nothing to
/// say (a read-only mount, or no `.git` directory at the workdir).
pub(crate) fn writable_git_dir_note(
    workdir: &Path,
    mount: Option<WorkdirGitMount>,
) -> Option<String> {
    match mount? {
        WorkdirGitMount::ReadOnly => Some(format!(
            "darkmux dispatch: note: workdir {} is a git checkout; its `.git` was mounted read-only, \
             so this run can change the work tree but not the repository: a git commit, stash, \
             checkout or restore inside it fails (so does `git checkout -- <file>` to undo an \
             edit). To let a role commit in place, dispatch with `--workdir-git-writable` (a \
             mission step: `workdir_git_writable`). {GIT_MOUNT_LIMITS}",
            workdir.display()
        )),
        WorkdirGitMount::ReadWrite => Some(format!(
            "darkmux dispatch: note: workdir {} is a git checkout; its `.git` was mounted read-write \
             (`--workdir-git-writable`), so this run can change the repository's config and hooks. \
             darkmux's own git calls there afterwards switch off the settings that run a command, \
             but a filter the repo's config names still runs, and git you run yourself reads all \
             of it: check `git config --local --list` and `.git/hooks` after the run, or dispatch \
             into a worktree or a copy instead. {GIT_MOUNT_LIMITS}",
            workdir.display()
        )),
    }
}

/// (#3461 review) What a read-only `.git` mount cannot cover, said in both
/// notes: a repository the run creates inside the work tree, and a workdir
/// whose repository's git dir is not its own `.git` directory.
const GIT_MOUNT_LIMITS: &str = "Not covered either way: a repository the run creates inside the \
     work tree (a nested or bare one, whose config can run a command when you use git in that \
     folder, while your top-level `git status` shows nothing), and a workdir that is a \
     subdirectory of a repository or a worktree (a `.git` pointer file or symlink), which gets no \
     read-only mount and whose pointer a run can rewrite. Inspect the work tree before running git \
     in it, or dispatch into darkmux's own worktrees.";

/// The image a container dispatch runs, checked before any role-load,
/// model-probe or workspace work.
struct RuntimeImage {
    /// (#703) `true` only when the operator named a NON-darkmux image, whose
    /// container gets darkmux's runtime binary injected.
    inject: bool,
    /// The darkmux runtime image that was checked: the one that runs, or the
    /// source of the injected binary.
    darkmux_image: crate::runtime_image::ResolvedImage,
    /// The human-readable ref, for records and messages.
    image: String,
    /// What `docker run` is given.
    run_image: String,
    /// (#3112 step 2) The runtime a Seatbelt or Landlock sandbox runs;
    /// `None` under Docker.
    host_runtime: Option<HostRuntime>,
    /// The backend this image was resolved for: the one that launches the
    /// dispatch ([`run_backend`]), whose workspace path the system prompt
    /// names ([`run_system_prompt`]) and whose network the model URLs it is
    /// handed are written for, read once.
    kind: darkmux_sandbox::BackendKind,
}

/// (#3112) The runtime an on-host sandbox runs: a host program, the
/// arguments it takes before the runtime's own (`run …`), and, for this
/// executable, which file it must still be when the command is built.
#[derive(Debug, Clone, PartialEq)]
struct HostRuntime {
    program: PathBuf,
    leading_args: Vec<String>,
    started_as: Option<FileIdentity>,
}

impl HostRuntime {
    /// Refuse unless `program` is still the file this process started from.
    /// Checked when the runtime is chosen (fails fast) and again where the
    /// command is built: between them come the role, a model load that can
    /// wait behind a preflight hold, the lease and the workspace copy.
    fn ensure_unreplaced(&self) -> Result<()> {
        let Some(started) = &self.started_as else { return Ok(()) };
        if file_identity(&self.program).ok().as_ref() != Some(started) {
            bail!(
                "darkmux was replaced since this process started: {} is no longer the file it started from \
                 (an upgrade, a reinstall or `brew cleanup`), so its runtime would not match this process. \
                 Restart this darkmux process and dispatch again",
                self.program.display()
            );
        }
        Ok(())
    }
}

/// (#3112) The subcommand of the darkmux binary that IS the agent runtime
/// (`src/multicall.rs` at the repo root hands it to the runtime's entry).
pub const RUNTIME_SUBCOMMAND: &str = "runtime";

/// (#3112 step 2) For development: a standalone `darkmux-runtime` (built with
/// `cargo build --release --manifest-path runtime/Cargo.toml`, at
/// `runtime/target/release/darkmux-runtime`) an on-host dispatch runs in
/// place of this executable's own runtime.
pub const SANDBOX_RUNTIME_ENV: &str = "DARKMUX_SANDBOX_RUNTIME";

/// (#3112 review) Which file a path names: replacing it (a rename over it,
/// a reinstall) or deleting it changes this, an edit-free relink of
/// something else does not.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok(FileIdentity { dev: meta.dev(), ino: meta.ino(), len: meta.len(), modified: meta.modified().ok() })
}

/// (#3112 review) This executable as the process started from it: its real
/// path then, and which file was there. An on-host dispatch runs that path,
/// and only while the same file is still there: a process that was running
/// when its install was replaced (a `mission launch` dispatching in-process)
/// must never run a NEWER build's runtime against its own arguments and
/// parsers, and the runtime's `--version` cannot tell them apart.
#[derive(Debug)]
pub struct ExecutableAtStart(std::result::Result<(PathBuf, FileIdentity), String>);

/// What `exe` (this process's `current_exe()`) named, resolved now.
fn executable_at_start(exe: std::io::Result<PathBuf>) -> ExecutableAtStart {
    let found = exe
        .map_err(|e| format!("finding this darkmux executable, whose `runtime` subcommand an on-host sandbox runs: {e}"))
        .and_then(|exe| {
            let real = exe.canonicalize().map_err(|e| format!("resolving this darkmux executable's path ({}): {e}", exe.display()))?;
            let identity = file_identity(&real).map_err(|e| format!("reading this darkmux executable ({}): {e}", real.display()))?;
            Ok((real, identity))
        });
    ExecutableAtStart(found)
}

static EXECUTABLE_AT_START: std::sync::OnceLock<ExecutableAtStart> = std::sync::OnceLock::new();

/// (#3112 review) Record this executable as the process starts from it. The
/// darkmux binary calls this first thing; a process that never did records it
/// at its first on-host dispatch instead.
pub fn note_executable_at_start() {
    EXECUTABLE_AT_START.get_or_init(|| executable_at_start(std::env::current_exe()));
}

/// (#3112) The runtime an on-host dispatch runs: the standalone build
/// `override_program` names ([`SANDBOX_RUNTIME_ENV`]), else this executable
/// as the process started from it, whose `runtime` subcommand is the runtime
/// itself, so nothing is built or downloaded. Each is named by its real path:
/// an install's link (Homebrew's `bin/darkmux` into its Cellar) or a relative
/// path is not a path the sandbox's profile allows it to run from.
fn host_runtime(override_program: Option<std::ffi::OsString>, at_start: &ExecutableAtStart) -> Result<HostRuntime> {
    if let Some(named) = override_program.filter(|v| !v.is_empty()).map(PathBuf::from) {
        let program = named.canonicalize().ok().filter(|p| is_executable_file(p)).ok_or_else(|| {
            anyhow!(
                "{SANDBOX_RUNTIME_ENV}={}: not an executable file. It names a standalone runtime for development; \
                 unset it to run this darkmux's own runtime",
                named.display()
            )
        })?;
        return Ok(HostRuntime { program, leading_args: Vec::new(), started_as: None });
    }
    let (path, started) = at_start.0.as_ref().map_err(|why| anyhow!("{why}"))?;
    let runtime = HostRuntime { program: path.clone(), leading_args: vec![RUNTIME_SUBCOMMAND.to_string()], started_as: Some(*started) };
    runtime.ensure_unreplaced()?;
    Ok(runtime)
}

/// A regular file someone may execute.
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// (#3112) The runtime program a dispatch's sandbox runs, and the arguments
/// it takes before the runtime's own: an on-host dispatch's host runtime; the
/// cached static binary injected into an operator's image; none for a
/// darkmux image, which has its runtime baked in.
fn runtime_program(image: &RuntimeImage) -> Result<(Option<PathBuf>, Vec<String>)> {
    match &image.host_runtime {
        Some(host) => {
            // (#3112 re-review) The last point before the command is built.
            host.ensure_unreplaced()?;
            Ok((Some(host.program.clone()), host.leading_args.clone()))
        }
        None if image.inject => Ok((Some(ensure_runtime_binary_cached(&image.darkmux_image.id)?), Vec::new())),
        None => Ok((None, Vec::new())),
    }
}

/// (#3561) The toolchain a dispatch in `kind` gets: in a sandbox on the
/// host, the verified runtimes (Node, the version the workspace declares;
/// #3831: each runtime the lab workload declares, at its version), over the backend's own
/// PATH, fetched on first use (its `toolchain.*` records on `session`, and
/// a line on stderr); in a container, none (the image's own).
pub(crate) fn dispatch_toolchain(
    kind: darkmux_sandbox::BackendKind,
    workspace: &Path,
    declared: &crate::managed_toolchain::Declarations,
    session: &darkmux_types::session_id::SessionId,
) -> Result<darkmux_sandbox::toolchain::Toolchain> {
    if !kind.on_host() {
        return Ok(darkmux_sandbox::toolchain::Toolchain::default());
    }
    let installed = crate::managed_toolchain::for_sandbox(&[workspace], declared, darkmux_flow::payload::ToolchainUse::Dispatch, Some(session), &mut |n| {
        if let Some(line) = crate::managed_toolchain::said(n) {
            eprintln!("darkmux dispatch: {line}");
        }
    })
    .map_err(|why| anyhow!("darkmux dispatch: {why}"))?;
    let base = darkmux_sandbox::backend_of(kind).default_path().unwrap_or_default();
    Ok(darkmux_sandbox::toolchain::with_managed(&crate::managed_toolchain::managed(&installed), base))
}

/// (#3112 review) The runtime a dispatch on `kind`, a sandbox on the host
/// (Seatbelt, Landlock), runs ([`host_runtime`]), or a refusal that names
/// the setting that chose it and the way back: `--image` (such a sandbox
/// runs this host's own programs and has no image), and any runtime this
/// process cannot run.
///
/// `way_back` is the selection's own way back to Docker
/// ([`darkmux_sandbox::Selection::way_back_to_docker`]), from the read the
/// caller made.
fn host_runtime_for(
    kind: darkmux_sandbox::BackendKind,
    image_arg: Option<&str>,
    override_program: Option<std::ffi::OsString>,
    at_start: &ExecutableAtStart,
    way_back: String,
) -> Result<HostRuntime> {
    if let Some(image) = image_arg {
        bail!("--image {image}: the `{}` sandbox runs this machine's own programs, not an image. {way_back}", darkmux_sandbox::setting_value(kind));
    }
    host_runtime(override_program, at_start).map_err(|e| anyhow!("{e:#}\n{way_back}"))
}

/// (#3112) The runtime a dispatch on `kind` (a sandbox on the host) would
/// run, as `darkmux doctor` checks it: the same choice and identity check a
/// dispatch makes ([`host_runtime`]), `Ok` naming the program, `Err` the
/// refusal.
///
/// `way_back` is the caller's way back to Docker, from its own read of the
/// setting ([`darkmux_sandbox::way_back_to_docker_given`]).
pub fn host_runtime_status(kind: darkmux_sandbox::BackendKind, way_back: String) -> std::result::Result<String, String> {
    let at_start = EXECUTABLE_AT_START.get_or_init(|| executable_at_start(std::env::current_exe()));
    host_runtime_for(kind, None, std::env::var_os(SANDBOX_RUNTIME_ENV), at_start, way_back)
        .map(|r| std::iter::once(r.program.display().to_string()).chain(r.leading_args).collect::<Vec<_>>().join(" "))
        .map_err(|e| format!("{e:#}"))
}

/// (#3112 step 2) What a dispatch on `kind`, a sandbox on the host, runs in
/// place of an image: the [`host_runtime`]. No image is checked or pulled,
/// and `--image` is refused: there is no image to name.
fn host_runtime_image(sandbox: darkmux_sandbox::Selection, image_arg: Option<&str>) -> Result<RuntimeImage> {
    let kind = sandbox.kind;
    let at_start = EXECUTABLE_AT_START.get_or_init(|| executable_at_start(std::env::current_exe()));
    let runtime = host_runtime_for(kind, image_arg, std::env::var_os(SANDBOX_RUNTIME_ENV), at_start, sandbox.way_back_to_docker())?;
    let sandbox = darkmux_sandbox::setting_value(kind);
    let shown = std::iter::once(runtime.program.display().to_string()).chain(runtime.leading_args.iter().cloned()).collect::<Vec<_>>().join(" ");
    darkmux_types::diag_eprintln!("darkmux dispatch: runtime=internal, sandbox={sandbox}, runtime: {shown}");
    Ok(RuntimeImage {
        inject: true,
        darkmux_image: crate::runtime_image::ResolvedImage { reference: shown.clone(), id: shown.clone() },
        image: format!("host:{shown}"),
        run_image: "host".to_string(),
        host_runtime: Some(runtime),
        kind,
    })
}

/// Resolve and check the runtime image, then say which one runs.
fn resolve_runtime_image(image_arg: Option<&str>, skip_preflight: bool, sandbox: darkmux_sandbox::Selection) -> Result<RuntimeImage> {
    let kind = sandbox.kind;
    if kind.on_host() {
        return host_runtime_image(sandbox, image_arg);
    }
    // (#703) `inject` is true only when the operator named a NON-darkmux image
    // (e.g. `rust:slim`) — then darkmux's static runtime binary is injected
    // into it (bind-mount + entrypoint override) so the coder runs in the
    // operator's environment and can compile/test in-sandbox. The default path
    // runs a darkmux image directly (binary baked in, no injection).
    let inject = image_arg.is_some_and(|img| !is_darkmux_runtime_image(img));

    // Pre-flight: Docker reachable + a darkmux runtime image present. That
    // image is needed either as the image we RUN (default path) or as the
    // SOURCE of the injected binary (--image path), so it's ensured either way
    // — pulling the version-pinned GHCR image on demand if no local image
    // exists (#759), so a `brew install` user with no source checkout can
    // dispatch. Bails loud + operator-actionable BEFORE the role-load /
    // model-probe / workspace-setup work.
    //
    // (#2923) A darkmux runtime image named with `--image` (e.g.
    // `darkmux-runtime:4.0-rc`) IS the image that runs, so it is the one
    // checked against this darkmux's version and refused on mismatch; the
    // default image is then never resolved or pulled. A non-darkmux `--image`
    // still resolves the default image, as the source of the injected binary.
    //
    // (#2923 review C1) `skip_preflight` skips only the daemon probe. The
    // image is resolved and version-checked either way: the gate is what
    // keeps a mismatched runtime from running, and a debug flag (or the
    // `skip_preflight` mission step key) must not open it.
    let explicit_darkmux_image = image_arg.filter(|_| !inject);
    let darkmux_image = if skip_preflight {
        ensure_darkmux_image_present(explicit_darkmux_image)?
    } else {
        check_docker_preflight(explicit_darkmux_image, sandbox.docker_remedy())?
    };

    // The image we actually run: the operator's `--image` if given (injected),
    // else the checked darkmux image. (#2923 review C6) A darkmux image runs
    // by the content id that was checked, not by its tag, so a tag re-pointed
    // between the check and `docker run` cannot swap in an unchecked image.
    // `image` stays the human-readable ref for records and messages.
    let image = image_arg
        .map(str::to_string)
        .unwrap_or_else(|| darkmux_image.reference.clone());
    let run_image = if inject {
        image.clone()
    } else {
        darkmux_image.id.clone()
    };
    darkmux_types::diag_eprintln!(
        "darkmux dispatch: runtime=internal, image: {image}{}",
        if inject {
            " (darkmux-runtime binary injected)".to_string()
        } else {
            format!(" ({})", short_image_id(&darkmux_image.id))
        }
    );
    Ok(RuntimeImage { inject, darkmux_image, image, run_image, host_runtime: None, kind })
}

/// Step 1, load the role manifest + .md prompt: the role, its assembled
/// system prompt, and the runtime tool catalog its palette allows.
fn container_role(
    opts: &DispatchOpts,
    leaves_this_machine: bool,
    workdir_split_gitdirs: &[darkmux_types::workdir::SplitGitdir],
    kind: darkmux_sandbox::BackendKind,
) -> Result<(crate::types::Role, String, Option<Vec<String>>, crate::role_inputs::PromptProvenance)> {
    let resolved =
        crate::role_inputs::resolve_role(opts)?.ok_or_else(|| anyhow!("role not found: {}", opts.role_id))?;
    let (system_prompt, provenance) =
        container_system_prompt(&resolved, opts, leaves_this_machine, (workdir_split_gitdirs, kind))?;
    let role = resolved.role;
    warn_unknown_role_vocab(&role, &opts.role_id);
    // Compute the runtime tool catalog from the role's tool_palette
    // (allow minus deny). When the palette is empty, returns None and
    // the runtime falls back to its full catalog (back-compat). When
    // restrictive, denied tools never reach the model — they're not in
    // the chat-completions `tools[]` field, so the model structurally
    // cannot call them. This is the runtime-side gate that prevents
    // a model from ignoring its .md doctrine and calling a denied tool
    // (the gap that let D call `edit` despite code-reviewer denying it).
    let allowed_tools = compute_runtime_allowed_tools(&role.tool_palette);
    Ok((role, system_prompt, allowed_tools, provenance))
}

/// The container's system prompt, assembled in its fixed order: the role
/// prompt, the autonomous-dispatch preamble, operator identity, then the
/// workspace notes. (#3363) A lab dispatch gets neither addition.
fn container_system_prompt(
    resolved: &crate::role_inputs::ResolvedRole,
    opts: &DispatchOpts,
    leaves_this_machine: bool,
    split_gitdirs: (&[darkmux_types::workdir::SplitGitdir], darkmux_sandbox::BackendKind),
) -> Result<(String, crate::role_inputs::PromptProvenance)> {
    // (#1550 cluster item 3) See the hosted-dispatch call site's comment —
    // `load_role_prompt_for` honors an explicit `role.prompt_path` first.
    // (#425) The autonomous-dispatch preamble is prepended for specialist
    // roles. Utility roles (bounded-I/O transformers like mission-
    // compiler) skip it — they don't run agent loops and structurally
    // can't enter the asking-mode failure shape the preamble guards
    // against. Default (role_family unset) = specialist (preventive
    // safety: better to prepend an unneeded preamble than to miss
    // prepending a needed one).
    let (system_prompt, mut provenance) = resolved.role_and_preamble(" — internal runtime requires one")?;
    // (#147) Operator-identity augmentation (~/.darkmux/identity.md), no-op
    // when the file is absent. Data-boundary rule: operator identity never
    // leaves the machine — local dispatches only (data-boundary decision,
    // #1405 review). `leaves_this_machine` is [`brain_leaves_this_machine`]
    // for this container's brain (#316): LM Studio and the default engine on
    // loopback get the identity, any other endpoint does not. The single-shot
    // unmanaged path applies the same predicate in `route_dispatch`.
    let system_prompt = resolved.with_identity(
        system_prompt,
        identity_augmentation_allowed(leaves_this_machine),
        &mut provenance,
    );
    // (#2294) Consumer 2 of the preflight detection ([`warn_split_gitdirs`]):
    // tell the MODEL that git is dead in this workspace. Without it the model
    // retries git indefinitely — see `no_git_system_prompt_note`'s own doc
    // for why no existing detector brakes that, and why warning the operator
    // alone isn't a remedy on the paths that produce this shape.
    let system_prompt = resolved.with_workspace_notes(
        system_prompt,
        opts.workdir.as_deref(),
        split_gitdirs,
        &mut provenance,
    );
    // (#2294) A no-op in production; in tests this is the seam
    // `dispatch_appends_the_no_git_note_at_the_call_site` reads, so deleting
    // the `with_workspace_notes` line above reds a test instead of building
    // clean. Placed after the LAST thing that composes the prompt so it
    // pins what actually reaches the runtime.
    capture_assembled_system_prompt(&system_prompt);
    Ok((system_prompt, provenance))
}

/// #340 — surface unknown role-vocab tokens loudly. Unknown tokens
/// (typos like "exce" for "exec", future tokens not yet wired)
/// get silently dropped by `role_to_runtime`; without this warning
/// the operator sees `tool_palette filtered to []` and has no
/// signal about WHY their role got zero tools.
fn warn_unknown_role_vocab(role: &crate::types::Role, role_id: &str) {
    let unknown_tokens = unknown_role_vocab_tokens(&role.tool_palette);
    if !unknown_tokens.is_empty() {
        eprintln!(
            "darkmux dispatch: role `{}` declares unknown tool-vocab tokens: [{}] \
             — these will be silently dropped from the runtime catalog (likely typos). \
             Known tokens: {}",
            role_id,
            unknown_tokens.join(", "),
            known_role_vocab_csv()
        );
    }
}

/// The workdir and resume checkpoint, validated before model selection.
struct WorkspacePlan {
    /// The operator's `--workdir`, canonicalized; reused verbatim when the
    /// workspace is resolved, so it is validated exactly once.
    validated_workdir: Option<PathBuf>,
    /// The workspace path the dispatch will mount, named without creating it.
    intended_workspace: PathBuf,
    /// A resume's already-read, already-validated checkpoint.
    resume_checkpoint_contents: Option<String>,
}

/// (#510) Validate the operator-provided `--workdir` BEFORE the model-
/// selection step. Workdir validation is a cheap, deterministic,
/// network-free guard (symlink check + canonicalize + is_dir); model
/// selection needs LMStudio. Validating first means a bad workdir
/// (symlink escape, missing dir) fails fast with the right error
/// instead of surfacing a confusing "model selection failed" when no
/// model happens to be loaded. The canonical path is reused at
/// workspace resolution (step 4) so we validate exactly once.
fn plan_workspace(opts: &DispatchOpts, unix_micros: u128) -> Result<WorkspacePlan> {
    let validated_workdir = match opts.workdir.as_deref() {
        Some(custom) => Some(darkmux_types::workdir::validate_workdir(custom)?),
        None => None,
    };

    // (#2162) `unix_micros` (the pure `SystemTime::now()` read the
    // resume-checkpoint hoist just below needs) is taken further up, before
    // the remote-target resolution: (#2902 step 5) the agentic-remote budget
    // gate names this dispatch's session id before any Docker work.

    // (#2162) `--resume-from` validation, hoisted ahead of model selection
    // and workspace/host_out materialization. #2162 found `stage_resume_
    // checkpoint` ran only after model selection (a full LMStudio residency
    // reconcile — evict + load) and after the workspace/host_out dirs were
    // created, so a resume that was always going to be refused paid for a
    // full residency shuffle first. `validate_resume_checkpoint` is the
    // validation HALF of that function (everything except the final copy,
    // which needs `host_out` to exist) — see its own doc. Refusing here
    // means: no model load, no eviction, no directory materialization, no
    // `dispatch.start` flow record. It does NOT mean "before anything at
    // all" — the `dispatch_unmanaged` early
    // return (#2561) and `check_docker_preflight` both ran above.
    //
    // `intended_workspace` mirrors, without creating it, whatever step 4
    // will actually resolve `workspace` to: the operator's own
    // `--workdir` (canonicalized above and reused verbatim by step 4, so
    // this is exact), or the deterministic no-`--workdir` auto-tempdir name
    // (role_id + this unix_micros).
    //
    // The auto-tempdir case carries a known, deliberate wart introduced BY
    // this hoist: on a same-role/same-microsecond collision, step 4's
    // `create_dir_exclusive_unique_0700` falls through to a SUFFIXED name,
    // so the dir mounted is not the one validated here. The pre-#2162 call
    // site was handed the post-suffix path and REFUSED on that mismatch;
    // this one is handed the pre-suffix name and ACCEPTS. Erring toward
    // accepting is the wrong direction for a consent gate, and the hoist
    // widens the derive-to-create window from microseconds to all of model
    // selection. Kept anyway because the branch is unreachable: a
    // no-`--workdir` resume always fails the workspace check regardless,
    // since the origin file records the PRIOR run's unix_micros. Full
    // reasoning in `auto_workspace_path`'s own doc.
    let intended_workspace: PathBuf = match validated_workdir.as_ref() {
        Some(validated) => validated.clone(),
        None => auto_workspace_path(&opts.role_id, unix_micros),
    };
    let resume_checkpoint_contents: Option<String> = match opts.resume_from.as_ref() {
        Some(resume_from) => Some(
            validate_resume_checkpoint(
                resume_from,
                &opts.role_id,
                &intended_workspace,
                opts.workspace_read_only,
            )
            .and_then(|contents| {
                check_resume_git_mount(resume_from, opts.workdir_git_writable).map(|()| contents)
            })
            .context("darkmux dispatch --resume-from")?,
        ),
        None => None,
    };
    Ok(WorkspacePlan { validated_workdir, intended_workspace, resume_checkpoint_contents })
}

/// Step 2, resolve the model: the wire id, the profile it came from, and
/// (for a hosted brain) the endpoint's raw route label.
///
///    (#450 / #590) `select_model(role, profile,
///    skill_lookup)` capability-scores the role's requested vector against
///    the profile's candidate models; with no offer vectors it falls back
///    to the profile's default model (ModelRole removed in #601).
///    The profile is the `--profile` override when set (#549), else the
///    registry's `default_profile`. If no profile is configured (or it
///    selects no model), the dispatch fails with an error naming the fix.
///
///    NOT the long-form probe-then-pin path documented in #408 —
///    that's phase 2+ scope when the recommendation registry
///    activates per-hardware tuple selection.
fn resolve_container_model(
    role: &crate::types::Role,
    opts: &DispatchOpts,
    agentic_pm: Option<&crate::target::Target>,
) -> Result<(String, String, Option<String>, PreflightHold)> {
    // (#1187) An agentic-remote dispatch already has its model resolved (via
    // `try_resolve_unmanaged_target`'s profile-based lookup, done up front so
    // the routing decision could be made before any container work) —
    // skip the local-probe/pin resolution entirely; there's no LMStudio
    // instance to probe when the brain is remote.
    let (model, resolved_profile, hold) = if let Some(t) = agentic_pm {
        // (#3448) The name the server answers to: the id as written on an
        // endpoint darkmux only sends to, `darkmux:<id>` on a server it starts.
        (t.wire_model(), t.profile_name.clone(), None)
    } else {
        let r = resolve_dispatch_internal(
            role,
            opts.profile_name.as_deref(),
            opts.config_path.as_deref(),
            opts.model_base_url_override.is_some(),
            opts.allow_utility_model,
        )
        .context("model selection failed")?;
        (r.wire_id, r.profile_name, r.hold)
    };
    // (#1187 follow-up) Raw label (no eprintln prefix) — this is also the value
    // that must land in `dispatch_start_payload`'s `endpoint` field, the
    // SAME field the light single-shot `dispatch_unmanaged` path already sets
    // (see its `label` var). Missing this was a real gap: the viewer's route
    // display (`sp.endpoint` in `ui/src/lenses/session/sessionRun.ts`; the
    // legacy `viewer.html`'s copy of this logic retired along with that
    // file, #1806) falls back to rendering "LMStudio · local · this
    // machine" whenever `endpoint` is absent — so an agentic-remote
    // dispatch that correctly ran on Azure would still show up in the
    // viewer as a local dispatch, an operator-sovereignty violation (the
    // operator has no way to tell where the model actually ran).
    let unmanaged_endpoint_raw_label = agentic_pm.and_then(crate::target::Target::route_label);
    darkmux_types::diag_eprintln!(
        "darkmux dispatch: model={model}{}",
        unmanaged_endpoint_raw_label
            .as_deref()
            .map(|l| format!(", brain: {l}"))
            .unwrap_or_default()
    );
    Ok((model, resolved_profile, unmanaged_endpoint_raw_label, hold))
}

/// (#2294) Consumer 3 of the preflight detection: a durable record.
/// Emitted here rather than at the detection site because this is the
/// first point a `session_id` exists to hang it on. Without it the
/// finding lives only in whatever terminal happened to be attached, and
/// "why did this run burn eight turns on git?" is unanswerable from the
/// run's own artifacts afterward. Record exhaustively, display
/// selectively — nothing renders this by default; it is there to be
/// asked for.
///
/// NOT deduplicated the way the console warning is: this record is
/// session-scoped, and a crawl unit's own session has to carry its own
/// answer. It is also NOT a liveness bookend, so on a very busy day
/// `darkmux_serve::read_flow_records_from_file`'s ring can crop it out
/// of what the daemon serves; the day file itself always has it.
fn record_split_gitdirs(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    model: &str,
    workdir_split_gitdirs: &[darkmux_types::workdir::SplitGitdir],
    kind: darkmux_sandbox::BackendKind,
) {
    // 3. The session is the caller's (`opts.session`): it names this
    // dispatch's run, so every record carries that run with no lookup.
    if let Some(workdir) = opts.workdir.as_deref() {
        if !workdir_split_gitdirs.is_empty() {
            let checkouts: Vec<GitCheckout> = workdir_split_gitdirs.iter().map(|found| git_checkout(workdir, found, kind)).collect();
            // Dotted, matching this crate's current record vocabulary.
            // The dispatch-liveness bookends are the only records in
            // `darkmux-crew` a consumer keys on by spelling; a new record
            // is not one of them.
            let _ = darkmux_flow::record(crate::dispatch::build_dispatch_record(
                darkmux_flow::Level::Warn,
                &opts.role_id,
                &opts.session,
                execution,
                Some(model),
                opts.phase_id.as_deref(),
                darkmux_flow::Payload::DispatchWorkdirGitUnavailable(DispatchWorkdirGitUnavailablePayload {
                    issue: 2294,
                    workdir: workdir.display().to_string(),
                    // EVERY checkout the scan found, not one arbitrary
                    // sibling — see `find_split_gitdirs`.
                    checkouts,
                    step_id: None,
                    context: None,
                }),
            ));
        }
    }
}

/// Step 4, workspace resolution. Two paths (#206):
///
///    a) `--workdir <path>` → mount operator's chosen path at
///    /workspace inside the container. The path must already
///    exist; container writes persist there post-dispatch.
///    This is the path real engagement work uses (refactor /
///    audit / feature dispatches against an existing repo).
///
///    b) No `--workdir` → allocate a fresh tempdir. Useful for
///    toy tests, sanity probes, and one-shot dispatches that
///    don't need persistent operator workspace state.
///
///    NEITHER path auto-cleans the workspace dir — the operator
///    can inspect trajectory.jsonl + any files the agent wrote
///    after the container exits. That's half the point of the
///    workspace model (operator visibility into what the dispatch
///    did).
fn create_workspace(
    opts: &DispatchOpts,
    validated_workdir: Option<PathBuf>,
    intended_workspace: &Path,
) -> Result<PathBuf> {
    let workspace = match validated_workdir {
        // Already validated (#510) — reuse the canonical path.
        // Symlink-escape guard via the shared validator (#255 Wave-E.2);
        // same scope as #227 + #232 — symlink-only, `..`-traversal is
        // operator-explicit and intentionally out of scope.
        Some(validated) => validated,
        None => {
            // (#2162) Reuses `intended_workspace` computed before model
            // selection rather than re-deriving the format string
            // here — one place decides the name, so the resume-checkpoint
            // hoist's early validation and this actual creation can never
            // drift apart.
            //
            // (#2158) Same predictable-name-under-temp_dir() shape as
            // `resolve_host_out`'s `None` branch — route through the same
            // exclusive-create guard rather than `create_dir_all`, which
            // would silently succeed on (and mount) a pre-planted symlink
            // or leftover dir.
            create_dir_exclusive_unique_0700(intended_workspace).with_context(|| {
                format!("creating dispatch workspace: {}", intended_workspace.display())
            })?
        }
    };
    let workspace_source = if opts.workdir.is_some() {
        "operator-provided via --workdir"
    } else {
        "fresh tempdir (no --workdir given)"
    };
    darkmux_types::diag_eprintln!(
        "darkmux dispatch: workspace={} ({})",
        workspace.display(),
        workspace_source
    );
    Ok(workspace)
}

/// The workspace, the guard that reclaims an auto one, and the out-dir,
/// made in that order.
fn materialize_dirs(
    opts: &DispatchOpts,
    unix_micros: u128,
    workspace_plan: WorkspacePlan,
    execution_lock: &mut ExecutionLock,
    image: (Option<&str>, darkmux_sandbox::BackendKind),
    execution: &ExecutionId,
) -> Result<(PathBuf, AutoWorkspaceCleanup, PathBuf)> {
    let (image_arg, kind) = image;
    let workspace = create_workspace(opts, workspace_plan.validated_workdir, &workspace_plan.intended_workspace)?;

    // (#888) Reclaim the auto-allocated scratch workspace if the dispatch
    // `?`-returns or panics before the container runs to completion. Tracks
    // the tempdir ONLY for the no-`--workdir` case; an operator `--workdir`
    // is never cleaned. Disarmed at the terminal-record point.
    let workspace_cleanup = AutoWorkspaceCleanup {
        workspace: opts.workdir.is_none().then(|| workspace.clone()),
        armed: true,
    };
    let host_out = prepare_host_out(
        opts,
        unix_micros,
        execution_lock,
        (&workspace, image_arg, kind),
        execution,
        workspace_plan.resume_checkpoint_contents.as_deref(),
    )?;
    Ok((workspace, workspace_cleanup, host_out))
}

/// 4b. Out-of-band bookkeeping dir. The runtime writes its OWN
/// `.darkmux-runtime/{trajectory.jsonl, compaction-<gen>.json}` here,
/// SEPARATE from /workspace so a
/// `--workdir` repo never gets a `.darkmux-runtime` dropping in
/// the tree it's operating on. Mounted at `/darkmux-out` inside
/// the container (see the `-v` arg in `build_docker_run_argv`).
///
/// Derived from the container_name's unique micros component so
/// two concurrent dispatches never collide. Like the workspace,
/// this is NOT auto-cleaned — the operator inspects
/// trajectory.jsonl after the container exits.
/// (#2153) `opts.host_out` lets a caller name this dir up front —
/// see `resolve_host_out`'s own doc.
///
/// Then, in order: this dispatch's own origin stamp, any staged resume
/// checkpoint, and the prompt file.
/// (#3112 review) The message as the prompt file carries it: a
/// `${WORKSPACE_ROOT}` still in it (a step with no workdir, whose workspace
/// is a fresh tempdir; a CLI `dispatch` message: the placeholder is
/// darkmux's in any dispatch message) names `workspace` where the
/// dispatch's `kind` sandbox sees it. A message without it is unchanged.
fn prompt_file_text(message: &str, workspace: &Path, kind: darkmux_sandbox::BackendKind) -> String {
    crate::step_kinds::builtins::expand_workspace_root(message, Some(kind), Some(workspace))
}

fn prepare_host_out(
    opts: &DispatchOpts,
    unix_micros: u128,
    execution_lock: &mut ExecutionLock,
    mounted: (&Path, Option<&str>, darkmux_sandbox::BackendKind),
    execution: &ExecutionId,
    resume_checkpoint_contents: Option<&str>,
) -> Result<PathBuf> {
    let (workspace, image_arg, kind) = mounted;
    let host_out = resolve_host_out(opts.host_out.as_deref(), &opts.role_id, unix_micros)?;
    darkmux_types::diag_eprintln!(
        "darkmux dispatch: out-dir={} (runtime bookkeeping → /darkmux-out)",
        host_out.display()
    );

    // (Security audit, #2114 resume follow-up) Stamp THIS dispatch's own
    // workspace path/mount-mode into its own host_out, unconditionally —
    // the host-held record a LATER --resume-from reads back rather than
    // guessing. See `write_resume_origin_meta`'s own doc.
    stamp_own_execution(
        execution_lock,
        &host_out,
        (workspace, opts.workspace_read_only, image_arg),
        execution,
        kind,
    )?;
    // (#3461) And whether its `.git` was writable, so a resume of it can
    // neither escalate that nor forget the opt-in. A failure is said: a
    // resume then reads the mount as read-only (it fails closed).
    if let Err(e) = record_origin_git_mount(&host_out, opts.workdir_git_writable) {
        eprintln!("darkmux dispatch: ⚠ {e}");
    }

    // (#2114 follow-up / #2162) `--resume-from <dir>` trigger: the checkpoint
    // was already validated — see the `validate_resume_checkpoint` call
    // hoisted before model selection ([`plan_workspace`]) — so all that
    // remains here is landing the already-read, already-validated contents
    // into THIS dispatch's fresh `host_out`. A resume that was going to be
    // refused never reaches this point at all.
    if let Some(contents) = resume_checkpoint_contents {
        write_staged_resume_checkpoint(contents, &host_out)
            .context("darkmux dispatch --resume-from")?;
        // `opts.resume_from` is `Some` whenever `resume_checkpoint_contents`
        // is (they're set together, in `plan_workspace`) — `.unwrap()` is
        // safe here.
        eprintln!(
            "darkmux dispatch: resuming from checkpoint at {} (staged into {})",
            opts.resume_from.as_deref().unwrap().display(),
            host_out.display()
        );
    }

    // (#386) Write the user message to a file in the (already-mounted) out-dir
    // and hand the runtime `--prompt-file` instead of `--prompt <text>`, so a
    // substantial brief never lands on the `docker run` command line — where it
    // would both hit ARG_MAX (the very case `--message-from-file` exists for)
    // and be visible in `ps`. The container reads it back from the bind mount.
    fs::write(host_out.join(PROMPT_FILE_NAME), prompt_file_text(&opts.message, workspace, kind))
        .with_context(|| format!("writing dispatch prompt file under {}", host_out.display()))?;
    Ok(host_out)
}

/// (#3448) A model on a server darkmux starts is made resident between the
/// container dispatch's `dispatch.start` and its container, with its
/// `dispatch.model.*` records; a refusal closes `bookend` with this
/// execution's `dispatch.error`, carrying its code, and is returned. No
/// `brain` target, or one on no engine server, makes nothing resident.
fn container_model_resident(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    model: &str,
    brain: Option<(&crate::target::Target, &crate::engine_dispatch::OwnRoute)>,
    endpoint_label: Option<&str>,
    bookend: &mut DispatchBookendGuard<'_>,
    started: std::time::Instant,
) -> Result<Option<crate::engine_dispatch::EngineReady>> {
    let record = |level: darkmux_flow::Level, p: darkmux_flow::Payload| {
        crate::dispatch::build_dispatch_record(level, &opts.role_id, &opts.session, execution, Some(model), opts.phase_id.as_deref(), p)
    };
    // (#3504) A busy model waits as `fleet.busy_policy` says, at most the
    // dispatch's inactivity budget, the container path's timeout.
    let caller = crate::budget::BudgetCaller {
        session: &opts.session,
        execution,
        role_id: Some(&opts.role_id),
        model: Some(model),
        phase_id: opts.phase_id.as_deref(),
        profiles_file: opts.config_path.as_deref(),
    };
    let wait = crate::engine_dispatch::BusyWait::configured(
        effective_inactivity_timeout_seconds(opts.timeout_override_seconds).0,
        caller,
    );
    let resident = brain.map_or(Ok(None), |(t, own)| {
        engine_resident(t, own, &wait, |p| {
            let _ = darkmux_flow::record(record(darkmux_flow::Level::Info, p));
        })
    });
    resident.map_err(|refusal| {
        let mut payload =
            refusal_terminal(&refusal, started.elapsed().as_millis() as u64, endpoint_label, opts.resume_from.as_deref());
        merge_record_context(&mut payload, &opts.record_context);
        bookend.close(record(darkmux_flow::Level::Error, payload));
        refusal.into_error()
    })
}

/// (#3561) What a dispatch's toolchain is resolved for: the sandbox it
/// runs in (or why none can run here), its workspace, and for its terminal
/// record the model and the hosted brain's route label.
struct ToolchainFor<'a> {
    kind: std::result::Result<darkmux_sandbox::BackendKind, String>,
    workspace: &'a Path,
    model: &'a str,
    endpoint: Option<&'a str>,
}

/// (#3561) The toolchain the dispatch's sandbox gets ([`dispatch_toolchain`]:
/// on the host, the workspace's verified Node, fetched on first use), or
/// `bookend` closed with the refusal's own reason (no sandbox can run, a
/// fetch failed, a declaration darkmux will not read) and that refusal.
fn container_toolchain(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    ask: ToolchainFor<'_>,
    bookend: &mut DispatchBookendGuard<'_>,
    started: std::time::Instant,
) -> Result<darkmux_sandbox::toolchain::Toolchain> {
    let refused = match ask.kind.map_err(|why| anyhow!(why)).and_then(|kind| dispatch_toolchain(kind, ask.workspace, &opts.declared_runtimes, &opts.session)) {
        Ok(toolchain) => return Ok(toolchain),
        Err(e) => e,
    };
    let (mut payload, level) = ended_mid_run_terminal(
        &format!("{refused:#}"),
        started.elapsed().as_millis() as u64,
        &TrajectorySummary::default(),
        ask.endpoint,
        opts.resume_from.as_deref(),
        None,
    );
    merge_record_context(&mut payload, &opts.record_context);
    bookend.close(crate::dispatch::build_dispatch_record(level, &opts.role_id, &opts.session, execution, Some(ask.model), opts.phase_id.as_deref(), payload));
    Err(refused)
}

/// The container run, from its `dispatch.start` to its terminal record.
/// It owns the bookend guard (contract 2): `dispatch.start` opens it, and
/// every exit closes it exactly once, explicitly on a refused toolchain or
/// launch here and on the two mid-run exits and the clean one in
/// [`supervise_container`], and through the guard's Drop on any `?` or panic.
fn run_container(opts: &DispatchOpts, execution: &ExecutionId, mut run: ContainerRun) -> Result<DispatchResult> {
    let session = opts.session.clone();
    let phase_id = opts.phase_id.clone();
    let model = run.model.clone();

    // (#638) Session liveness heartbeat. (#3125) Spawned before the
    // `dispatch.start` below, which promises the beat only once it published. While THIS dispatch process lives,
    // refresh a short-TTL `darkmux:session-presence:<sid>` Redis key so the
    // live fleet view keys "running" on the key's existence — a crashed /
    // killed / watchdog-timed-out dispatch (which never emits a clean
    // dispatch.complete) ages out of the live set instead of showing
    // "running" forever. Self-disables when DARKMUX_REDIS_URL is unset. The
    // TTL is the backstop only for the one exit this can't observe (the
    // whole host process dying before Drop can run); `stop()` after the
    // container exits DELetes the key for an instant drop on the clean path.
    // Held to end-of-fn; an early `?`-return drops it, and `SessionEmitter::
    // drop` (#2344) now removes the key itself the same way `stop()` does,
    // rather than only halting the thread and leaving the TTL to age it out.
    let mut session_emitter = darkmux_flow::session_presence::spawn_session_emitter(
        &session,
        Some(opts.role_id.clone()),
        Some(model.clone()),
    );

    // 5. Emit dispatch.start flow record with runtime metadata in payload
    //    (#204). Pairs with dispatch.complete below via session_id.
    let dispatch_start_payload = container_dispatch_start_payload(opts, &run, session_emitter.as_ref())?;
    // (#717, #1230 Packet 0) Emit dispatch.start THROUGH the bookend guard's
    // `open()` — arms it, so any `?`-return or panic before the clean
    // `dispatch.complete` below emits a `dispatch.error` terminal so the
    // start is never left orphaned (and mission-grouped-but-in-flight).
    // Emits via the process-wide default sink (`darkmux_flow::record`),
    // same as every other record on this path.
    let mut dispatch_flow_sink =
        |r: darkmux_flow::FlowRecord| {
            let _ = darkmux_flow::record(r);
        };
    let mut bookend = DispatchBookendGuard::new(
        &mut dispatch_flow_sink,
        opts.role_id.clone(),
        session.clone(),
        execution.clone(),
        model.clone(),
        phase_id.clone(),
        opts.record_context.clone(),
    );
    bookend.open(crate::dispatch::build_dispatch_record(
        darkmux_flow::Level::Info,
        &opts.role_id,
        &session,
        execution,
        Some(&model),
        phase_id.as_deref(),
        dispatch_start_payload,
    ));
    let dispatch_start_instant = std::time::Instant::now();
    // (#3561) A sandbox on the host runs the workspace's verified Node,
    // settled before its model is made resident.
    let ask = ToolchainFor { kind: Ok(run.image.kind), workspace: &run.workspace, model: &run.model, endpoint: run.unmanaged_endpoint_raw_label.as_deref() };
    run.toolchain = container_toolchain(opts, execution, ask, &mut bookend, dispatch_start_instant)?;
    let _engine = container_model_resident(
        opts,
        execution,
        &model,
        run.brain.agentic_pm.as_ref().map(|t| (t, &run.own_route)),
        run.unmanaged_endpoint_raw_label.as_deref(),
        &mut bookend,
        dispatch_start_instant,
    )?;

    let remote_auth = run.remote_auth.take();
    // (#3236) Read the workspace as close to the launch as possible: after
    // the model load (an operator's edits during it are not the run's), and
    // before anything in the sandbox can write.
    run.workspace_baseline = Some(crate::workspace_changes::WorkspaceBaseline::take(
        &run.workspace,
        git_dir_to_measure(opts, &run.workspace).as_deref(),
    ));
    let launched = launch_container(opts, execution, &run, remote_auth).inspect_err(|e| {
        let wall_ms = dispatch_start_instant.elapsed().as_millis() as u64;
        let refused = refused_launch_terminal(e, wall_ms, run.unmanaged_endpoint_raw_label.as_deref(), opts.resume_from.as_deref());
        close_if_refused(&mut bookend, refused.map(|mut payload| {
            merge_record_context(&mut payload, &opts.record_context);
            crate::dispatch::build_dispatch_record(darkmux_flow::Level::Error, &opts.role_id, &session, execution, Some(&model), phase_id.as_deref(), payload)
        }));
    })?;
    supervise_container(opts, execution, &mut run, &mut bookend, launched, &mut session_emitter, dispatch_start_instant)
}

/// The launched container's run, from its observers to its terminal record:
/// watch it, wait for it, then close the bookend `run_container` opened
/// (contract 2) with what ended it. A failed wait and a killed run close it
/// explicitly; a `?` leaves it to the guard's Drop in `run_container`.
/// `session_emitter` is taken where the run stops it, so an early return
/// leaves it to `run_container`, dropped after the bookend as before.
fn supervise_container(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    run: &mut ContainerRun,
    bookend: &mut DispatchBookendGuard<'_>,
    mut launched: LaunchedContainer,
    session_emitter: &mut Option<darkmux_flow::session_presence::SessionEmitter>,
    dispatch_start_instant: std::time::Instant,
) -> Result<DispatchResult> {
    // (#3121) A run that ended mid-way closes with the error that ended it
    // and the turns it finished, never the guard's "early return or panic".
    let close_ended_mid_run =
        |bookend: &mut DispatchBookendGuard<'_>, err: &anyhow::Error, summary: &TrajectorySummary| {
            // (#3236) A run stopped mid-way can still have written: describe it.
            let workspace = run.workspace_baseline.as_ref().map(|b| b.measure().summary);
            let (mut payload, level) = ended_mid_run_terminal(
                &format!("{err:#}"),
                dispatch_start_instant.elapsed().as_millis() as u64,
                summary,
                run.unmanaged_endpoint_raw_label.as_deref(),
                opts.resume_from.as_deref(),
                workspace,
            );
            merge_record_context(&mut payload, &opts.record_context);
            bookend.close(crate::dispatch::build_dispatch_record(
                level,
                &opts.role_id,
                &opts.session,
                execution,
                Some(&run.model),
                opts.phase_id.as_deref(),
                payload,
            ));
        };

    // (#3236) An exit before the sandbox's run is watched: the error that
    // ended it, and a workspace block saying it was not read again.
    let close_unread = |bookend: &mut DispatchBookendGuard<'_>, err: &anyhow::Error| {
        let workspace = run
            .workspace_baseline
            .as_ref()
            .map(|b| b.not_read("the dispatch ended before its workspace was read"));
        let (mut payload, level) = ended_mid_run_terminal(
            &format!("{err:#}"),
            dispatch_start_instant.elapsed().as_millis() as u64,
            &TrajectorySummary::default(),
            run.unmanaged_endpoint_raw_label.as_deref(),
            opts.resume_from.as_deref(),
            workspace,
        );
        merge_record_context(&mut payload, &opts.record_context);
        bookend.close(crate::dispatch::build_dispatch_record(
            level,
            &opts.role_id,
            &opts.session,
            execution,
            Some(&run.model),
            opts.phase_id.as_deref(),
            payload,
        ));
    };

    // (#2925) This dispatch's own stop: see `DispatchStop`.
    let local_stop = DispatchStop::new(launched.sandbox.clone());
    let (_observer_guards, threads) = match spawn_observers(opts, execution, run, &launched, &local_stop) {
        Ok(observers) => observers,
        Err(err) => {
            // (#3236) The sandbox is running and is stopped on the way out,
            // so its workspace is not read now: the record says so.
            close_unread(bookend, &err);
            return Err(err);
        }
    };
    // (#3559) Watched while it runs, ended right after the wait.
    let listener_watch = watch_dispatch_listeners(&launched.sandbox, launched.child.id(), &local_stop, run.sandbox.way_back_to_docker());
    panic_after_guard_spawn_if_asked();

    let output = match launched.child.wait_with_output() {
        Ok(o) => {
            // (#2131 review round 2, F1) Deregister HERE — right after
            // the child has been reaped — rather than letting
            // `container_child_registration` live to the natural end of
            // this function's scope. The post-processing
            // below (the interrupt check, envelope enrichment, the
            // tailer/sampler joins) has no more use for this
            // registration: the pid is dead the moment `wait_with_output`
            // returns, and holding the registration open regardless just
            // widens the window where the OS could recycle the pid
            // number and a later `kill_all` would signal an unrelated
            // process. The `Err` arm below doesn't need this — it
            // returns immediately, and `container_child_registration`'s
            // own `Drop` (RAII, from the spawn site) covers that exit
            // path exactly the same way it covers every earlier `?`.
            drop(launched.container_child_registration);
            o
        }
        Err(e) => {
            // (#889) The wait itself failed — the container may still be
            // running (orphaned). The bare `?` here used to return before
            // signaling the watchdog or killing the container: the watchdog
            // thread would linger to its inactivity deadline and fire a
            // spurious kill, and a genuinely-orphaned container would run
            // until that deadline (or forever, if hung). Do the same
            // teardown the success path does — stop the watchdog + sampler
            // threads — plus a best-effort `docker kill` by the
            // deterministic container name, then surface the wait error.
            //
            // (#2131 review round 2, F5) The tailer gets the same teardown
            // the success path gives it: signal it to stop and join it.
            // Without this, a `wait_with_output` failure left the tailer
            // thread leaked: its own loop only exits on `stop_flag` or a
            // caught signal, neither of which this branch used to touch, so
            // it polled `trajectory.jsonl` forever in the background.
            let trajectory_summary = threads.teardown(&launched.sandbox);
            let err = anyhow::Error::from(e).context("waiting for darkmux-runtime container");
            close_ended_mid_run(bookend, &err, &trajectory_summary);
            // (#2131 review round 2, NEW-2) No explicit deregister here —
            // `container_child_registration` (declared at the spawn
            // site) deregisters on Drop, which fires when this early
            // `return` unwinds the scope. See that guard's own doc for
            // why an explicit call at every exit path was the wrong
            // shape (a leaked registration on a future `?` return this
            // function grows).
            return Err(err);
        }
    };

    // (#3559) The sandbox is gone: a look now would read a reaped leader.
    drop(listener_watch);

    // (#2233) Disarm ONLY on a proven-clean exit — and note this is the
    // opposite of where the first version of this fix put it.
    //
    // `wait_with_output()` returning `Ok` does NOT mean the container
    // exited; it means the docker CLI process did. A SIGKILL on the CLI's
    // pid — which is the only signal `child_registry::kill_all` ever sends,
    // at all four of its call sites — closes the pipes, returns `Ok` with a
    // signal-killed status, and leaves the container `Up` under dockerd with
    // its model still loaded. That is not speculation: the NEW-1 comment a
    // few dozen lines below records it measured live (`docker ps` showed the
    // container `Up` after `kill -9` on the CLI pid; `--rm` never fired).
    //
    // So a success status is the ONLY evidence the container actually
    // finished, and it is the only case that disarms. Every non-success path
    // leaves the guard armed, and its Drop is fire-and-forget
    // (`kill_dispatch_sandbox` discards both stdout and stderr, emits no flow
    // record) — so on the paths that already kill (the `Err` arm above, the
    // interrupt teardown below, the watchdog) it is a silent redundant kill
    // of a container that is dead or dying. There is no path on which the
    // status is non-success and the container should stay alive.
    //
    // The cost, stated plainly: a healthy dispatch still adds zero
    // subprocesses; a failing one adds one `docker kill`. That buys the
    // whole spawn-to-wait span being uniformly armed, with no line whose
    // POSITION is load-bearing — which is what the previous placement got
    // wrong, since it rested on the premise this comment just disproved.
    if output.status.success() {
        launched.container_kill_guard.disarm();
    }

    // (#2131 review round 2, NEW-1 / NEW-4) The trajectory tailer polls
    // this SAME flag every poll tick and, on catching a signal, kills
    // this dispatch's registered child pid (see the tailer loop's own
    // comment) — which is the DOCKER CLI PROCESS, not the container.
    // `docker run` in attached/foreground mode does not forward a
    // SIGKILL to the container it's running (SIGKILL can't be caught or
    // proxied at all, unlike SIGTERM); killing just the CLI unblocks
    // THIS wait (its stdout/stderr pipes close when the process dies)
    // but otherwise leaves the container running, orphaned under
    // dockerd. Measured live: `docker ps` still showed the container
    // `Up` after `kill -9` on the CLI's own pid; `--rm` never fired.
    // (NEW-1) So: explicitly `docker kill` the container by its
    // deterministic name here too — the SAME call the inactivity
    // watchdog and the wait-error branch just above already make — so
    // the error text below ("the container ... was killed") is actually
    // true, not just a claim about the CLI wrapper.
    //
    // (NEW-4) Gated on `!output.status.success()` — `interrupt::is_set()`
    // is STICKY (that module's own doc: "one flag, set once, never
    // cleared"), so a signal that arrived at ANY point during this
    // dispatch — including one this run had nothing to do with, or one
    // that arrived in the race window right as the container was
    // finishing cleanly on its own — would otherwise turn a genuinely
    // CLEAN exit-0 result into a discarded "interrupted" error. Prefer
    // the real result on a clean exit: fall through to normal envelope
    // parsing below instead, and let the LAUNCHER decide what a
    // signal-observed-but-clean-exit run means — its own guard already
    // reads this same global flag independently.
    if run_was_killed(&local_stop, output.status.success()) {
        let trajectory_summary = threads.teardown(&launched.sandbox);
        stop_session_emitter(session_emitter.take());
        // (#2131 review round 2, F1) `container_child_registration` is
        // already deregistered by this point — this branch only runs
        // after a SUCCESSFUL `wait_with_output`, which dropped it
        // explicitly in the `Ok` arm above (the child is dead either
        // way; there is nothing left to deregister here).
        //
        // (#2925) A stop scoped to this dispatch is reported as itself,
        // not as a signal: the launcher reads the signal wording as "the
        // whole run was interrupted", which a phase stop is not.
        let err = killed_mid_run_error(&launched.sandbox, &local_stop);
        close_ended_mid_run(bookend, &err, &trajectory_summary);
        return Err(err);
    }

    let outcome = collect_container_outcome(
        threads,
        session_emitter.take(),
        output,
        dispatch_start_instant,
        &run.host_out,
        &launched.sandbox,
        (launched.inactivity_timeout_seconds, launched.inactivity_timeout_seconds_source),
    );
    let workspace = run.workspace_baseline.as_ref().map(crate::workspace_changes::WorkspaceBaseline::measure);
    close_container_run(opts, execution, run, bookend, outcome, workspace)
}

/// (#3236) The workspace's own git directory, when its changes may be read
/// with git: a checkout whose `.git` is a real directory the run
/// could not write (mounted read-only, the default since #3461, or inside a
/// read-only workspace). A writable `.git`, a symlink, or a pointer file (a
/// linked worktree, a submodule: its git dir is whatever the run left in the
/// tree) is measured by snapshot instead, as is a workspace with no `.git`.
pub(crate) fn git_dir_to_measure(opts: &DispatchOpts, workspace: &Path) -> Option<PathBuf> {
    held_git_dir(workspace, opts.workspace_read_only, opts.workdir_git_writable)
}

/// [`git_dir_to_measure`] by value: `workspace`'s `.git`, when that is a
/// real directory the run could not write. (A fresh tempdir has none.)
pub(crate) fn held_git_dir(workspace: &Path, workspace_read_only: bool, git_writable: bool) -> Option<PathBuf> {
    let git = workspace.join(".git");
    let own_dir = std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir());
    let run_cannot_write = workspace_read_only || !git_writable;
    (own_dir && run_cannot_write).then_some(git)
}

/// The `dispatch.start` payload of a container run: the runtime metadata
/// (#204), then the container-path fields.
fn container_dispatch_start_payload(
    opts: &DispatchOpts,
    run: &ContainerRun,
    session_emitter: Option<&darkmux_flow::session_presence::SessionEmitter>,
) -> Result<darkmux_flow::Payload> {
    let dispatch_start_payload = dispatch_start_payload(
        &run.image.image,
        &opts.message,
        &run.system_prompt,
        &run.workspace,
        run.brain.agentic_pm.is_some(),
        opts.max_turns_override,
        opts.timeout_override_seconds,
        run.allowed_tools.as_deref(),
        &opts.brief_refs,
        &run.provenance,
    )?;
    let mut dispatch_start_payload = dispatch_start_payload;
    stamp_workdir_git(&mut dispatch_start_payload, opts);
    Ok(container_start_payload(
        dispatch_start_payload,
        run.unmanaged_endpoint_raw_label.as_deref(),
        opts.resume_from.as_deref(),
        session_emitter,
        &opts.record_context,
    ))
}

/// (#2640) The `docker run` CLI child, reaped on every exit path. Rust's
/// `Child` never waits on drop, so a panic or an early `?` between the spawn
/// and `wait_with_output` left a zombie under a process that survives it (the
/// fleet runner catches panics). Dropped un-waited, the child goes to a
/// detached thread that reaps it within [`CLI_REAP_GRACE`] and kills it
/// after: never a blocking wait inside an unwind. Declared after the kill
/// guard wherever both live, so the container is killed first and the CLI
/// then exits on its own.
struct ReapedChild(Option<std::process::Child>);

/// How long a dropped docker CLI gets to exit on its own (the kill guard
/// has just killed its container) before it is killed and reaped.
const CLI_REAP_GRACE: Duration = Duration::from_secs(10);
const CLI_REAP_POLL: Duration = Duration::from_millis(100);

impl ReapedChild {
    fn id(&self) -> u32 {
        self.0.as_ref().map_or(0, std::process::Child::id)
    }

    fn get_mut(&mut self) -> Option<&mut std::process::Child> {
        self.0.as_mut()
    }

    /// Waits for the child and collects its output: the normal reap.
    fn wait_with_output(&mut self) -> std::io::Result<std::process::Output> {
        match self.0.take() {
            Some(child) => child.wait_with_output(),
            None => Err(std::io::Error::other("the container's docker CLI was already reaped")),
        }
    }
}

impl Drop for ReapedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = std::thread::Builder::new()
                .name("darkmux-cli-reaper".into())
                .spawn(move || reap_bounded(&mut child, CLI_REAP_GRACE, CLI_REAP_POLL));
        }
    }
}

/// How [`reap_bounded`] ended.
#[derive(Debug, PartialEq, Eq)]
enum ReapOutcome {
    Exited,
    Killed,
    Unwaitable,
}

/// Reaps `child`: polls for it to exit for up to `grace`, then kills it and
/// waits (a killed process exits at once). Never waits unbounded on a child
/// that will not exit by itself.
fn reap_bounded(child: &mut std::process::Child, grace: Duration, poll: Duration) -> ReapOutcome {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return ReapOutcome::Exited,
            Err(_) => return ReapOutcome::Unwaitable,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                return if child.wait().is_ok() { ReapOutcome::Killed } else { ReapOutcome::Unwaitable };
            }
            Ok(None) => std::thread::sleep(poll),
        }
    }
}

/// The spawned container, and what the run resolved on the way to it.
struct LaunchedContainer {
    // Field order is drop order: the kill guard, then the pid registration,
    // then the child, as when all three were `dispatch()`'s own locals.
    /// (#2233) Armed from spawn; disarmed only on a success exit status.
    container_kill_guard: ContainerKillGuard,
    /// (#2131 review round 2) The child's pid, registered for `kill_all`.
    container_child_registration: PidRegistration,
    child: ReapedChild,
    /// (#3112 review, round 3) The handle the backend returned at spawn,
    /// which every stop, probe and watchdog kill of this dispatch uses.
    sandbox: darkmux_sandbox::SandboxHandle,
    compaction: crate::dispatch::CompactionDispatchArgs,
    utility_model: Option<String>,
    unmanaged_compactor: Option<crate::target::UtilityTarget>,
    inactivity_timeout_seconds: u64,
    inactivity_timeout_seconds_source: InactivityBudgetSource,
}

/// 6. Spawn the docker container. Async via `spawn()` (vs the older
///    `output()`) so the live trajectory tailer (step 7) can run in
///    parallel and emit flow records mid-dispatch — without that,
///    topology edges go stale during long streaming turns (#231).
///    `--rm` cleans up the container on exit.
///
/// Before the spawn: the container's name, the compactor, the shared cache
/// and the inactivity budget. Right after it: the pid registration, the
/// kill guard, and the secrets piped over stdin.
fn launch_container(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    run: &ContainerRun,
    mut remote_auth: Option<(String, String)>,
) -> Result<LaunchedContainer> {
    let container_name = container_name_for(&opts.session);
    record_origin_container(&run.host_out, &container_name, opts.resume_from.as_deref());

    // Resolve compaction (role override + utility model + context window).
    // (#2905) One call over the dispatch's own inputs, so the role-aware
    // window resolution is exercised by tests exactly as it runs here.
    let DispatchCompaction { compaction, compactor_n_ctx, utility_model, unmanaged_compactor } =
        resolve_dispatch_compaction(&run.role, opts)?;
    let (compaction, mut compactor_auth, compactor_hold) =
        prepare_compactor(opts, compaction, compactor_n_ctx, unmanaged_compactor.as_ref(), run.image.kind)?;
    // (#3507) The compactor this run may call mid-run joins its lease.
    let local_compactor = compaction.compactor_model.as_deref().filter(|_| unmanaged_compactor.is_none());
    crate::lms_room::hold_dispatch_models(&run.lease, run.leased_job.as_deref(), local_compactor)?;
    drop(compactor_hold);

    // Shared toolchain cache: resolve the host dir + best-effort create so
    // the bind-mount target exists (#703 Slice 3). If create fails the mount
    // still works (docker creates the source) — just uncached.
    let cache_dir = shared_cache_dir_for(opts.remote_origin.as_deref());
    if let Some(c) = &cache_dir {
        let _ = fs::create_dir_all(c);
    }

    // (#2480) Resolved ONCE here, and reused by all three consumers — the
    // container-forwarded `DARKMUX_INACTIVITY_TIMEOUT_SECONDS*` env vars,
    // the host watchdog deadline, and the timeout stderr
    // the watchdog prepends — so no two of them can disagree about the
    // budget or about where it came from. See
    // `effective_inactivity_timeout_seconds`'s own doc for the precedence.
    //
    // (#2480 review, blocker 2 — DISCLOSED, not fixed) This one line is NOT
    // covered by any fast test: mutating it to `effective_inactivity_
    // timeout_seconds(None)` compiles and leaves the whole crate suite
    // green. It sits inside `dispatch()`, past the point where a real
    // `docker run` is required, and the two consumers take ~30
    // resolved locals between them, so pinning it means either a container
    // run or an `argv_config_for(...)` extraction with a worse signature
    // than the literal it replaces. What IS pinned is the segment that was
    // actually broken — `DispatchOpts` -> crew-of-one step config ->
    // `DispatchOpts` (`build_graph_step_config_carries_the_cli_flags`,
    // mutation-proven on both halves) — plus
    // `effective_inactivity_timeout_seconds` itself and
    // `DockerRunConfig.inactivity_timeout_seconds` -> argv (the golden).
    // The gap is the single assignment joining them.
    let (inactivity_timeout_seconds, inactivity_timeout_seconds_source) =
        effective_inactivity_timeout_seconds(opts.timeout_override_seconds);

    let argv_config = container_run_config(
        opts,
        execution,
        run,
        ContainerMounts { container_name: &container_name, compaction: &compaction, cache_dir },
        (remote_auth.is_some(), compactor_auth.is_some()),
        (inactivity_timeout_seconds, inactivity_timeout_seconds_source),
    )?;
    // (#2640) Wrapped at once: every path below that drops it un-waited
    // (an early `?`, a panic) still reaps the docker CLI.
    let (spawned, sandbox) = spawn_container(&argv_config, run_backend(&run.image), opts.max_turns_override)?;
    let mut child = ReapedChild(Some(spawned));

    // (#2131 review round 2, MUST-FIX 2 / NEW-2) Registered the moment
    // the child exists — mirrors the hosted-curl path's own
    // register/deregister bracket. Before this, the
    // docker/coder/crawl dispatch path registered NOTHING, so
    // `darkmux_types::child_registry::kill_all` (armed launchers'
    // watchdogs, and the trajectory tailer's own interrupt check)
    // had no pid to signal — a caught SIGTERM/SIGINT/SIGHUP on a
    // coder-phase or crawl run was silently swallowed until the
    // dispatch's own inactivity timeout. Held as a `PidRegistration`
    // guard (its own doc explains why) rather than paired explicit
    // register/deregister calls — several `?` returns follow before the
    // run's normal exit, and a leaked registration is a live hazard,
    // not just untidy bookkeeping.
    let container_child_pid = child.id();
    let container_child_registration = PidRegistration::new(container_child_pid);

    // (#2233) Armed the moment the container exists, and disarmed only on a
    // SUCCESS exit status after the wait (see that site for why a bare
    // `Ok` is not evidence the container is gone). `PidRegistration` above does NOT
    // cover this — it deregisters a pid on Drop and never kills anything —
    // and the inactivity watchdog that would eventually `docker kill` this
    // container is not running yet. Without this guard, the two `?`
    // returns in the remote-auth stdin block immediately below returned an
    // error while the container ran on, orphaned, holding its LMStudio model
    // load. Declared after the registration, so reverse-declaration Drop order
    // stops the container before dropping its pid registration — note that is
    // a tidy ordering rather than a load-bearing one: the kill is by container
    // NAME and never consults the registry, and deregistering never touches
    // docker, so neither order is observable. Do not build on it. See the
    // guard's own doc.
    let container_kill_guard = ContainerKillGuard::new(sandbox.clone());

    // (#1187) Pipe the remote auth secret over stdin IMMEDIATELY after spawn —
    // before the trajectory tailer starts, before anything else runs. The
    // container's startup code blocks reading stdin until this write (and
    // the subsequent drop, which closes the pipe / sends EOF) completes, so
    // this must happen promptly; it never touches a file or env var, so
    // there's no FILESYSTEM artifact left anywhere for a `bash`-capable
    // model to find — the whole file-based exposure the earlier design
    // (superseded within this same change) had. This does not eliminate
    // every exposure vector: the secret still lives in the runtime
    // process's memory for the dispatch's duration (see the residual-risk
    // note on `auth_header_stdin` in `runtime/src/main.rs`).
    if let Some(c) = child.get_mut() {
        pipe_auth_headers(c, remote_auth.take(), compactor_auth.take())?;
    }
    Ok(LaunchedContainer {
        container_kill_guard,
        container_child_registration,
        child,
        sandbox,
        compaction,
        utility_model,
        unmanaged_compactor,
        inactivity_timeout_seconds,
        inactivity_timeout_seconds_source,
    })
}

/// (#363) The container's name, unique per dispatch, so the watchdog
/// thread can `docker kill` it after the wall-clock deadline.
/// Without --name, we'd have no stable handle to kill. session_id
/// is already unique-per-dispatch and reads well in `docker ps`
/// when debugging. Sanitize since docker container names allow only
/// [a-zA-Z0-9][a-zA-Z0-9_.-]*.
fn container_name_for(session: &SessionId) -> String {
    format!(
        "darkmux-dispatch-{}",
        session
            .wire()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '-'
            })
            .collect::<String>()
    )
}

/// The role's feedback templates as the runtime takes them: `null` when the
/// role declares none, or an empty list.
fn feedback_templates_json(role: &crate::types::Role) -> serde_json::Value {
    if let Some(templates) = role.feedback_templates.as_ref() {
        if !templates.is_empty() {
            serde_json::to_value(templates).unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Null
        }
    } else {
        serde_json::Value::Null
    }
}

/// [`prepare_compactor`]'s result: the compaction args, the compactor's
/// credential, and the lease on a compactor it just loaded.
type PreparedCompactor = (crate::dispatch::CompactionDispatchArgs, Option<(String, String)>, PreflightHold);

/// (#1280) Ensure the utility/compactor model is RESIDENT AT ITS DECLARED
/// CONTEXT — namespaced — before the container starts, exactly as the
/// dispatch model already is (#1135). Pre-#1280 this path only eprintln'd a
/// warning, and its claim that compaction "will fail if it isn't resident"
/// was wrong: LMStudio JIT-loads a downloaded-but-unloaded model on the chat
/// call, UNNAMESPACED and at the model default (~4096) — so a compaction
/// payload overflows 4096 into truncated/garbage summaries mid-long-dispatch
/// (the #1135 silent-truncation mechanism on the path that exists to SAVE
/// long dispatches), and the bare load fails `is_darkmux_owned` so `model
/// eject` can't reclaim it (a RAM leak on the always-on hub). Loading it
/// here — at ITS OWN declared context, under `darkmux:`, closes both.
///
/// (#1616) `compaction.context_window` is the PRIMARY model's declared
/// `n_ctx` (see `CompactionDispatchArgs::from_profile` — it reads
/// `profile.default_model_id()`'s window, needed for the compaction
/// TRIGGER formula). Passing that same number as the LOAD ctx for a
/// DIFFERENT model — the compactor — was the bug: a `deep` profile's 4B
/// compactor silently loaded at the primary's 262144-token window instead
/// of its own declared 120000. (#2914) The compactor's own window is
/// `internal.utility.n_ctx` (`resolve_utility_target_internal`), declared
/// once for the machine; the primary's window is used ONLY when the
/// binding declares none, and that fallback is named in the load message
/// (operator sovereignty, #44) — never silently substituted.
///
/// Warns rather than aborting; skipped for the mock-model harness (no real
/// LMStudio to load into, same gate as the dispatch model's residency).
///
/// (#2536) "Warn, don't abort" no longer means "degrade gracefully". A
/// compaction-LESS dispatch still runs, but a dispatch that DOES compact now
/// dies at its first compaction when this load failed — the wire carries the
/// namespaced identifier, and there is no instance behind it. See
/// `ensure_utility_resident`'s doc.
///
/// Returns the compaction args as the container gets them, and (#3207) the
/// compactor's credential when the binding's endpoint declares one, piped
/// over stdin beside the brain's (never argv, env or a file).
fn prepare_compactor(
    opts: &DispatchOpts,
    mut compaction: crate::dispatch::CompactionDispatchArgs,
    compactor_n_ctx: Option<u32>,
    unmanaged_compactor: Option<&crate::target::UtilityTarget>,
    kind: darkmux_sandbox::BackendKind,
) -> Result<PreparedCompactor> {
    let mut compactor_auth: Option<(String, String)> = None;
    let hold = std::cell::RefCell::new(None);
    if opts.model_base_url_override.is_none() {
        if let Some(utility) = unmanaged_compactor.filter(|_| compaction.compactor_model.is_some()) {
            // (#3207) An unmanaged utility endpoint: nothing is loaded, the
            // bare id goes on the wire, and the runtime's compactor client
            // dials that endpoint (as the container sees it).
            compactor_auth = prepare_unmanaged_compactor(&mut compaction, utility, kind)?;
        } else if let Some(compactor_id) = compaction.compactor_model.clone() {
            let (load_window, used_fallback) =
                apply_compactor_window(&mut compaction, compactor_n_ctx);
            // (#2536) Still NOT covered, stated plainly: deleting this whole
            // call compiles and stays green. Everything past it crosses the
            // docker-spawn boundary, so covering it needs a dispatch()-level
            // integration test this crate does not have; the mock-model
            // harness cannot supply one, since the enclosing
            // `model_base_url_override.is_none()` gate skips this block.
            apply_compactor_setup(&mut compaction, &compactor_id, load_window, used_fallback, |pm, source| {
                *hold.borrow_mut() = ensure_model_loaded_at_ctx_from(pm, source)?;
                Ok(())
            })?;
        } else if let Some(warning) = compaction.unset_compactor_warning() {
            // (MUST FIX 1, #2571 follow-up) `compactor_model` stayed `None`
            // all the way through `from_profile` + `apply_utility_model` —
            // no compactor is going to be loaded, and `apply_compaction_flags`
            // (at the docker-spawn site) will therefore omit
            // `--compactor-model` entirely. Before this, that silence was
            // the ONLY signal: no message, no trajectory event, no flow
            // record, no envelope field distinguished "never needed one"
            // from "was never bound." Say so here, at the same point the
            // bound case warns on a load failure — same class of disclosure,
            // opposite trigger. `unset_compactor_warning` is pure and
            // covered directly by `dispatch.rs`'s own unit tests; the WIRING
            // of this call site is pinned by
            // `tests/cli.rs::dispatch_host_side_unset_compactor_disclosure_
            // fires_on_the_local_path` (a fully hermetic real-binary spawn —
            // fake `lms`/`docker` on `PATH`, no real LMStudio or Docker
            // touched).
            //
            // (Second review round, "also consider") On the direct
            // `darkmux dispatch` CLI path the runtime ALSO prints its own
            // twin (`compaction::compactor_disclosure_message`,
            // `runtime/src/main.rs`) under the identical condition — the
            // host forwards `compactor_model`/`context_window`/
            // `threshold_tokens` to the runtime unchanged as CLI flags, so
            // whenever this branch fires the runtime's copy will too, once
            // its (buffered, `wait_with_output`-captured) stderr is dumped
            // by `main.rs`'s `if !quiet && !result.stderr.is_empty()`. Kept
            // BOTH deliberately rather than suppressing either: the runtime
            // copy is the single canonical source reachable from every
            // invocation path (`lab run`, a bare `docker run` against the
            // image, any non-darkmux harness) and prints only once the whole
            // dispatch is DONE (`wait_with_output` buffers, it doesn't
            // stream); this host copy is the operator's only ADVANCE
            // warning — it prints immediately, at dispatch START, which
            // matters on a long-running dispatch where the runtime's copy
            // might not surface for hours. Suppressing this one would trade
            // a real property (early warning) for solving a mild
            // duplication (two similarly-worded paragraphs, not two
            // contradictory ones) — the actual fix for the duplication is
            // streaming the container's stderr live instead of buffering it
            // for the final dump, which is a separate, larger change.
            eprintln!("{warning}");
        }
    }
    Ok((compaction, compactor_auth, hold.into_inner()))
}

/// What the container mounts and is named, for [`container_run_config`].
struct ContainerMounts<'a> {
    container_name: &'a str,
    compaction: &'a crate::dispatch::CompactionDispatchArgs,
    cache_dir: Option<PathBuf>,
}

/// Build the complete docker-run argv's inputs (#842). All inputs are
/// resolved by now; this is a single deterministic assembly, in the field
/// order that decides which config reads (and which `docker` calls) come
/// first. `auth` is whether the brain and the compactor each need a
/// credential on stdin; `inactivity` the resolved budget and its source.
fn container_run_config(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    run: &ContainerRun,
    mounts: ContainerMounts<'_>,
    auth: (bool, bool),
    inactivity: (u64, InactivityBudgetSource),
) -> Result<DockerRunConfig> {
    let ContainerMounts { container_name, compaction, cache_dir } = mounts;
    let (remote_needs_auth, compactor_needs_auth) = auth;
    let (inactivity_timeout_seconds, inactivity_timeout_seconds_source) = inactivity;
    let agentic_pm = run.brain.agentic_pm.as_ref();
    let feedback_json = feedback_templates_json(&run.role);
    // (#2902) The container's hosted-brain flags, from the resolved target.
    let agentic_brain = agentic_brain_flags(agentic_pm, run.image.kind);
    // (#2295) The attachment directories the briefed mods want readable
    // inside the container. Resolved off the SAME ref list the brief was
    // rendered from, so the paths the block names are the paths mounted.
    // Resolved before the runtime program, as it always was.
    let mod_attachment_mounts = crate::brief_refs::mod_attachment_mounts(&opts.brief_refs, &crate::mods::mods_dir())?;
    let (runtime_binary, runtime_leading_args) = runtime_program(&run.image)?;
    Ok(DockerRunConfig {
        container_name: container_name.to_string(),
        host_identity: crate::orphan_reaper::HostIdentity::this_process(),
        workspace: run.workspace.clone(),
        host_out: run.host_out.clone(),
        mod_attachment_mounts,
        inject: run.image.inject,
        runtime_binary,
        runtime_leading_args,
        image: run.image.run_image.clone(),
        role_id: opts.role_id.clone(),
        // (#2386) The SAME id `materialize_finding` keys stored findings by.
        execution: execution.clone(),
        model: run.model.clone(),
        system_prompt: run.system_prompt.clone(),
        output_schema: run.role.output_schema.clone(),
        message: opts.message.clone(),
        json: opts.json,
        allowed_tools: run.allowed_tools.clone(),
        compaction: compaction.clone(),
        feedback_templates: feedback_json,
        cache_dir,
        feedback_injection: darkmux_types::config_access::feedback_injection(),
        // (#2094 finding 4) Never rest an agentic-REMOTE dispatch
        // (`agentic_pm.is_some()`, i.e. this container's brain is a hosted
        // endpoint, not local LMStudio). The rest exists for GPU thermal /
        // power relief between LOCAL inference bursts; an endpoint has no
        // GPU on this host to rest, and a hosted brain's spend (metered by
        // its endpoint budget, `endpoints.<id>.limits`) should not pay
        // latency for a knob that does nothing for it. Forced to `0`
        // regardless of the operator's configured `turn_delay_ms` — see
        // the matching `dispatch_start_payload["turn_delay_ms"]` stamp,
        // which mirrors this same override via `effective_turn_delay_ms`.
        turn_delay_ms: effective_turn_delay_ms(
            darkmux_types::config_access::turn_delay_ms(),
            agentic_pm.is_some(),
        ),
        detection_policy: darkmux_types::config_access::detection_degeneracy_policy()?,
        inactivity_timeout_seconds,
        inactivity_timeout_seconds_source,
        // (#2110/#2109) Resolved through config_access now that
        // runtime.thermal.max_pause_ms exists — see max_pause_ms_env's own
        // doc.
        //
        // (#2774 round-6 MF2) The STALENESS-CEILING reading of that knob,
        // not the raw one: what the container does with this number is
        // `now - written_at > n` (`runtime/src/pace.rs::is_expired`), and
        // an unbounded episode (`max_pause_ms = 0`) forwarded literally
        // would make every pause expire on the next poll — the runtime
        // racing on a machine the host believes it stopped. See that
        // accessor's own doc for why the substitute is the default rather
        // than infinity.
        max_pause_ms_env: Some(darkmux_types::config_access::thermal_pace_staleness_ceiling_ms()),
        // (#2114 follow-up / #2162) The trigger: `validate_resume_checkpoint`
        // (before model selection) and `write_staged_resume_checkpoint`
        // (once `host_out` exists) already verified + staged the
        // checkpoint into `host_out` when `opts.resume_from` is `Some` —
        // this just tells the container to reload it.
        resume_checkpoint: opts.resume_from.is_some(),
        container_host_access: darkmux_platform::current().container_host_access(),
        toolchain: run.toolchain.clone(),
        container_user: if run.image.host_runtime.is_some() {
            // (#3112 step 2) A host-process sandbox runs as the caller; there is no user to switch to.
            darkmux_platform::ContainerUser::Image
        } else {
            resolve_container_user(
                darkmux_types::config_access::container_user_override().as_deref(),
                darkmux_platform::current(),
            )?
        },
        remote_chat_url: agentic_brain.0,
        // (#2902) Only a declared dialect that differs from what the runtime
        // already assumes for this kind reaches argv, so every existing
        // config's argv is byte-identical.
        dialect: agentic_brain.1,
        // (#3833) The endpoint whose model this container runs: the hosted or
        // engine one, else the managed one.
        assistant_prefill: container_assistant_prefill_flag(run.brain.limits_pm()),
        remote_needs_auth,
        compactor_needs_auth,
        base_url_override: Some(container_lmstudio_base_url(opts.model_base_url_override.as_deref(), run.image.kind)?),
        workspace_read_only: opts.workspace_read_only,
        workdir_git_read_only: read_only_git_dir(
            &run.workspace,
            workdir_git_mount(
                opts.workdir.as_deref(),
                opts.workspace_read_only,
                opts.workdir_git_writable,
            ),
        ),
    })
}

/// (#3112 step 2) The backend's own `Command` for the dispatch, as it
/// planned it: its environment, process group and stdin are part of the
/// sandbox (a Seatbelt or Landlock sandbox clears the host's environment), so it is
/// never flattened to an argv and rebuilt, which would drop them.
///
/// (#3112 review, round 3) The handle `run` returns is kept, not dropped:
/// it is how this dispatch is stopped and probed later, in this backend.
fn container_command(
    config: &DockerRunConfig,
    backend: &dyn darkmux_sandbox::SandboxBackend,
) -> (Command, darkmux_sandbox::SandboxHandle) {
    backend.run(&dispatch_policy_for(config, backend))
}

/// Check the run config, build the `docker run` command from it, and spawn
/// it with its output piped (and its stdin, when a secret rides it).
fn spawn_container(
    argv_config: &DockerRunConfig,
    backend: &dyn darkmux_sandbox::SandboxBackend,
    max_turns_override: Option<u32>,
) -> Result<(std::process::Child, darkmux_sandbox::SandboxHandle)> {
    // (#907) Validate the image ref before it reaches docker as a positional
    // arg. The `--` fence in build_docker_run_argv already prevents flag
    // interpretation; this rejects malformed refs (leading `-`, whitespace,
    // control chars) so the contract is explicit, not just fence-dependent.
    preflight_docker_config(argv_config)?;
    let (mut cmd, sandbox) = container_command(argv_config, backend);

    // TODO (#839): Network hardening — the runtime must reach host LMStudio
    // via `host.docker.internal`. Constraining networking (e.g. `--network none`
    // with a proxy, or `--network host` explicitly) is a separate, riskier
    // change. This phase scopes to caps/limits/user only.

    // (#457 Changes 2+3) Operator-opt-in per-dispatch caps on turn
    // count + cumulative completion tokens. Read from env vars on
    // host side; pass via --max-turns / --max-tokens CLI flags to
    // the runtime container. Both default unlimited (omitted flag
    // → runtime's `Option<u32>` stays None → no cap applied).
    apply_runtime_limit_flags(&mut cmd, max_turns_override);

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if argv_config.needs_stdin() {
        cmd.stdin(Stdio::piped());
    }

    cmd.spawn().map(|child| (child, sandbox)).context("spawning darkmux-runtime container")
}

/// (#threshold) Effective compaction threshold the runtime triggers at:
/// absolute `threshold_tokens` > `threshold_ratio × window` > the 0.5×window
/// default (matching the runtime's DEFAULT_THRESHOLD_RATIO). Forwarded on
/// context telemetry so the viewer draws the trigger line.
/// Both triggers can be set; the runtime's needs_compaction fires at whichever
/// trips FIRST (min), so draw the effective earliest trigger — not just the
/// absolute one. Fall back to ratio×window, then the 0.5×window default.
fn effective_compaction_threshold(compaction: &crate::dispatch::CompactionDispatchArgs) -> Option<u32> {
    let abs_threshold = compaction.threshold_tokens;
    let formula_threshold = compaction
        .threshold_ratio
        .zip(compaction.context_window)
        .map(|(r, w)| (w as f32 * r) as u32);
    match (abs_threshold, formula_threshold) {
        (Some(a), Some(f)) => Some(a.min(f)),
        (a, f) => a
            .or(f)
            .or_else(|| compaction.context_window.map(|w| (w as f32 * 0.5) as u32)),
    }
}

/// The three panic-safe `StopFlagGuard`s of the threads that watch the
/// container, held to the natural end of the run.
struct ObserverGuards {
    // Field order is drop order: the reverse of the order they were armed in,
    // as when all three were `dispatch()`'s own locals.
    _sampler_stop_guard: StopFlagGuard,
    _watchdog_abandon_guard: StopFlagGuard,
    _tailer_stop_guard: StopFlagGuard,
}

/// The threads that watch the container, and the flags that end them.
struct ContainerThreads {
    stop_flag: Arc<AtomicBool>,
    tailer_handle: thread::JoinHandle<TrajectorySummary>,
    timeout_fired: Arc<AtomicBool>,
    watchdog_done: Arc<AtomicBool>,
    kill_disposition: Arc<AtomicU8>,
    watchdog_handle: thread::JoinHandle<WatchdogWake>,
    sampler_stop: Arc<AtomicBool>,
    sampler_handle: thread::JoinHandle<SamplerOutcome>,
}

impl ContainerThreads {
    /// The teardown both early exits share; see
    /// [`teardown_container_threads`].
    fn teardown(self, sandbox: &darkmux_sandbox::SandboxHandle) -> TrajectorySummary {
        teardown_container_threads(
            sandbox,
            &self.watchdog_done,
            self.watchdog_handle,
            SamplerThread {
                stop: &self.sampler_stop,
                handle: self.sampler_handle,
                bound: sampler_join_bound(),
            },
            &self.stop_flag,
            self.tailer_handle,
        )
    }
}

/// Start the three threads that watch the container: the live trajectory
/// tailer, the inactivity watchdog and the telemetry sampler, in that order.
/// (#3112 review) The context the tailer stamps and maps by: the launcher's,
/// plus where the sandbox saw the workspace (`seen`) when it is not the
/// container's `/workspace` and the launcher named no root (a
/// `dispatch.internal` create-mod step, a CLI dispatch). A kit or finding
/// is then stored in one form whichever sandbox proposed it. A container's
/// context is returned exactly as it came.
fn tailer_record_context(
    launcher: Option<darkmux_flow::payload::RecordContext>,
    seen: &str,
) -> Option<darkmux_flow::payload::RecordContext> {
    let Some(root) = crate::findings::host_root(Some(seen)) else { return launcher };
    let mut context = launcher.unwrap_or_default();
    if context.root.is_none() {
        context.root = Some(root.to_string());
    }
    Some(context)
}

fn spawn_observers(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    run: &ContainerRun,
    launched: &LaunchedContainer,
    local_stop: &DispatchStop,
) -> Result<(ObserverGuards, ContainerThreads)> {
    let ContainerRun { brain, model, resolved_profile, host_out, unmanaged_endpoint_raw_label, workspace, image, .. } = run;
    // (#3112 review) Where this run's sandbox sees its workspace.
    let workspace_seen = match image.host_runtime {
        // The sandbox this dispatch was spawned in, as its kills use.
        Some(_) => darkmux_sandbox::seen_at(Some(launched.sandbox.backend), workspace, "/workspace"),
        None => "/workspace".to_string(),
    };
    let LaunchedContainer { sandbox, compaction, utility_model, unmanaged_compactor, .. } = launched;
    let limits_pm = brain.limits_pm();
    let session = &opts.session;
    let phase_id = &opts.phase_id;
    // (#1483) The mission-graph step this dispatch runs as (when it's a
    // graph step). Stamped onto every live per-event flow record's payload
    // so the viewer attributes the turn/tool/token climb to the seat card
    // even when `session_id` isn't the `step-<id>` default (coder-phase's
    // shared `mission-run-<…>` session). `None` for a non-graph dispatch.
    let step_id = &opts.step_id;

    // 7. Live trajectory tailer (#231). Background thread polls
    //    `<host_out>/.darkmux-runtime/trajectory.jsonl` every 250ms while
    //    the container runs; emits flow records in real time:
    //
    //      - `model.completed`  → `dispatch.turn`
    //      - `tool.completed`   → `dispatch.tool`
    //      - `compaction`       → `dispatch.compaction`
    //      - `model.reasoning`  → `dispatch.reasoning` (with S6 size cap)
    //      - `model.partial`    → `dispatch.turn.heartbeat` (rate-limited)
    //
    //    Best-effort: read failures are non-fatal (flow records are
    //    observability, not correctness). After the container exits, the
    //    main thread signals stop; the tailer does one final flush pass
    //    so straggler lines written between the last poll and exit are
    //    not lost.
    // (#457) Inactivity deadline shared between the trajectory tailer
    // (writes — resets on compaction events) and the watchdog (reads —
    // fires when now > deadline). `Mutex<Instant>` is the simplest
    // primitive for this 2-thread / low-contention case (compaction
    // fires every few minutes; watchdog polls every 500ms).
    //
    // Initialized to `now + inactivity_secs`; first compaction event
    // resets it forward. A dispatch that never compacts hits the
    // initial deadline. A dispatch making compactions every ~5-10 min
    // stays alive indefinitely (bounded by the other runtime caps).
    // (#2480) Host-side watchdog deadline — reuses the SAME resolved value
    // forwarded into the container (`DockerRunConfig.
    // inactivity_timeout_seconds`) rather than re-resolving, so both sides
    // can't disagree about the budget when `--timeout` overrides it.
    // (#2479 audit) `Instant`, deliberately, not a bug: this deadline
    // meters the DISPATCH'S OWN PROOF-OF-WORK, not wall-clock elapsed
    // time. If the host machine sleeps mid-dispatch, the container's
    // Docker Desktop VM suspends with it — nothing runs, so nothing SHOULD
    // count against the budget, exactly the "process activity" bucket
    // from the #2479 audit (same shape as the acp idle-exit fix, #1781: a
    // process that was not running is not idle either). Converting this
    // to wall clock would fire the watchdog on a healthy dispatch the
    // instant the operator's laptop woke up from an afternoon nap.
    let inactivity_secs = launched.inactivity_timeout_seconds;
    let inactivity_deadline = Arc::new(Mutex::new(inactivity_deadline_after(inactivity_secs, Duration::ZERO)));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let compaction_threshold = effective_compaction_threshold(compaction);
    // (#2234) `_tailer_stop_guard` is armed the moment `spawn_guarded_tailer`
    // is called — see that function's own doc, and `StopFlagGuard`'s. Held
    // to the natural end of the run (never explicitly dropped
    // early), so it backstops every panic between here and the run's
    // return, including every line after the tailer thread itself is
    // spawned.
    let (_tailer_stop_guard, tailer_handle) = spawn_guarded_tailer(
        &stop_flag,
        // (#out-of-band) The trajectory now lands in the out-dir, not the
        // workspace. The tailer reads from there.
        host_out.clone(),
        session.clone(),
        execution.clone(),
        opts.role_id.clone(),
        model.clone(),
        // (#2265) The profile this dispatch resolved to, so a mod it proposes
        // names it in `proposer`.
        Some(resolved_profile.clone()),
        // (#2265, 5.0) The unit's planned spans, for findings only.
        opts.finding_sites.clone(),
        phase_id.clone(),
        step_id.clone(),
        Arc::clone(&inactivity_deadline),
        inactivity_secs,
        compaction_threshold,
        // (#2794) The utility model that performs compaction, so its records
        // name it rather than the specialist this dispatch is for.
        compaction.compactor_model.clone(),
        tailer_record_context(opts.record_context.clone(), &workspace_seen),
        // (#2902 step 1a) The endpoint fact on every per-turn usage record:
        // the hosted label when the brain is endpoint-staffed, else the
        // resolved LMStudio base (host-side form; see `usage::lmstudio_endpoint`).
        Some(unmanaged_endpoint_raw_label.clone().unwrap_or_else(|| {
            crate::usage::lmstudio_endpoint(opts.model_base_url_override.as_deref())
        })),
        // (#2902 step 5) The `endpoints` id a hosted brain's turns go
        // through, stamped on each turn's usage record so the endpoint's
        // window budget sums them.
        tailer_endpoint_id(limits_pm),
        dispatch_cap_for(limits_pm)?,
        // (#2902 step 1b) The compactor's endpoint: the LMStudio base, hosted
        // brain or not (the runtime never routes the compactor through the
        // hosted BRAIN's URL; `runtime/src/main.rs`, #1187), or (#3207) the
        // utility binding's own unmanaged endpoint.
        Some(compactor_endpoint_for(compaction, unmanaged_compactor.as_ref(), opts.model_base_url_override.as_deref())),
        // (#2928) The live channel, unless this dispatch opted out (the lab).
        live_sender_for(opts.live_channel),
        local_stop.clone(),
    );

    // (#363, then #457) Inactivity watchdog. Phase B dogfood (Beat 39,
    // 2026-05-25) surfaced: thinking-mode models can hang intra-turn
    // for arbitrary wall-clock with the agent loop's MAX_TURNS cap
    // never firing. Beat 53b (2026-05-28) surfaced: an absolute
    // wall-clock deadline kills dispatches making observable progress
    // (88 passing tests written by the model, killed mid-iteration at
    // 600s). #457 reframed: trust progress signals — the deadline
    // resets each time a compaction event fires (compactor model
    // ran, primary accepted new state, dispatch is alive).
    //
    // The watchdog runs `docker kill <name>` when the *current*
    // inactivity deadline passes; the container dies with SIGKILL
    // (exit 137); the main thread's `wait_with_output()` returns;
    // the harness detects the timeout via the watchdog's atomic flag
    // + the 137 exit code and surfaces a structured
    // `dispatch.timeout` failure rather than letting the dispatch
    // hang forever.
    let timeout_fired = Arc::new(AtomicBool::new(false));
    let watchdog_done = Arc::new(AtomicBool::new(false));
    // (#2641 follow-up review, MUST FIX 2) Deliberately a SEPARATE flag from
    // `watchdog_done` — see `run_watchdog`'s own doc for the full trade this
    // resolves. In one sentence: `watchdog_done` means "the main thread
    // proved the wait is over, skip the kill", which a panic never proves,
    // so guarding it (the #2234-follow-up shape this replaces) silently
    // traded away the only persistent, retrying, probe-confirmed kill on
    // the unwind path for `ContainerKillGuard`'s single fire-and-forget
    // `docker kill`. `watchdog_abandoned` means "the main thread is GONE
    // (panicked) — stop waiting on the deadline and kill now"; it can only
    // ever ADD urgency, never suppress a kill.
    let watchdog_abandoned = local_stop.watchdog_handoff();
    // (#2232) What the persistent kill established, as a `KillDisposition`
    // code. Read once, after the wait, to decide what the timeout marker may
    // claim — only `Confirmed` licenses "was killed by the watchdog".
    //
    // Initialized to `Unconfirmed`, not `Confirmed`: the read is gated
    // on `timeout_fired`, so today the watchdog has always stored a real
    // disposition before anything looks — but a watchdog that panicked
    // between setting that flag and reaching its store would leave the
    // initial value standing, and the initial value must not be the one that
    // claims a kill. Fails closed for free. (#2232, round 3)
    let kill_disposition = Arc::new(AtomicU8::new(KillDisposition::Unconfirmed.code()));
    // (#2641 follow-up review, MUST FIX 1) Construct the watchdog's
    // panic-safe `StopFlagGuard` AND spawn the real `run_watchdog` thread
    // together, as ONE function — same shape as `spawn_guarded_tailer`
    // (see that function's own doc for why: a test calling THIS exact
    // function proves `dispatch()`'s own wiring, not just Drop semantics on
    // a hand-rolled guard). See
    // `spawn_guarded_watchdog_wiring_survives_a_real_thread_spawn` for the
    // red-prove.
    let (_watchdog_abandon_guard, watchdog_handle) = spawn_guarded_watchdog(
        &watchdog_abandoned,
        sandbox.clone(),
        Arc::clone(&inactivity_deadline),
        Arc::clone(&watchdog_done),
        Arc::clone(&timeout_fired),
        Arc::clone(&kill_disposition),
        inactivity_secs,
    );

    // (#557 slice 4 · #1064) Always-on lms + host-load telemetry sampler.
    // Mirrors the tailer/watchdog lifecycle: a background thread that
    // loops until `sampler_stop` is set (after `wait_with_output()`
    // returns) + a best-effort `.join()`. Per `TELEMETRY_SAMPLE_INTERVAL`
    // it samples two surfaces and forwards each into the one flow stream
    // as a `category=telemetry` record:
    //   - `source=lms`     → load/unload deltas of the LMStudio loaded set
    //   - `source=process` → HOST system load: CPU% (top), RAM used%
    //                        (vm_stat + hw.memsize), GPU util% (ioreg). The
    //                        container is NOT sampled — inference runs in
    //                        LMStudio, off-container, so container CPU read ~0
    //                        and answered the wrong question (#814/#1064).
    // ALWAYS-ON (not `--instrument`-gated). Best-effort throughout: a failed
    // `list_loaded` / host read / record never panics or aborts the dispatch —
    // it's additive observability, so starting/stopping it is non-load-bearing.
    let sampler_stop = Arc::new(AtomicBool::new(false));
    // (#2641 follow-up review, MUST FIX 1) Construct the sampler's
    // panic-safe `StopFlagGuard` AND spawn the real `run_telemetry_sampler`
    // thread together, as ONE function — same shape as `spawn_guarded_tailer`
    // (see that function's own doc for why: a test calling THIS exact
    // function proves `dispatch()`'s own wiring, not just Drop semantics on
    // a hand-rolled guard). This one is strictly worse than the tailer's
    // original gap: left unguarded on a panic, the sampler keeps shelling
    // out to enumerate loaded models + running the host probe, emitting
    // `category=telemetry` flow records stamped with the DEAD dispatch's
    // session/role/mission, and running the thermal governor (which can
    // write `pace.json` or a crawl mission's STOP file) every
    // `TELEMETRY_SAMPLE_INTERVAL` (2s) forever, in any process that
    // survives the panic — polluting the flow stream for a session the
    // viewer already shows as errored, and able to halt an unrelated live
    // crawl. See `spawn_guarded_sampler_wiring_survives_a_real_thread_spawn`
    // for the red-prove.
    let (_sampler_stop_guard, sampler_handle) = spawn_guarded_sampler(
        &sampler_stop,
        opts.role_id.clone(),
        session.clone(),
        execution.clone(),
        model.clone(),
        // (#1934) This dispatch's own declared compactor/utility model ids,
        // resolved earlier in this same run — threaded through so the
        // sampler can tag each `telemetry.lms` load with the SEAT it
        // belongs to (`role_for_load`), rather than leaving the viewer to
        // guess from a bare model id which load was the primary and which
        // was staffing the compactor/utility exactly as declared.
        compaction.compactor_model.clone(),
        utility_model.clone(),
        phase_id.clone(),
        // (#2110/#2109) The thermal governor/breaker rides this same
        // sampler thread — it already reads `probe.sample().thermal` every
        // tick, so no separate poller is needed. `host_out` is where the
        // pace file lives (`<host_out>/pace.json`, mounted at
        // `/darkmux-out`); `record_context` is how the breaker finds a
        // crawl mission's `STOP` file, when this dispatch is a crawl unit.
        host_out.clone(),
        opts.record_context.clone(),
        crate::thermal_governor::ThermalGovernorConfig::from_env()?,
        // (#2902 step 5) The in-run half of an agentic-remote brain's
        // endpoint budget (the pre-start half ran before `dispatch start`).
        pacer_for(limits_pm, opts.config_path.as_deref())?,
        local_stop.clone(),
        registry_polls_lmstudio(opts.config_path.as_deref()),
    );
    Ok((
        ObserverGuards { _sampler_stop_guard, _watchdog_abandon_guard, _tailer_stop_guard },
        ContainerThreads {
            stop_flag,
            tailer_handle,
            timeout_fired,
            watchdog_done,
            kill_disposition,
            watchdog_handle,
            sampler_stop,
            sampler_handle,
        },
    ))
}

/// (#2642) External, whole-`dispatch()`-level panic-injection hook for
/// the process-survives thread-leak proof in
/// `tests/dispatch_panic_thread_leak_proof.rs`. Gated on an env var so
/// it is cold on every real operator dispatch — nobody sets this var
/// by accident, the name says exactly what it does — but it is REAL,
/// unconditional production code, not `#[cfg(test)]`: that integration
/// test links this crate as an ordinary library dependency, which
/// Cargo builds WITHOUT `cfg(test)` set, so a `#[cfg(test)]`-gated
/// branch here would simply not exist in the binary the test actually
/// calls into and would prove nothing.
///
/// Called at one point deliberately, not earlier and not later: every one of
/// the three panic-safe `StopFlagGuard`s (`_tailer_stop_guard`,
/// `_watchdog_abandon_guard`, `_sampler_stop_guard`) is armed and its
/// real spawned thread is genuinely running by then — panicking
/// before any of them exist would prove nothing about guard behavior
/// (no guard exists yet to catch it) — and NONE of `dispatch()`'s own
/// explicit stop-and-join calls (after the `wait_with_output()`)
/// have run yet — panicking after one of those would only
/// re-prove what the per-guard wiring tests in
/// `dispatch_internal_tests.rs` already prove one function-call deep,
/// not the whole-process property #2642 actually asks for.
fn panic_after_guard_spawn_if_asked() {
    if std::env::var_os("DARKMUX_TEST_PANIC_AFTER_GUARD_SPAWN").is_some() {
        panic!(
            "darkmux: #2642 test-injected panic between guard spawn and \
             dispatch()'s own stop-and-join calls"
        );
    }
}

/// (#638) The container has exited — the session is no longer running.
/// Stop the liveness heartbeat and DELete its key so the live view drops
/// the session immediately, before the terminal record (which then renders
/// it terminal). A crash that bypassed this path leaves the key to age out
/// via TTL instead.
fn stop_session_emitter(session_emitter: Option<darkmux_flow::session_presence::SessionEmitter>) {
    if let Some(em) = session_emitter {
        em.stop();
    }
}

/// What a container that exited on its own left behind, once every thread
/// watching it is stopped and joined.
struct ContainerOutcome {
    wall_ms: u64,
    exit_code: i32,
    stdout: String,
    stderr: String,
    trajectory_summary: TrajectorySummary,
    host_stats: HostStats,
    host_extras: HostExtras,
    thermal_ladder_summary: Option<crate::thermal_governor::ThermalLadderSummary>,
}

/// After a natural exit: stop and join the watchdog, then the sampler, stop
/// the heartbeat, read the container's output, then stop and join the
/// tailer for its final flush.
fn collect_container_outcome(
    threads: ContainerThreads,
    session_emitter: Option<darkmux_flow::session_presence::SessionEmitter>,
    output: std::process::Output,
    dispatch_start_instant: Instant,
    host_out: &Path,
    sandbox: &darkmux_sandbox::SandboxHandle,
    inactivity: (u64, InactivityBudgetSource),
) -> ContainerOutcome {
    let (inactivity_secs, inactivity_timeout_seconds_source) = inactivity;
    let ContainerThreads {
        stop_flag,
        tailer_handle,
        timeout_fired,
        watchdog_done,
        kill_disposition,
        watchdog_handle,
        sampler_stop,
        sampler_handle,
    } = threads;
    // Tell the watchdog we're done so it doesn't fire spuriously after
    // a natural exit. Best-effort join (it's a kill-only thread —
    // panic-resilience isn't load-bearing).
    watchdog_done.store(true, Ordering::SeqCst);
    let _ = watchdog_handle.join();

    // (#557 slice 4) Stop the telemetry sampler now the container has
    // exited — the container's gone, so `docker stats` would just churn
    // and the loaded-model set is whatever it settled on. Mirrors the
    // tailer's stop-then-join; best-effort (observability path, so a
    // panicked sampler thread degrades to "no more samples", not a
    // failed dispatch).
    sampler_stop.store(true, Ordering::SeqCst);
    // (#2774 review C3) A PANICKED sampler yields `None` for the ladder,
    // not a zeroed summary. `0 episodes / 0 ms` is not a possible live
    // reading (the delay is never below the configured base), so writing
    // zeros here would be indistinguishable from "this run was never
    // throttled" — the same reason every sibling field in `host_window`
    // is already `Option`.
    let (host_stats, host_extras, thermal_ladder_summary) = join_sampler(sampler_handle, sampler_join_bound());

    stop_session_emitter(session_emitter);

    let wall_ms = dispatch_start_instant.elapsed().as_millis() as u64;
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    // (#1955) Translate container paths to host paths at the seam.
    //
    // The runtime reports `trajectory_path` as it sees it —
    // `/darkmux-out/.darkmux-runtime/trajectory.jsonl` — which is CORRECT
    // inside the container and meaningless to the caller that receives this
    // envelope. Nothing translated it, so the envelope's only drill-down
    // affordance pointed at a path that does not exist on the host. A caller
    // wanting the trajectory had to scrape the host out-dir out of a prose
    // stderr line instead, which is exactly what darkmux's own orchestrator
    // was doing — silently, without reporting the defect.
    //
    // Both sides were individually right, which is why unit tests on either
    // side pass: the runtime's own test asserts the container path and is
    // correct to. Translation belongs to whoever owns the boundary, and the
    // host is the only party that knows both views.
    let stdout = rewrite_container_paths_for_host(stdout, host_out);
    let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    // (#363) If the watchdog fired, prepend a structured timeout
    // marker to stderr so the lab harness can detect + surface the
    // timeout. The container died via SIGKILL (exit ~137); without
    // this marker the harness would just see "non-zero exit" with no
    // diagnostic detail about why.
    if timeout_fired.load(Ordering::SeqCst) {
        // (#2232) The watchdog thread is already joined by this point (the
        // paths that reach here all `watchdog_done.store` + `join()` above),
        // so `kill_disposition` is final — and it decides whether this text
        // may claim the container was killed.
        stderr = inactivity_timeout_stderr(
            sandbox,
            inactivity_secs,
            // (#2480 review, finding 5) The SAME resolved pair the container
            // and the watchdog ran on — so the remedy sentence names the knob
            // that actually produced `inactivity_secs`.
            inactivity_timeout_seconds_source,
            KillDisposition::from_code(kill_disposition.load(Ordering::SeqCst)),
            &stderr,
        );
    }

    // Signal the tailer to do its final flush + return. join() can
    // theoretically panic if the tailer thread panicked; degrade to a
    // default summary rather than failing the dispatch over a
    // best-effort observability path.
    stop_flag.store(true, Ordering::SeqCst);
    let trajectory_summary = tailer_handle
        .join()
        .unwrap_or_else(|_| TrajectorySummary::default());
    ContainerOutcome {
        wall_ms,
        exit_code,
        stdout,
        stderr,
        trajectory_summary,
        host_stats,
        host_extras,
        thermal_ladder_summary,
    }
}

/// The clean end of a container run: enrich the envelope, write the
/// terminal record through the bookend guard, keep the workspace, complete
/// the execution, and emit the runtime-turns telemetry.
fn close_container_run(
    opts: &DispatchOpts,
    execution: &ExecutionId,
    run: &mut ContainerRun,
    bookend: &mut DispatchBookendGuard<'_>,
    outcome: ContainerOutcome,
    workspace: Option<crate::workspace_changes::EnvelopeWorkspaceChanges>,
) -> Result<DispatchResult> {
    let ContainerOutcome {
        wall_ms,
        exit_code,
        stdout,
        stderr,
        trajectory_summary,
        host_stats,
        host_extras,
        thermal_ladder_summary,
    } = outcome;
    let session = &opts.session;
    let phase_id = &opts.phase_id;
    let model = &run.model;
    let host_out = &run.host_out;
    // (#1955) The envelope is the orchestrator's only surface, so the
    // reduction lands here — after the tailer has finished and its
    // observations are final.
    let bounds = resolved_runtime_bounds(run.brain.agentic_pm.is_some(), opts.max_turns_override, opts.timeout_override_seconds)?;
    warn_on_channel_markup(&container_reply(opts.json, &stdout), model);
    let stdout = runtime_stdout_for_caller(opts.json, stdout, |stdout| {
        enrich_envelope_with_summary(
            stdout,
            model,
            &trajectory_summary,
            &host_stats,
            &host_extras,
            host_out,
            bounds,
            thermal_ladder_summary,
            workspace.clone(),
        )
    });

    // 8. Emit dispatch.complete flow record with summary metadata.
    // (#2111 review finding) Built by a standalone, pure function —
    // `build_dispatch_complete_payload` — rather than inline here, so
    // `host_window` (and every other field) is independently testable
    // without spinning a real container. Deleting the call to it, or
    // deleting `host_window` from inside it, now turns a UNIT test red;
    // before this extraction the insert lived inline in `dispatch()` and
    // only the ENVELOPE path (`enrich_envelope_with_summary`) had test
    // coverage — a deleted flow-record insert left the suite green.
    let dispatch_complete_payload = build_dispatch_complete_payload(
        wall_ms,
        &stdout,
        &stderr,
        exit_code,
        &trajectory_summary,
        run.unmanaged_endpoint_raw_label.as_deref(),
        &host_stats,
        &host_extras,
        opts.resume_from.as_deref(),
        thermal_ladder_summary,
        workspace.map(|w| w.summary),
    );
    let (mut dispatch_complete_payload, level) = terminal_payload(exit_code, dispatch_complete_payload);
    // (#1959) Same provenance merge as `dispatch_start_payload`.
    merge_record_context(&mut dispatch_complete_payload, &opts.record_context);
    // (#717, #1230 Packet 0) Emit the terminal record through the bookend
    // guard's `close()` — this both writes the record and disarms the
    // guard, so it never emits a second terminal on the function's normal
    // return (clean complete, or the container-ran-but-failed
    // `dispatch.error` are both covered the same way).
    bookend.close(crate::dispatch::build_dispatch_record(
        level,
        &opts.role_id,
        session,
        execution,
        Some(model),
        phase_id.as_deref(),
        dispatch_complete_payload,
    ));
    // (#888) The container ran to its terminal record — retain the auto
    // workspace for inspection (status quo). Only error/panic exits BEFORE
    // this point reclaim it.
    run.workspace_cleanup.disarm();
    // A clean exit completes the execution: a resume of this out-dir, or of
    // the one this resumed, is refused from here on.
    complete_execution_on_success(exit_code, host_out, opts.resume_from.as_deref());

    // (#557 slice 2) Per-dispatch runtime-turns telemetry. A telemetry
    // sibling of the dispatch.complete record above carrying just the
    // turn count under `category=telemetry, source=runtime` so the
    // observability viewer can render runtime-turns without parsing the
    // Work-category complete payload.
    let _ = darkmux_flow::record(crate::dispatch::build_telemetry_record(
        darkmux_flow::Level::Info,
        darkmux_flow::FlowSource::Runtime,
        &opts.role_id,
        session,
        execution,
        Some(model),
        phase_id.as_deref(),
        darkmux_flow::Payload::TelemetryRuntime(TelemetryRuntimePayload {
            turns: trajectory_summary.fold.turns() as u64,
            step_id: None,
            context: None,
        }),
    ));

    // (#795) NO at-complete `telemetry.tokens` aggregate here. The tailer
    // emits one `telemetry.tokens` record PER TURN as `model.completed`
    // events land (see `handle_event`), and the savings view SUMS records
    // — re-emitting the dispatch totals at exit would double-count every
    // token. The per-dispatch totals still live on the dispatch.complete
    // payload above for drill-down (the viewer deliberately does not sum
    // that family). #782 originally emitted the aggregate here.

    Ok(DispatchResult {
        exit_code,
        stdout,
        stderr,
        session_id: session.clone(),
        execution: Some(execution.clone()),
        // Host path where the runtime's `.darkmux-runtime/` bookkeeping
        // landed (mounted at `/darkmux-out` in the container). Callers
        // that keep the run's artifacts (coding_task) copy them out of it
        // with the contained copier; counts come from `trajectory` below.
        out_dir: Some(host_out.clone()),
        trajectory: Some(trajectory_summary.fold),
    })
}

/// (#1955) Rewrite the runtime's container-view paths in a JSON envelope to
/// the host paths the caller can actually open.
///
/// Deliberately narrow: it only touches a `trajectory_path` that begins with
/// the container mount point, and only when stdout parses as a JSON object.
/// Non-JSON stdout (the non-`--json` text path) is returned untouched, and a
/// path that is already host-shaped is left alone — so this is a no-op on
/// every shape except the one that is broken.
fn rewrite_container_paths_for_host(stdout: String, host_out: &std::path::Path) -> String {
    const CONTAINER_OUT: &str = "/darkmux-out";
    let trimmed = stdout.trim();
    if !trimmed.starts_with('{') {
        return stdout;
    }
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return stdout;
    };
    let Some(obj) = v.as_object_mut() else {
        return stdout;
    };
    let Some(p) = obj.get("trajectory_path").and_then(|p| p.as_str()) else {
        return stdout;
    };
    let Some(rel) = p.strip_prefix(CONTAINER_OUT) else {
        return stdout;
    };
    let host = host_out.join(rel.trim_start_matches('/'));
    obj.insert(
        "trajectory_path".into(),
        serde_json::Value::String(host.display().to_string()),
    );
    serde_json::to_string(&v).unwrap_or(stdout)
}

/// (#204/#1126/#1127/#2094/#2165, MUST FIX 3) The core of `dispatch_start_
/// payload` — extracted from `dispatch()`'s inline `json!` literal into a
/// pure function so its shape (in particular the `"bounds"` key #2165
/// added) can be pinned by a fast unit test instead of relying solely on
/// the Docker-gated `mock_dispatch_proof.rs` E2E harness, which is
/// `#[ignore]`d by default and was the ONLY thing that would have caught a
/// dropped or misspelled `"bounds"` key here.
///
/// `dispatch()` layers `endpoint` (#1187 follow-up) and the #1959
/// `record_context` merge on AFTER calling this — both need data (the
/// agentic-remote endpoint label, the crawl launcher's provenance) this fn
/// deliberately doesn't take, keeping the seam narrow and cheap to
/// construct in a test.
// One record's worth of fields, each one a distinct thing the record must
// carry; grouping them into a struct would only move the same list one line up.
#[allow(clippy::too_many_arguments)]
fn dispatch_start_payload(
    image: &str,
    message: &str,
    system_prompt: &str,
    workspace: &std::path::Path,
    is_agentic_remote: bool,
    max_turns_override: Option<u32>,
    timeout_override_seconds: Option<u32>,
    tools_requested: Option<&[String]>,
    brief_refs: &[crate::brief_refs::BriefRef],
    provenance: &crate::role_inputs::PromptProvenance,
) -> Result<DispatchStartPayload, darkmux_types::config_enum::BadEnumValue> {
    let mut payload = DispatchStartPayload {
        // (#1126) The resolved runtime image (operator `--image` or the default
        // darkmux image) — the environment the coder ran in. The viewer's run
        // brief + recent-runs rail read `payload.image`; it was a dead
        // reference until now (no path emitted it).
        image: Some(image.to_string()),
        // (#2268) The tool names this dispatch REQUESTED of the runtime
        // (`--allowed-tools`, from the role's palette); absent when the role
        // declares no palette and the runtime's full catalog applies. The
        // runtime records what it ADVERTISED on its trajectory `dispatch.start`;
        // a gap between the two is the class that hid `create_finding`.
        tools_requested: tools_requested.map(<[String]>::to_vec),
        // (#2295) The darkmux records `dispatch --finding <key>` / `--mod
        // <key>` appended to the brief, as `{kind, key}` pairs. Always
        // present, EMPTY on every other dispatch — an absent key would be
        // indistinguishable from a record written before the field existed.
        // `prompt` below is capped; a key is the address its store answers to,
        // so it is its own field.
        brief_refs: Some(brief_refs.to_vec()),
        prompt_chars: Some(message.chars().count() as u64),
        // (#1127) The dispatch prompt text (capped) — run context the viewer
        // renders collapsed. prompt_chars carries the full length.
        prompt: Some(crate::dispatch::capped_prompt(message)),
        system_chars: Some(system_prompt.chars().count() as u64),
        workspace: Some(workspace.display().to_string()),
        // (#2094) The resolved inter-turn rest this dispatch forwards into
        // the container — recorded up front so a rested run's wall clock
        // is never misread as a slow model without the knob that caused it.
        // (#2094 finding 4) Stamped `0` for an agentic-REMOTE dispatch via
        // `effective_turn_delay_ms` — mirrors the same forced override on
        // `DockerRunConfig.turn_delay_ms`, so the flow record never claims
        // a rest a remote endpoint never actually takes.
        turn_delay_ms: Some(effective_turn_delay_ms(
            darkmux_types::config_access::turn_delay_ms(),
            is_agentic_remote,
        )),
        // (#2165) The resolved runtime knobs WITH provenance — "the operator
        // never has to wonder where a decision came from" applied to the
        // runtime's own bounds. Same block rides on the envelope (see
        // `enrich_envelope_with_summary`) — one producer, so a remote
        // reader watching the flow stream and an operator reading the
        // finished envelope can't disagree about what governed this run.
        bounds: Some(resolved_runtime_bounds(is_agentic_remote, max_turns_override, timeout_override_seconds)?),
        // (#2887 N2) The flow schema this run's own records were written
        // against, from the ONE constant every writer shares
        // (`darkmux_flow::FLOW_SCHEMA_VERSION`). Additive — see that
        // constant's own version-history comment for the full rationale —
        // stamped so a CONSUMER can tell "this run's records genuinely
        // predate a forwarder fix" from "this run has no findings" without
        // guessing. The concrete case: the degeneracy gate's own findings
        // (#2887) only started reaching the flow stream at 1.56.0 — a run
        // recorded before that has real trajectory evidence the OLD
        // forwarder simply dropped, and its `dispatch.start` record is the
        // one place that can say so, since the gap is everywhere ELSE by
        // definition (no `telemetry.detector` record for it exists to
        // carry a schema stamp of its own).
        flow_schema: Some(darkmux_flow::FLOW_SCHEMA_VERSION.to_string()),
        ..Default::default()
    };
    // (#3363) Beside `system_chars`, from the same assembled prompt: its
    // SHA-256, the additions that applied, and a lab dispatch's role block.
    crate::role_inputs::stamp_prompt_inputs(&mut payload, system_prompt, provenance);
    Ok(payload)
}

/// (#2165) The dispatch's resolved runtime bounds, WITH provenance, exactly
/// as `darkmux_types::config_access` resolved them for THIS dispatch. Shared
/// by `dispatch_start_payload["bounds"]` (emitted before the container
/// spawns) and the envelope's own `bounds` block (`enrich_envelope_with_
/// summary`, emitted after it exits) — one producer, so the two can't
/// independently drift on what "the resolved knobs" means.
///
/// Absent optional knobs (`max_turns`/`max_tokens`, uncapped by default)
/// stamp `value: null, source: "built-in"` rather than being omitted — an
/// operator scanning the block for what bounded a run should never have to
/// distinguish "not measured" from "not configured".
///
/// `is_agentic_remote` decides `turn_delay_ms`'s own shape: the rest exists
/// for GPU thermal/power relief between LOCAL inference bursts, so an
/// agentic-REMOTE dispatch (`agentic_pm.is_some()` at the call site) forces
/// it to `0` regardless of what the operator configured — the SAME override
/// `effective_turn_delay_ms` applies to `DockerRunConfig.turn_delay_ms` and
/// the top-level `dispatch_start_payload["turn_delay_ms"]` stamp. Pairing
/// the FORCED `0` with the CONFIGURED value's source tier was decorative
/// (MUST FIX 2, merge-gate review of #2165): an agentic-remote dispatch with
/// `config.runtime.turn_delay_ms: 5000` rendered `{"value": 0, "source":
/// "config"}` — a source that resolved a DIFFERENT number than the one
/// shown. When forced, `source` becomes the literal `"forced-agentic-
/// remote"` tier (not one of the three tiers `config_access::Source`
/// otherwise resolves — this row's actual provenance is "the override",
/// not "wherever `turn_delay_ms` itself resolved from"), and `configured_
/// value` carries what the operator's own knob resolved to (with ITS real
/// source, nested) so the row stays self-explaining instead of just going
/// silent about the configured value.
fn resolved_runtime_bounds(
    is_agentic_remote: bool,
    max_turns_override: Option<u32>,
    timeout_override_seconds: Option<u32>,
) -> Result<RuntimeBounds, darkmux_types::config_enum::BadEnumValue> {
    let vs = |value: Option<KnobValue>, source: darkmux_types::config_access::Source| {
        Knob::new(value, source.into())
    };
    let (max_tokens_per_call, s_mtpc) = darkmux_types::config_access::max_tokens_per_call_with_source();
    let (reasoning_checkpoint_interval_tokens, s_rci) =
        darkmux_types::config_access::reasoning_checkpoint_interval_tokens_with_source();
    let (inactivity_timeout_seconds, s_inact) =
        darkmux_types::config_access::inactivity_timeout_seconds_with_source();
    let (max_turns, s_turns) = darkmux_types::config_access::max_turns_with_source();
    let (max_tokens, s_tokens) = darkmux_types::config_access::max_tokens_with_source();
    let (configured_turn_delay_ms, s_delay) = darkmux_types::config_access::turn_delay_ms_with_source();
    let (feedback_injection, s_fi) = darkmux_types::config_access::feedback_injection_with_source();
    let turn_delay_block = if is_agentic_remote {
        Knob {
            value: Some(effective_turn_delay_ms(configured_turn_delay_ms, true).into()),
            source: KnobSource::ForcedAgenticRemote,
            configured_value: Some(Box::new(vs(Some(configured_turn_delay_ms.into()), s_delay))),
        }
    } else {
        vs(Some(configured_turn_delay_ms.into()), s_delay)
    };
    // (#2193) Same operator-wins precedence as `effective_max_turns` — kept
    // as a SEPARATE computation (not calling that fn) because this one also
    // has to report the WINNING source, including the `launcher` tier
    // `config_access::Source` itself doesn't know about (the crawl
    // launcher's per-unit derived ceiling, not env/config/built-in).
    let max_turns_block = if s_turns != darkmux_types::config_access::Source::BuiltIn {
        vs(max_turns.map(Into::into), s_turns)
    } else if let Some(n) = max_turns_override {
        Knob::new(Some(n.into()), KnobSource::Launcher)
    } else {
        vs(max_turns.map(Into::into), s_turns)
    };
    // (#2480) Opposite precedence from `max_turns_block` above, on purpose
    // — see `effective_inactivity_timeout_seconds`'s doc for why an
    // explicit `--timeout` wins outright rather than only filling a gap.
    // Named with its own `cli` tier (not `Source::Env`) for the SAME reason
    // `max_turns_block` names `launcher`: this block is operator-facing, so
    // it names the real provenance rather than borrowing the nearest enum
    // variant.
    // (#2947) Fallible, never a fallback: a bad policy is refused at the
    // dispatch preflight before this runs, and if it somehow is not, the
    // stamp errors rather than claiming a regime nobody wrote.
    let (dg_policy, dg_source) =
        darkmux_types::config_access::detection_degeneracy_policy_with_source()?;
    // (run-page rest-reason cards) Thermal/battery pacing enablement, so a
    // SYSTEM-section card can tell "armed and never fired" (0 rests, still
    // shown) from "not configured for this dispatch" (no card at all).
    // Neither knob is gated by `is_agentic_remote` — unlike `turn_delay_ms`
    // above, the thermal/battery governors ride the always-on host sampler
    // for every container-backed dispatch (`spawn_guarded_sampler`), local
    // brain or remote-endpoint brain alike, so there is no local/endpoint
    // override to mirror here.
    let (thermal_pacing_enabled, s_thermal) = darkmux_types::config_access::thermal_enabled_with_source();
    let (battery_pause_enabled, s_batt_en) =
        darkmux_types::config_access::power_pause_running_below_min_with_source();
    let (battery_pause_floor_pct, s_batt_floor) =
        darkmux_types::config_access::power_min_battery_pct_with_source();
    let inactivity_timeout_block = match timeout_override_seconds {
        Some(n) => Knob::new(Some(n.into()), KnobSource::Cli),
        None => vs(Some(inactivity_timeout_seconds.into()), s_inact),
    };
    Ok(RuntimeBounds {
        max_tokens_per_call: vs(max_tokens_per_call.map(Into::into), s_mtpc),
        reasoning_checkpoint_interval_tokens: Some(vs(reasoning_checkpoint_interval_tokens.map(Into::into), s_rci)),
        inactivity_timeout_seconds: inactivity_timeout_block,
        max_turns: max_turns_block,
        max_tokens: vs(max_tokens.map(Into::into), s_tokens),
        turn_delay_ms: Some(turn_delay_block),
        feedback_injection: Some(vs(Some(feedback_injection.into()), s_fi)),
        // (#2846) The detection regime the run executed under. Stamped here
        // because a run that cannot say whether its gate was armed is not
        // comparable against one that can — which is exactly what made an
        // earlier engine comparison unreadable.
        detection_degeneracy_policy: Some(Knob::new(Some(dg_policy.as_str().into()), dg_source.into())),
        thermal_pacing_enabled: Some(vs(Some(thermal_pacing_enabled.into()), s_thermal)),
        battery_pause_enabled: Some(vs(Some(battery_pause_enabled.into()), s_batt_en)),
        battery_pause_floor_pct: Some(vs(Some(battery_pause_floor_pct.into()), s_batt_floor)),
    })
}

/// (#2947) One `warn`-policy degeneracy finding: the stderr line and the
/// `dispatch.degeneracy.warning` record payload.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DegeneracyWarning {
    pub line: String,
    pub payload: DispatchDegeneracyWarningPayload,
    /// The turn the finding is in (the event's `seq`), the dedupe key.
    pub turn_seq: Option<u64>,
}

/// (#2947 review C-a) The production warning sink: one line on this
/// process's stderr, styled as a warning.
fn stderr_warning_sink(line: &str) {
    eprintln!("{}", darkmux_types::style::warn(line));
}

/// (#3264) Say so when a reply opens with the model's raw channel markup:
/// the engine did not parse the model's format. The reply is not changed.
fn warn_on_channel_markup(reply: &str, model: &str) {
    if let Some(leak) = crate::channel_markup::leaked(reply) {
        stderr_warning_sink(&crate::channel_markup::warning(&leak, model));
    }
}

/// The header the runtime's text-mode summary puts above the reply.
const FINAL_ASSISTANT_HEADER: &str = "--- final assistant message ---\n";

/// (#3264) The model's reply in a container run's stdout: the envelope's
/// `final_assistant` for a `--json` dispatch; in text mode, what follows the
/// summary's reply header (empty when the run failed and printed none).
fn container_reply(json: bool, stdout: &str) -> String {
    if !json {
        return stdout
            .split_once(FINAL_ASSISTANT_HEADER)
            .map(|(_, reply)| reply.to_string())
            .unwrap_or_default();
    }
    serde_json::from_str::<darkmux_trajectory::RuntimeEnvelope>(stdout.trim())
        .ok()
        .and_then(|e| e.final_assistant)
        .unwrap_or_default()
}

/// (#2947) The warning a checkpoint calls for: its judge `would_conclude`
/// under the `warn` policy. See [`degeneracy_warning`].
pub(crate) fn checkpoint_degeneracy_warning(c: &darkmux_trajectory::Checkpoint) -> Option<DegeneracyWarning> {
    degeneracy_warning(c.policy.as_deref(), c.would_conclude == Some(true), "checkpoint", c.seq, c.tail_ratio)
}

/// (#2947) The warning a stream-gate observation calls for: judged
/// `degenerate` under the `warn` policy. See [`degeneracy_warning`].
pub(crate) fn gate_degeneracy_warning(g: &darkmux_trajectory::GateObservation) -> Option<DegeneracyWarning> {
    degeneracy_warning(g.policy.as_deref(), g.degenerate, "stream_gate", g.seq, g.tail_ratio)
}

/// (#2947) Pure: the warning a finding calls for, or `None`. Only under the
/// `warn` policy (the one the RUNTIME stamped on the event, never the host's
/// current env), and only for a finding. `record` and `conclude` produce
/// none here: `record` is silent by design, and `conclude` already surfaces
/// the conclusion itself.
fn degeneracy_warning(
    policy: Option<&str>,
    found: bool,
    source: &'static str,
    turn: u64,
    ratio: Option<f64>,
) -> Option<DegeneracyWarning> {
    if recorded_policy(policy) != Some(darkmux_types::config::DetectionPolicy::Warn) || !found {
        return None;
    }
    let ratio_text = ratio.map(|r| format!(" (tail_ratio={r:.3})")).unwrap_or_default();
    Some(DegeneracyWarning {
        turn_seq: Some(turn),
        line: format!(
            "darkmux dispatch: warning: turn {turn}: the output is repeating{ratio_text}; not concluded \
             (runtime.detection.degeneracy.policy = warn). Set it to `conclude` to close a repeating thought."
        ),
        payload: DispatchDegeneracyWarningPayload {
            turn_seq: turn,
            source: source.to_string(),
            tail_ratio: ratio,
            policy: "warn".to_string(),
            acted: false,
            step_id: None,
            context: None,
        },
    })
}

/// The runtime's stdout as its [`darkmux_trajectory::RuntimeEnvelope`], or
/// `None` after one line to `warn` saying it did not parse and why.
fn parse_runtime_envelope(stdout: &str, warn: &dyn Fn(&str)) -> Option<darkmux_trajectory::RuntimeEnvelope> {
    match serde_json::from_str(stdout.trim()) {
        Ok(envelope) => Some(envelope),
        Err(e) => {
            warn(&format!(
                "darkmux: the runtime's stdout is not an envelope this darkmux reads ({e}); printing it as the \
                 runtime wrote it, without metrics, detections or bounds"
            ));
            None
        }
    }
}

/// (#3164) What the caller gets from the runtime's stdout. Only a `--json`
/// dispatch asked the runtime for an envelope, so only its stdout is enriched
/// (and warned about when it does not parse); a text-mode dispatch asked for
/// the runtime's human summary and gets it unchanged. Before this, every
/// text-mode dispatch printed "the runtime's stdout is not an envelope" over
/// a summary that was exactly what it asked for.
fn runtime_stdout_for_caller(json: bool, stdout: String, enrich: impl FnOnce(String) -> String) -> String {
    if json {
        enrich(stdout)
    } else {
        stdout
    }
}

/// (#1955) Add the observed summary to a JSON envelope.
///
/// The orchestrator's ONLY surface is this envelope, and it carried none of
/// what darkmux detects — the four detectors write nothing to stdout or
/// stderr, only to a trajectory file in a temp dir. A dispatch that tripped a
/// cycle detector returned an envelope indistinguishable from a clean one.
///
/// Reduced, never streamed: `checkpoints: {total, concluded, min_tail_ratio,
/// mean_tail_ratio}`
/// replaces 65 individual records, because the caller's next action turns on
/// "did it converge", not on each ruling. Same test governs every field here —
/// **would this change what the caller does next?** A field that would not
/// belongs in the trajectory, which `trajectory_path` still points at.
///
/// The `metrics` block is written here too, from the same fold of the
/// trajectory the `dispatch complete` record reads
/// ([`crate::dispatch_envelope::EnvelopeMetrics::of`]):
/// the runtime prints no counts of its own, so there is no second tally to
/// disagree with.
#[allow(clippy::too_many_arguments)]
fn enrich_envelope_with_summary(
    stdout: String,
    model: &str,
    summary: &TrajectorySummary,
    stats: &HostStats,
    extras: &HostExtras,
    out_dir: &std::path::Path,
    // (#2165) The SAME `bounds` block `dispatch_start_payload` carries —
    // built once at the call site (`resolved_runtime_bounds`) so the
    // start record and the finished envelope can't independently drift on
    // what "the resolved knobs" means.
    bounds: RuntimeBounds,
    // (#2774) See `host_window`'s own doc.
    thermal_ladder: Option<crate::thermal_governor::ThermalLadderSummary>,
    // (#3236) What the workspace changed, files listed; `None` when there
    // was no workspace to read.
    workspace_changes: Option<crate::workspace_changes::EnvelopeWorkspaceChanges>,
) -> String {
    // Anything that is not a runtime envelope (plain text, a list, a truncated
    // object) is handed back untouched: the enrichment never invents an
    // envelope around text, and never fails a dispatch over one. It says so on
    // stderr, because the caller is then reading a document with no metrics,
    // detections or bounds.
    let Some(runtime) = parse_runtime_envelope(&stdout, &stderr_warning_sink) else {
        return stdout;
    };
    // The host block is only present when the sampler actually ran: an absent
    // block says "not measured", where a zeroed one would read as "measured,
    // and idle". `host_window` is the flatter summary the `dispatch.complete`
    // flow record carries; see `host_window`'s own doc for why both exist.
    let envelope = crate::dispatch_envelope::DispatchEnvelope {
        runtime,
        metrics: crate::dispatch_envelope::EnvelopeMetrics::of(&summary.fold, model),
        detections: summary.detections.clone(),
        bounds,
        host: crate::dispatch_envelope::EnvelopeHost::of(stats, extras),
        host_window: host_window(stats, extras, thermal_ladder),
        findings: read_findings_summary(out_dir),
        degeneracy_warnings: (summary.degeneracy_warnings > 0).then_some(summary.degeneracy_warnings),
        checkpoints: crate::dispatch_envelope::CheckpointSummary::of(&summary.fold),
        workspace_changes,
    };
    serde_json::to_string(&envelope).unwrap_or(stdout)
}

/// (#2869) Read `<out_dir>/<rel>` as text with the no-follow,
/// regular-file-only reader. The out-dir is mounted read-write into the
/// container, so the model's tools can plant a symlink (or a FIFO, or swap
/// `.darkmux-runtime` for a link to a host directory) at any file the host
/// later reads from it. A refusal is warned on stderr and then treated as
/// absent, which every caller already degrades on; absence stays silent.
pub fn read_out_dir_text(out_dir: &Path, rel: &str) -> Option<String> {
    read_out_dir_text_with(out_dir, rel, &stderr_warning_sink)
}

/// The flow payload for a checkpoint event, `None` when its verdict is one
/// this build does not know (#3035): the payload's verdict is `continue` or
/// `conclude`, and neither may be claimed for a verdict nobody read.
fn checkpoint_payload(c: &darkmux_trajectory::Checkpoint) -> Option<DispatchCheckpointPayload> {
    let verdict = match c.verdict {
        darkmux_trajectory::Verdict::Continue => CheckpointVerdict::Continue,
        darkmux_trajectory::Verdict::Conclude => CheckpointVerdict::Conclude,
        darkmux_trajectory::Verdict::Unknown => return None,
    };
    Some(DispatchCheckpointPayload {
        turn_seq: c.seq,
        checkpoint: c.checkpoint,
        slice_tokens: c.slice_tokens,
        tail_ratio: c.tail_ratio,
        verdict,
        bound: c.bound.as_ref().map(bound_ref),
        policy: c.policy.clone(),
        would_conclude: c.would_conclude,
        step_id: None,
        context: None,
    })
}

/// (#3035) A trajectory header naming a newer data shape than this binary
/// reads: the run keeps going (its events are read leniently, and an
/// unknown one is skipped), but the operator is told the counts may be
/// partial. `lab inspect` refuses such a file outright.
fn warn_on_newer_trajectory(file_version: &str) {
    let version = serde_json::Value::String(file_version.to_string());
    let known = darkmux_trajectory::TRAJECTORY_SCHEMA_VERSION;
    if darkmux_types::data_version::is_newer(&version, known) {
        eprintln!(
            "darkmux dispatch: ⚠ {}",
            darkmux_types::data_version::newer_refusal("trajectory", file_version, known)
        );
    }
}

/// A trajectory still in a model-writable out-dir, folded, through
/// [`read_out_dir_text`] so a planted symlink or FIFO is refused, not
/// followed. A missing or refused file folds empty. A live dispatch never
/// needs this: its caller reads `DispatchResult::trajectory`, the tailer's
/// fold. The one reader is `lab inspect`'s fallback for a run recorded
/// before the run directory kept its own trajectory copy.
pub fn out_dir_trajectory(out_dir: &Path) -> darkmux_trajectory::TrajectoryFold {
    let rel = Path::new(darkmux_trajectory::TRAJECTORY_SUBDIR).join(darkmux_trajectory::TRAJECTORY_FILE);
    read_out_dir_text(out_dir, &rel.to_string_lossy())
        .map(|body| darkmux_trajectory::TrajectoryFold::from_lines(&body))
        .unwrap_or_default()
}

/// [`read_out_dir_text`] with the warning sink injected (tests capture it).
pub(crate) fn read_out_dir_text_with(out_dir: &Path, rel: &str, sink: &dyn Fn(&str)) -> Option<String> {
    use crate::contained_file::read_contained_to_string;
    match read_contained_to_string(out_dir, Path::new(rel), crate::contained_file::DEFAULT_MAX_BYTES) {
        Ok(body) => Some(body),
        Err(e) => {
            if e.is_refused() {
                sink(&format!("darkmux: {} not read: {e}", out_dir.join(rel).display()));
            }
            None
        }
    }
}

/// (#1959) Count what the crawler recorded, and say where it is.
///
/// Deliberately a COUNT plus a PATH rather than the findings themselves: the
/// envelope is a decision surface, and forty findings inlined into it would
/// push the thing the caller reads past the point of being read. The path is
/// host-shaped for the same reason `trajectory_path` is (#1955) — a container
/// path in an envelope is a path the caller cannot open.
fn read_findings_summary(out_dir: &std::path::Path) -> Option<crate::dispatch_envelope::FindingsSummary> {
    let path = out_dir.join(".darkmux-runtime").join("findings.jsonl");
    let body = read_out_dir_text(out_dir, ".darkmux-runtime/findings.jsonl")?;
    // Count RECORDS, not lines: a trailing newline is not a finding, and a
    // count that says 4 when the file holds 3 is worse than no count.
    let count = body.lines().filter(|l| !l.trim().is_empty()).count();
    Some(crate::dispatch_envelope::FindingsSummary { count, path: path.display().to_string() })
}

// (#2107) `HostSampleAt`/`MetricStats`/`HostStats`/`reduce_metric`/
// `reduce_host_stats` moved to `crate::telemetry_sampler` (and made `pub`)
// so the daemon-side continuous host sampler (`darkmux-serve`'s
// `host_sampler` module, driving the machine stats drawer's `/machine/
// resources` `load` block) can share the EXACT same reduction this
// dispatch-scoped sampler uses — one peak/mean/p95/duty algorithm, not two
// that could silently drift apart. See that module for the full docs; the
// names/behavior are unchanged, only the home moved.
use crate::host_probe::{reduce_host_extras, HostExtraAt, HostExtras};
use crate::telemetry_sampler::{reduce_host_stats, HostSampleAt, HostStats};
// `reduce_metric` itself isn't called directly in this file (only via
// `reduce_host_stats` above) — the direct-call tests in
// `dispatch_internal_tests.rs` (`super::reduce_metric(...)`) are the only
// test-cfg consumer, so the import is test-only to avoid an unused-import
// warning in the release build.
#[cfg(test)]
use crate::telemetry_sampler::reduce_metric;

/// What the trajectory tailer observed over one execution: the fold of
/// every event (`darkmux_trajectory::TrajectoryFold`, the one reading of the
/// trajectory, so the live counts, the `dispatch complete` payload and the
/// envelope are one computation), plus what only the host sees.
#[derive(Default, Debug, Clone)]
struct TrajectorySummary {
    fold: darkmux_trajectory::TrajectoryFold,
    heartbeats: u32,
    /// (#2947) Findings the degeneracy detector surfaced as warnings under
    /// the `warn` policy (it measured, found repetition, and did not conclude).
    degeneracy_warnings: u32,
    /// (#1955) `{kind, severity, detail}` per detector firing, from the same
    /// pure `detector_telemetry_payload` the flow stream uses — one producer,
    /// so the orchestrator's envelope and the viewer cannot drift. Firings
    /// were already forwarded to the flow stream and never reached the
    /// caller, whose only surface is the envelope.
    detections: Vec<TelemetryDetectorPayload>,
    /// (#2928) The live channel's own cost; see [`LiveSummary`].
    live: LiveSummary,
}

/// (#2094 finding 4) Whether the operator's configured `turn_delay_ms`
/// should reach this dispatch's container. Never for an agentic-REMOTE
/// dispatch (`is_agentic_remote` = `agentic_pm.is_some()` at the call
/// site) — that dispatch's "brain" is a hosted endpoint, not local
/// LMStudio, so there is no local GPU on THIS host to rest, and honoring
/// the configured rest there would only add real latency the
/// per-execution remote token allowance pays for nothing. Pure so the
/// call site's two consumers (`DockerRunConfig.turn_delay_ms` and the
/// `dispatch.start` payload's `turn_delay_ms` field) can't drift from
/// each other or be tested only through a live container spawn.
pub(crate) fn effective_turn_delay_ms(configured_ms: u64, is_agentic_remote: bool) -> u64 {
    if is_agentic_remote {
        0
    } else {
        configured_ms
    }
}

/// How often the live tailer polls `trajectory.jsonl` while the container
/// is alive. 250ms matches the daemon's `tail_lines` poll cadence in
/// `serve.rs` — short enough for sub-second responsiveness, long enough
/// to keep CPU+IO cost negligible for an idle dispatch.
const TAILER_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// (#557 slice 4) Cadence for the always-on lms + container-CPU
/// telemetry sampler. 2000ms is coarser than the 250ms trajectory tailer
/// on purpose: lms load/unload + container CPU are slow-moving fleet
/// signals (the demo viewer renders CPU as a sparse bar chart, not a live
/// trace), and each tick shells out to `docker stats --no-stream` (a
/// ~1s blocking call) — a tighter cadence would just stack docker calls
/// without adding resolution.
const TELEMETRY_SAMPLE_INTERVAL: Duration = Duration::from_millis(TELEMETRY_SAMPLE_INTERVAL_MS);
/// Same cadence as [`TELEMETRY_SAMPLE_INTERVAL`], as a plain `u64` — feeds
/// `reduce_host_extras`'s sleep-gap cap (#2108 review finding), which wants
/// milliseconds, not a `Duration`, and the sampler-loop tests in
/// `dispatch_internal_tests.rs` (that file is `include!`'d as this
/// module's own `mod tests` via `super::*`, so it reads this constant
/// without `pub` at all). (#2413 C7, corrected round 3 MF2) The doctor
/// check this constant's `pub` visibility used to serve, `check_
/// telemetry_record_every_samples`, is retired along with the config knob
/// it surfaced, and — checked directly — nothing outside this file reads
/// this constant either. `pub` was never actually load-bearing for
/// anything beyond this module; dropped.
const TELEMETRY_SAMPLE_INTERVAL_MS: u64 = 2000;

/// (#2413 M2, review round 2) Whether a machine-scoped `machine.telemetry`
/// emission is due on this tick. The dispatch-owned sampler's outer loop
/// ticks every `TELEMETRY_SAMPLE_INTERVAL_MS` (2s) for the things that
/// stay on that cadence (lms diffs, the thermal governor); the
/// `machine.telemetry` curve itself must honor the operator's configured
/// `host_sampler_interval_ms()` knob instead of piggybacking on the 2s
/// tick, or it silently emits ~2.5x more records than the `interval_ms`
/// it stamps into each one claims. Pure — testable without a real
/// sampler thread. `last_emit_at_ms` is `None` before the first
/// emission (always due).
pub(crate) fn telemetry_emission_due(last_emit_at_ms: Option<u64>, now_at_ms: u64, interval_ms: u64) -> bool {
    match last_emit_at_ms {
        None => true,
        Some(last) => now_at_ms.saturating_sub(last) >= interval_ms,
    }
}

/// (#2413 round 3 MF2) Decide whether THIS tick emits a `machine.telemetry`
/// record, and if so, build it — extracted out of the sampler loop's
/// `if telemetry_emission_due(...) { ... }` block so that CALL SITE is
/// directly testable with a fake clock, not just its dependency
/// (`telemetry_emission_due`) in isolation. A prior review round's
/// mutation of the real loop's `if` (swapped for `if true`) stayed green
/// against the existing suite — nothing exercised the wiring, only the
/// pure gate function. This function's own test drives it across a
/// sequence of `at_ms` ticks and counts emissions; swapping ITS internal
/// `if telemetry_emission_due(...)` for `if true` must turn that count
/// wrong.
///
/// Stamps the MEASURED gap since the last emission as `interval_ms`
/// (`at_ms - last_emit_at_ms`), not the configured knob verbatim — a tick
/// that runs late (a slow probe, a paused thread) reports what actually
/// happened. The very first emission (`last_emit_at_ms: None`) has no
/// prior gap to measure, so it stamps the knob itself.
fn maybe_build_machine_telemetry_record(
    last_emit_at_ms: Option<u64>,
    at_ms: u64,
    sampled_at_epoch_ms: u64,
    interval_ms: u64,
    sample: &crate::host_probe::HostSampleFull,
) -> Option<(darkmux_flow::FlowRecord, u64)> {
    if !telemetry_emission_due(last_emit_at_ms, at_ms, interval_ms) {
        return None;
    }
    let effective_interval_ms = match last_emit_at_ms {
        Some(last) => at_ms.saturating_sub(last),
        None => interval_ms,
    };
    let rec = crate::host_probe::build_machine_scoped_telemetry_record(sample, sampled_at_epoch_ms, effective_interval_ms);
    Some((rec, at_ms))
}

/// Granularity at which the sampler re-checks its stop flag while waiting
/// out a `TELEMETRY_SAMPLE_INTERVAL`. Mirrors the watchdog's 500ms poll:
/// after `wait_with_output()` sets `sampler_stop`, the thread exits within
/// one poll (≤500ms) instead of blocking for a full 2s sample interval, so
/// the dispatch's `.join()` teardown stays snappy.
const SAMPLER_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Minimum interval between consecutive `dispatch.turn.heartbeat` flow
/// records. The runtime emits one `model.partial` trajectory event per
/// SSE chunk (potentially hundreds per second on a streaming turn);
/// the tailer coalesces them into a coarser heartbeat so the topology
/// viewer's edge-animation 5s decay window stays alive without
/// flooding the flow stream + audit chain. (#231)
const HEARTBEAT_MIN_INTERVAL: Duration = Duration::from_secs(2);

/// Hard cap on `reasoning_text` carried in a `dispatch.reasoning` flow
/// record payload. Thinking-mode models can emit 10MB+ of reasoning on
/// hard problems; without this cap the full text flows through audit +
/// Redis + browser. Truncated payloads carry a marker indicating the
/// original size so the operator knows it was capped. (#231 / S6)
const MAX_REASONING_TEXT_BYTES: usize = 256 * 1024;

/// Hard cap on the OTHER container-written trajectory string fields that flow
/// into a payload — `tool_name`, `finish_reason`, and the assembled detector
/// `detail`. These are short by nature (a tool name, a finish reason, a
/// one-line detector message), so a tight 4 KiB bound is generous for the real
/// thing while stopping an adversarial or buggy container from injecting a
/// pathologically large string into the flow stream / audit chain / Redis /
/// viewer. Defense-in-depth under the viewer's output encoding (#237).
const MAX_TRAJ_FIELD_BYTES: usize = 4 * 1024;

/// (#2007) Hard cap on the tool RESULT specifically, which is a different
/// animal from the fields `MAX_TRAJ_FIELD_BYTES` bounds. Those are short by
/// nature (a tool name, a finish reason, a one-line detector message); a tool
/// result is a test run's output or a file's contents, and its whole value is
/// that it is complete enough to diagnose a failure from.
///
/// Sized from measurement, not taste: across 455 real tool calls the median
/// result is 951 chars, p90 is 5,983 and the LARGEST observed is 52,936 — so
/// 64 KiB truncates nothing real while still refusing a buggy or adversarial
/// container that wants to write megabytes into the flow stream, the Redis
/// stream and the tamper-evident audit chain. The security rationale behind
/// `MAX_TRAJ_FIELD_BYTES` is unchanged and still applies here; only the
/// number moves, because the field it guards has a different natural size.
///
/// The TRAJECTORY keeps the result in full and uncapped — it is written
/// inside the container and stays per-run-local, so it never crosses this
/// trust boundary. `result_chars` is the TRUE length on both surfaces, so a
/// truncation here is always visible rather than silent.
const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;

/// (#2272) Bound on the serialized size of an accepted `create_finding`
/// emission forwarded onto the `dispatch.tool` record. The emission is the
/// crawl's PRODUCT and must arrive whole — nine of nine findings on
/// 2026-09-02 were lost because the only wire copy was the 512-char `args`
/// preview — so this is a runaway guard, not a working limit: a real
/// emission is a few KiB. Same order as `MAX_TOOL_RESULT_BYTES`.
const MAX_EMITTED_BYTES: usize = 64 * 1024;

/// (#2272) Forward an emission whole, or cut it LOUDLY. darkmux does not know
/// what is inside the value — a hook's transform composes the destination
/// payload from the record's metadata plus this blob — so the bound applies
/// to the serialized whole, never to fields darkmux would have to understand.
/// Over the bound, the value becomes `{ "truncated": "<prefix>",
/// "emitted_truncated": true }` so a reader can tell a whole emission from a
/// clipped one instead of parsing and hoping. `None` forwards as `null`, so a
/// non-emitting tool call never reads as a pre-#2272 record.
fn bound_emitted(v: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let v = v?;
    let serialized = v.to_string();
    if serialized.len() <= MAX_EMITTED_BYTES {
        return Some(v.clone());
    }
    let mut end = MAX_EMITTED_BYTES;
    while !serialized.is_char_boundary(end) {
        end -= 1;
    }
    Some(serde_json::json!({
        "truncated": &serialized[..end],
        "emitted_truncated": true,
    }))
}

/// Acquire the shared inactivity-deadline lock, recovering from a
/// poisoned mutex instead of panicking. (#890) This deadline is read by
/// the hard-kill watchdog thread every tick and written by the tailer on
/// each proof-of-work event, so its consumers — the watchdog above all —
/// must be the MOST panic-resilient, not the least. A bare
/// `lock().unwrap()` meant that a panic in the tailer (which holds this
/// lock) would poison the mutex, panic the watchdog on its next tick, and
/// silently disable the hard-kill safety net. The guarded value is a
/// plain `Instant`, always valid regardless of which thread panicked, so
/// recovering the poison via `into_inner()` is sound.
fn lock_deadline(deadline: &Mutex<Instant>) -> MutexGuard<'_, Instant> {
    deadline.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// (#2234 follow-up review, MUST FIX 3) Construct the tailer's panic-safe
/// `StopFlagGuard` AND spawn the real `run_tailer` thread together, as ONE
/// function — so a test that calls this exact function (not a hand-rolled
/// `StopFlagGuard` stand-in built directly, the way the sibling Drop-
/// semantics tests do) proves `dispatch()`'s own wiring: that the guard
/// returned here really wraps the SAME flag the really-spawned thread
/// reads. `dispatch()` calls this one function to get both; there is no
/// second, guard-less way in this file to obtain a tailer thread. See
/// `spawn_guarded_tailer_wiring_survives_a_real_thread_spawn` in the test
/// module for the red-prove: it calls this function, panics immediately
/// after (mirroring the ~250 lines of `dispatch()` between the tailer's
/// spawn and its own explicit `stop_flag.store(true, …)` calls), then
/// joins the REAL returned `JoinHandle` with a bounded wait — deleting the
/// guard construction inside this function leaves that real thread polling
/// forever and the test times out failing, the specific gap a standalone
/// `StopFlagGuard` unit test cannot see (that test proves Drop semantics
/// on a guard it builds by hand, not that `dispatch()`'s real call site
/// still constructs one). No Docker involved — `run_tailer` only reads a
/// local `out_dir`, so this is fully unit-testable.
#[allow(clippy::too_many_arguments)]
fn spawn_guarded_tailer(
    stop_flag: &Arc<AtomicBool>,
    out_dir: PathBuf,
    session: SessionId,
    execution: ExecutionId,
    role_id: String,
    model: String,
    profile: Option<String>,
    finding_sites: Option<serde_json::Value>,
    phase_id: Option<String>,
    step_id: Option<String>,
    inactivity_deadline: Arc<Mutex<Instant>>,
    inactivity_secs: u64,
    compaction_threshold: Option<u32>,
    compactor_model: Option<String>,
    record_context: Option<darkmux_flow::payload::RecordContext>,
    endpoint: Option<String>,
    endpoint_id: Option<String>,
    dispatch_cap: Option<Mutex<crate::dispatch_budget::DispatchBudget>>,
    compactor_endpoint: Option<CompactorEndpoint>,
    live: Option<darkmux_flow::live::LiveSender>,
    local_stop: DispatchStop,
) -> (StopFlagGuard, thread::JoinHandle<TrajectorySummary>) {
    // Armed the moment this function is called — see `StopFlagGuard`'s own
    // doc. The caller holds the returned guard to the natural end of its
    // own scope (never dropped early), so it backstops every panic between
    // this point and the caller's return.
    let guard = StopFlagGuard(Arc::clone(stop_flag));
    let stop = Arc::clone(stop_flag);
    // (#2643) Named via `spawn_detached_named` — see its doc comment.
    let handle = crate::concurrent_dispatch::spawn_detached_named(move || {
        run_tailer(
            out_dir,
            session,
            execution,
            role_id,
            model,
            profile,
            finding_sites,
            phase_id,
            step_id,
            stop,
            inactivity_deadline,
            inactivity_secs,
            compaction_threshold,
            compactor_model,
            record_context,
            endpoint,
            endpoint_id,
            dispatch_cap,
            compactor_endpoint,
            live,
            local_stop,
        )
    });
    (guard, handle)
}

/// (#2928) This execution's sender to the local daemon: `None` when the
/// dispatch opted out (`DispatchOpts::live_channel: false`, the lab) or the
/// channel is off (`runtime.live_sample_ms: 0`). `None` also means no
/// sampling at all: the tailer's live path returns before any work.
fn live_sender_for(live_channel: bool) -> Option<darkmux_flow::live::LiveSender> {
    if !live_channel {
        return None;
    }
    darkmux_flow::live::LiveSender::for_local_daemon()
}

/// (#3207) Where a dispatch's compactor calls go, for their usage records:
/// the endpoint label and, on an unmanaged utility endpoint, its
/// `endpoints` id.
#[derive(Debug, Clone, PartialEq)]
struct CompactorEndpoint {
    label: String,
    id: Option<String>,
}

/// (#3207) The compactor endpoint a dispatch's tailer records: the
/// unmanaged utility endpoint when the compactor was pointed at one
/// (`apply_unmanaged_compactor` set its chat URL), else the LM Studio base,
/// as before.
fn compactor_endpoint_for(
    compaction: &crate::dispatch::CompactionDispatchArgs,
    unmanaged: Option<&crate::target::UtilityTarget>,
    base_url_override: Option<&str>,
) -> CompactorEndpoint {
    match unmanaged.filter(|_| compaction.compactor_chat_url.is_some()) {
        Some(u) => CompactorEndpoint {
            label: crate::target::endpoint_route_label(&u.endpoint, &u.id),
            id: u.endpoint.named_id().map(str::to_string),
        },
        None => CompactorEndpoint { label: crate::usage::lmstudio_endpoint(base_url_override), id: None },
    }
}

/// Run the live trajectory tailer to completion. Polls until `stop_flag`
/// is set, then does one final flush pass to drain any straggler lines
/// the container wrote between the last poll tick and exit. Returns the
/// accumulated event-count summary; never errors (observability path).
///
/// (#457) `inactivity_deadline` is shared with the watchdog thread;
/// the tailer writes a new deadline to it each time a `compaction`
/// trajectory event lands. `inactivity_secs` is the timeout window
/// used to compute the new deadline (`now + inactivity_secs`).
#[allow(clippy::too_many_arguments)]
fn run_tailer(
    // Host path mounted into the container at `/darkmux-out` — where the
    // runtime writes its `.darkmux-runtime/trajectory.jsonl`. SEPARATE
    // from the workspace so the tailer reads the runtime's own
    // bookkeeping, not the tree the agent is editing.
    out_dir: PathBuf,
    session: SessionId,
    execution: ExecutionId,
    role_id: String,
    model: String,
    profile: Option<String>,
    finding_sites: Option<serde_json::Value>,
    phase_id: Option<String>,
    step_id: Option<String>,
    stop_flag: Arc<AtomicBool>,
    inactivity_deadline: Arc<Mutex<Instant>>,
    inactivity_secs: u64,
    compaction_threshold: Option<u32>,
    compactor_model: Option<String>,
    record_context: Option<darkmux_flow::payload::RecordContext>,
    endpoint: Option<String>,
    endpoint_id: Option<String>,
    dispatch_cap: Option<Mutex<crate::dispatch_budget::DispatchBudget>>,
    compactor_endpoint: Option<CompactorEndpoint>,
    live: Option<darkmux_flow::live::LiveSender>,
    local_stop: DispatchStop,
) -> TrajectorySummary {
    let trajectory_path = out_dir
        .join(".darkmux-runtime")
        .join("trajectory.jsonl");
    let mut state = TailerState::new(
        trajectory_path,
        session,
        execution,
        role_id,
        model,
        inactivity_deadline,
        inactivity_secs,
    )
    .with_phase(phase_id)
    .with_step(step_id)
    .with_profile(profile)
    .with_finding_sites(finding_sites)
    .with_compaction_threshold(compaction_threshold)
    .with_compactor_model(compactor_model)
    .with_endpoint(endpoint)
    .with_endpoint_id(endpoint_id)
    .with_dispatch_cap(dispatch_cap)
    .with_compactor_endpoint(compactor_endpoint.as_ref().map(|c| c.label.clone()))
    .with_compactor_endpoint_id(compactor_endpoint.and_then(|c| c.id))
    .with_record_context(record_context)
    // (#2928) The live channel, off when `runtime.live_sample_ms` is 0.
    .with_live(live, darkmux_types::config_access::live_sample_ms());

    loop {
        state.poll_and_emit();
        state.live_flush(crate::usage::unix_ms_now());
        if stop_flag.load(Ordering::SeqCst) {
            // Final flush — pick up anything written between the last
            // sleep tick and the container's exit signal. (#2869) One poll
            // reads at most `max_poll_bytes`, so drain until a poll makes
            // no progress (bounded), or a large backlog loses its tail.
            state.drain_to_end();
            state.live_flush_final();
            break;
        }
        // (#2131 review round 2, MUST-FIX 2) This is the ONE poll point
        // the docker/coder/crawl dispatch path has between spawning the
        // container and the main thread's blocking `wait_with_output()`
        // returning — `run_step_graph` gives it none of its own (unlike
        // crawl's plain sequential loop). A caught SIGINT/SIGTERM/SIGHUP
        // (`launch_guard::arm()` — every launcher installs it before
        // dispatching) sets this flag; kill the container's registered
        // child pid right here (the spawn site above registered it —
        // the SAME `kill_all` an armed launcher's own watchdog would
        // otherwise have nothing to signal) so the main thread's blocking
        // wait unblocks within one poll tick instead of running out its
        // own inactivity deadline (the ACTUAL container is stopped by the
        // main thread's own `docker kill` once the wait unblocks — see
        // that branch's doc for why killing just this pid can't do that
        // itself).
        if darkmux_types::interrupt::is_set() {
            // (#2131 review round 2, NEW-3) Flush BEFORE breaking — the
            // clean-stop path above does the same, and there is no reason
            // this path shouldn't: whatever the runtime already wrote to
            // `trajectory.jsonl` up to this exact instant is real,
            // already-happened work, and skipping this read would throw
            // it away for free. The container is about to be killed
            // either way; that doesn't make the last poll tick's data
            // stale.
            state.drain_to_end();
            darkmux_types::child_registry::kill_all(darkmux_types::child_registry::SIGKILL);
            break;
        }
        // (#2925) A stop scoped to THIS dispatch (its phase abandoned, its
        // mission aborted): same flush-then-kill as an interrupt, but only
        // this container is touched, never another dispatch's child.
        if local_stop.is_requested() {
            state.drain_to_end();
            local_stop.kill_container();
            break;
        }
        thread::sleep(TAILER_POLL_INTERVAL);
    }

    state.finish_live();
    state.summary
}

// (#2413) `should_record_machine_telemetry` and the dispatch-scoped
// `build_machine_telemetry_record` (the #2111 per-dispatch periodic
// `machine.telemetry` curve) are retired along with the per-dispatch
// emitter itself. The machine-scoped replacement lives in
// `host_probe::build_machine_scoped_telemetry_record`, shared by this
// sampler (when it holds the singleton lock — see the loop below) and
// `darkmux-serve`'s daemon sampler.

/// (#2111) A compact host-pressure summary for `dispatch complete`/
/// `dispatch error`'s FLOW RECORD payload (and the `--json` envelope,
/// alongside the existing nested `host` block — see
/// `enrich_envelope_with_summary`) — so a fleet reader watching the FLOW
/// STREAM, not just the CLI's own stdout capture, can see "was this
/// dispatch thermally comfortable" without parsing `host`'s per-metric
/// breakdown. Reuses the SAME `HostStats`/`HostExtras` reduction `host` is
/// built from — no duplicated math, only a flatter key set for a
/// different consumer. `span_ms` is derived from `stats.samples` and
/// `stats.sample_interval_ms` (both already the product of
/// `reduce_host_stats`) rather than re-walking the raw sample series —
/// the same arithmetic `reduce_host_stats` itself uses to derive
/// `sample_interval_ms` from a span, run in reverse. `None` when the
/// sampler never took a sample (`stats.samples == 0`) — an absent block
/// says "not measured", never "measured, and idle".
fn host_window(
    stats: &HostStats,
    extras: &HostExtras,
    thermal_ladder: Option<crate::thermal_governor::ThermalLadderSummary>,
) -> Option<HostWindow> {
    if stats.samples == 0 {
        return None;
    }
    let span_ms = stats
        .sample_interval_ms
        .map(|iv| iv.saturating_mul((stats.samples.saturating_sub(1)) as u64))
        .unwrap_or(0);
    Some(HostWindow {
        thermal_worst_state: extras.thermal.as_ref().map(|t| t.worst_state.clone()),
        above_nominal_ms: extras.thermal.as_ref().map(|t| t.above_nominal_ms),
        min_cpu_speed_limit_pct: extras.thermal.as_ref().map(|t| t.min_cpu_speed_limit_pct),
        // (#2774) "Was this run throttled, and how hard" — the escalation
        // ladder's own two numbers, recorded alongside `above_nominal_ms`
        // per #1247's own principle (cited by the operator in #2774):
        // answerable from the artifact, not from logs nobody reads.
        // (#2774 review C3) `Option`, like every sibling above: `None`
        // means the sampler thread panicked and the ladder was never
        // recovered, which `0`/`0` would have silently read as "no
        // throttling at all".
        thermal_serious_episodes: thermal_ladder.map(|l| u64::from(l.serious_episodes)),
        thermal_duty_delay_ms: thermal_ladder.map(|l| l.current_duty_delay_ms),
        // (#2779) The scenario file that produced every thermal/battery
        // number in this block, when one did. Serialized UNCONDITIONALLY
        // (`null` on a real run), unlike the flow-record stamp which omits
        // the key: an artifact is read by eye long after the run, and an
        // explicitly-null field is a stronger statement than an absent one.
        simulated_host_source: crate::host_source::provenance().simulated_path().map(str::to_string),
        power_mw_total: extras.power.as_ref().map(|p| MetricWindow {
            mean: p.total.mean_mw,
            max: p.total.max_mw,
            p95: p.total.p95_mw,
        }),
        energy_mwh: extras.energy_mwh,
        samples: stats.samples as u64,
        span_ms,
    })
}

/// (#2111 review finding) The `dispatch complete`/`dispatch error` FLOW
/// RECORD payload, pulled out of `dispatch()`'s body into its own pure
/// function — given the pieces `dispatch()` already computed, build the
/// payload once. Mirrors `enrich_envelope_with_summary`'s extraction for
/// the same reason: before this, the payload (including the `host_window`
/// insert) was built inline in `dispatch()`, which is not independently
/// unit-testable without spinning a real container — a deleted
/// `host_window` insert left the whole test suite green because nothing
/// exercised this exact code path; only the SEPARATE envelope path
/// (`enrich_envelope_with_summary`) had coverage. `host_stats`/
/// `host_extras` feed the SAME `host_window` the envelope's `host`
/// block is built from, so the flow record and the envelope can never
/// independently drift on what "was this dispatch thermally comfortable"
/// means. `record_context` merges last, matching every other
/// tailer/bookend-emitted record's convention.
#[allow(clippy::too_many_arguments)]
fn build_dispatch_complete_payload(
    wall_ms: u64,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
    summary: &TrajectorySummary,
    unmanaged_endpoint_raw_label: Option<&str>,
    host_stats: &HostStats,
    host_extras: &HostExtras,
    resume_from: Option<&std::path::Path>,
    // (#2774) See `host_window`'s own doc.
    thermal_ladder: Option<crate::thermal_governor::ThermalLadderSummary>,
    // (#3236) The workspace's changes as counts (never the file list, which
    // stays in the envelope); `None` when there was no workspace to read.
    workspace_changes: Option<darkmux_flow::payload::WorkspaceChanges>,
) -> DispatchEndPayload {
    // Every count below is the fold of this execution's trajectory: the one
    // reading of the one log, the same one the live records and the envelope
    // quote. Its tokens are the sum of the very counts this execution's usage
    // records carry, one per call.
    let fold = &summary.fold;
    DispatchEndPayload {
        wall_ms: Some(wall_ms),
        // (#2094) Surfaced NEXT TO wall_ms: a rested run's wall clock must
        // never be misread as a slow model.
        rest_ms: Some(fold.rest_ms()),
        rests: Some(u64::from(fold.rest_count())),
        // Of `rest_ms`, the PACED rests (a manual pause or the thermal
        // governor), so a reader need not subtract the routine cool-down.
        paced_rest_ms: Some(fold.paced_rest_ms()),
        // (#2094 finding 8) The post-clamp cadence the runtime applied; absent
        // when it did not say (an errored loop, or a killed container).
        turn_delay_effective_ms: fold.complete.as_ref().and_then(|c| c.turn_delay_effective_ms),
        stdout_chars: Some(stdout.chars().count() as u64),
        stderr_chars: Some(stderr.chars().count() as u64),
        // (#1042) On the error path, a bounded stderr TAIL so a failed
        // dispatch is diagnosable from the flow stream alone; absent on success.
        stderr_excerpt: (exit_code != 0)
            .then(|| crate::dispatch::tail_excerpt(stderr, crate::dispatch::STDERR_EXCERPT_MAX)),
        exit_code: Some(i64::from(exit_code)),
        result_class: Some(ResultClass::of_exit(exit_code)),
        total_tools: Some(fold.tool_calls() as u64),
        // (#2169) What `total_tools` alone conflated: a dispatched call that
        // came back `ok: false`, versus structured calls that never ran,
        // split by why (a name that is no tool, or a real tool the role was
        // not granted).
        tool_calls_failed: Some(fold.tool_calls_failed() as u64),
        tool_calls_invalid_name: Some(fold.tool_calls_invalid_name as u64),
        tool_calls_ungranted: Some(fold.tool_calls_ungranted as u64),
        total_compactions: Some(fold.compactions() as u64),
        // (#2928, FLOW_SCHEMA_VERSION 1.62.0) The live channel's own cost for
        // this execution. The live samples themselves are never records.
        live: Some(summary.live.to_payload()),
        // (#2263) THIS execution's own tokens, never a prior resume's.
        prompt_tokens: Some(fold.tokens.prompt),
        completion_tokens: Some(fold.tokens.completion),
        // (#2903) Each call's own total (the provider's, else its split),
        // summed: never recomputed as prompt + completion over the run.
        total_tokens: Some(fold.tokens.total),
        // (#1444) Absent when no call reported the field, never a fabricated
        // 0. Whether reasoning sits inside `completion_tokens` is
        // provider-scoped; consumers must not derive one from the other.
        reasoning_tokens: fold.tokens.reasoning,
        cached_tokens: fold.tokens.cached,
        // (#1187 follow-up) Same field, same reason as `dispatch_start_payload` —
        // parity with `dispatch_unmanaged`'s completion record, and needed by any
        // future by-endpoint consumer (#1186) that reads the terminal record
        // rather than the start record.
        endpoint: unmanaged_endpoint_raw_label.map(str::to_string),
        // (#2111) Same compact host-pressure summary as the envelope's
        // `host_window` (`enrich_envelope_with_summary`) — reaching the FLOW
        // RECORD too, not just the CLI's own `--json` stdout.
        host_window: host_window(host_stats, host_extras, thermal_ladder),
        // (#2114 follow-up) Same field, same reason as `dispatch_start_payload`.
        resumed_from: resume_from.map(|rf| rf.display().to_string()),
        workspace_changes,
        ..DispatchEndPayload::new(fold.turns() as u64)
    }
}

/// (N6 of the #2110/#2109 review) Best-effort removal of a leftover
/// `pace.json` in this dispatch's out-dir, called BEFORE
/// `run_telemetry_sampler`'s loop starts. `host_out` is ALWAYS a fresh
/// per-dispatch tempdir — including for a resumed dispatch (`--resume-from`,
/// #2114 follow-up): the only thing a resume lands in this dispatch's own
/// fresh out-dir is `checkpoint.json`, which `write_staged_resume_checkpoint`
/// WRITES from the bytes `validate_resume_checkpoint` already read (it never
/// touches the prior dir at all — that read happened earlier, from
/// `resume_from`). Nothing reuses the prior dir itself and nothing carries
/// `pace.json` forward. So this is a no-op on every path today, resumed or
/// not —
/// kept as a defensive guard in case a future change ever lets a dispatch
/// attach to an existing `host_out` directly (which #2114's actual
/// `--resume-from` design deliberately does NOT do — see
/// `validate_resume_checkpoint`'s own doc for why: a resumed dispatch is a
/// NEW run record with its own trajectory, and the prior dir stays
/// untouched as forensic evidence). An absent file (the common, and today
/// the ONLY, case) is not an error.
fn clear_stale_pace_file(host_out: &Path) {
    let _ = std::fs::remove_file(crate::thermal_governor::pace_file_path(host_out));
}

/// (#2774 tier 5) Pure decision: has the runtime reached a fresh
/// turn-boundary checkpoint SINCE the breaker tripped? Extracted so the
/// boundary condition itself is unit-testable without real timing — the
/// polling loop that calls this (`tier5_eject_on_critical`, below) is not:
/// it lives on the sampler thread inside a live dispatch, same as the
/// STOP-file derivation elsewhere in this file. `None` (no checkpoint on
/// disk, or its mtime couldn't be read) is "not yet" rather than an error —
/// a dispatch that never wrote a checkpoint (killed before its first turn
/// boundary) has nothing fresher to wait for.
fn checkpoint_is_fresh_since(checkpoint_modified: Option<SystemTime>, trip_wall: SystemTime) -> bool {
    checkpoint_modified.map(|m| m >= trip_wall).unwrap_or(false)
}

/// (#2779) Attach `simulated_host_source` to a payload whose CONTENT
/// carries a host reading, or whose very EXISTENCE was decided by one.
///
/// `emit_rest` and `emit_rest_with_extra` stamp inline because they are
/// closures over one record shape; this is the same rule for the record
/// builders that are not, so the sampler thread has exactly one spelling of
/// it. Which actions owe the stamp is classified in
/// [`crate::host_source::HOST_READING_ACTIONS`] and enforced by that
/// module's registry test.
///
/// The `provenance` is a PARAMETER rather than a `host_source::provenance()`
/// read, for the reason `host_source::stamp_with` is split from `stamp`:
/// the process-wide resolution is a `OnceLock` env read that comes back
/// `Real` in every test process, so the branch that matters would be
/// reachable from no test.
///
/// **Existence, not just content, is the trigger** — and that is the
/// non-obvious half. `thermal.tier5_eject` carries no reading at all; it
/// reports which `darkmux:`-namespaced models were unloaded. But it fires
/// only on a literal `critical` state, so a scenario file makes it eject
/// real residents on this machine and file a record saying so, with nothing
/// in the record marking the cause as fabricated.
fn host_derived_payload(
    mut payload: darkmux_flow::Payload,
    provenance: &crate::host_source::Provenance,
) -> darkmux_flow::Payload {
    crate::host_source::stamp_with(provenance, &mut payload);
    payload
}

/// (#2779) The `thermal.stop_unresolved` payload — the breaker could not
/// write (or could not resolve) the crawl STOP file, reported with the
/// thermal `state` that tripped it.
///
/// Extracted the way `runtime_rest_payload` was, and for the same reason:
/// the two emission sites live on the sampler thread of a live dispatch,
/// which no in-process test reaches, so an inline `json!` was pinned by
/// nothing. `state` IS the host reading, which is what puts this record in
/// [`crate::host_source::HOST_READING_ACTIONS`] as `Stamped`.
fn thermal_stop_unresolved_payload(
    cause: &str,
    reason: &str,
    state: &str,
    provenance: &crate::host_source::Provenance,
) -> darkmux_flow::Payload {
    host_derived_payload(
        darkmux_flow::Payload::ThermalStopUnresolved(ThermalStopUnresolvedPayload {
            stop_written: false,
            cause: cause.to_string(),
            reason: reason.to_string(),
            state: state.to_string(),
            simulated_host_source: None,
            step_id: None,
            context: None,
        }),
        provenance,
    )
}

/// (#2779) The `battery.pause_unsupported` payload — the operator asked for
/// a battery-floor pause and this run type cannot take one, so it continues
/// and says so loudly.
///
/// Extracted for the same reason as [`thermal_stop_unresolved_payload`].
/// `charge_pct` is the host reading; the record is `Level::Warn`, so a
/// fabricated low battery must not read as a real one here.
fn battery_pause_unsupported_payload(
    charge_pct: u8,
    floor_pct: u8,
    provenance: &crate::host_source::Provenance,
) -> darkmux_flow::Payload {
    host_derived_payload(
        darkmux_flow::Payload::BatteryPauseUnsupported(BatteryPauseUnsupportedPayload {
            reason: crate::power_policy::PACE_REASON.to_string(),
            charge_pct,
            floor_pct,
            policy_field: crate::power_policy::INFLIGHT_POLICY_FIELD.to_string(),
            paused: false,
            detail: "this run type cannot be resumed from a pace pause, so it \
                     continues rather than parking in a state it cannot leave"
                .to_string(),
            simulated_host_source: None,
            step_id: None,
            context: None,
        }),
        provenance,
    )
}

/// (#2779) Wrap an emitter so every record it carries is stamped.
///
/// Extracted from [`tier5_eject_on_critical`]'s body so the stamping is
/// pinned by BEHAVIOR rather than by the presence of a call: a test drives
/// this with a collecting closure and reads the payloads back. The eject
/// path itself cannot be driven in-process — it shells out to `lms` to
/// unload real residents — so wrapping is the seam that is testable.
fn stamping_emitter<'a>(
    emit: &'a dyn Fn(darkmux_flow::Payload),
    provenance: &'a crate::host_source::Provenance,
) -> impl Fn(darkmux_flow::Payload) + 'a {
    move |payload: darkmux_flow::Payload| {
        emit(host_derived_payload(payload, provenance));
    }
}

/// (#2774 tier 5) The breaker tripped on a literal `critical` OS thermal
/// state — the operator's own escalation ladder closes the gap #2109's own
/// doc names: the breaker pauses the DISPATCH but "never kills the
/// container," so the resident model that produced the heat keeps holding
/// the GPU. This unloads every `darkmux:`-namespaced resident on this host
/// (via [`darkmux_profiles::ownership::eject_all_managed`] — the SAME mechanism
/// `darkmux machine eject` uses, not a second unloader), then (#3450,
/// operator "Stop all") stops every engine server darkmux started, held by a
/// running dispatch or not (`ownership::stop_all_servers`; only a server
/// whose record matches the live process), so the machine can actually cool.
///
/// **Ordering, per the operator's own spec:** checkpoint first, eject
/// second, where there is time for both — waits up to `bound` for the
/// runtime's next turn-boundary checkpoint write (`checkpoint.json`'s
/// mtime advancing past `trip_wall`) before ejecting. But `critical` is
/// the one tier where waiting is itself the risk: if the bound elapses
/// with no fresh checkpoint, ejects anyway and accepts losing the in-flight
/// turn — hardware protection outranks one unit's partial turn, and every
/// completed unit before it is already durable (#1248's per-event
/// streaming). `reached_checkpoint_boundary` in the emitted record says
/// which case this was, so an operator reading the artifact later can tell
/// "the turn finished cleanly first" from "we cut it off."
///
/// Best-effort like every other sampler-thread side effect in this file: an
/// eject failure is recorded, never panicked on.
fn tier5_eject_on_critical(host_out: &Path, trip_wall: SystemTime, emit: &dyn Fn(darkmux_flow::Payload)) {
    const CHECKPOINT_WAIT_BOUND: Duration = Duration::from_secs(5);
    const POLL_INTERVAL: Duration = Duration::from_millis(250);
    // (#2779) Every record this function emits exists ONLY because a
    // literal `critical` reading arrived, so the scripted source is named
    // on all of them. Shadowed once here rather than stamped at each of the
    // three `emit` call sites, so a fourth record added later inherits the
    // rule instead of having to remember it.
    let emit = stamping_emitter(emit, crate::host_source::provenance());
    let checkpoint_path = host_out.join("checkpoint.json");
    let deadline = Instant::now() + CHECKPOINT_WAIT_BOUND;
    let reached_checkpoint_boundary = loop {
        let modified = std::fs::metadata(&checkpoint_path).and_then(|m| m.modified()).ok();
        if checkpoint_is_fresh_since(modified, trip_wall) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        thread::sleep(POLL_INTERVAL);
    };
    // (#3450, operator "Stop all") LM Studio first, then every engine server
    // darkmux started, held ones included: at `critical` the heat source is
    // whatever darkmux holds, and the turn boundary was already given its
    // chance above.
    let lms = darkmux_profiles::ownership::eject_all_managed(false);
    let servers = darkmux_profiles::ownership::stop_all_servers();
    for record in tier5_records(lms, &servers, reached_checkpoint_boundary) {
        emit(record);
    }
}

/// The tier-5 records for one trip: `thermal.tier5_eject` naming what came
/// out (LM Studio residents and, #3450, the engine servers stopped), and
/// `thermal.tier5_eject_failed` naming what did not, or the failure to list
/// LM Studio's residents at all.
fn tier5_records(
    lms: anyhow::Result<darkmux_profiles::ownership::EjectSummary>,
    servers: &darkmux_profiles::ownership::ServerEjectSummary,
    reached_checkpoint_boundary: bool,
) -> Vec<darkmux_flow::Payload> {
    let named = |list: &[darkmux_profiles::ownership::EjectedServer]| -> Option<Vec<StoppedServer>> {
        let out: Vec<StoppedServer> = list
            .iter()
            .map(|s| StoppedServer { endpoint: s.endpoint.clone(), model: s.model.clone(), pid: s.pid, without_lock: s.without_lock.then_some(true) })
            .collect();
        (!out.is_empty()).then_some(out)
    };
    let (stopped, skipped) = (named(&servers.stopped), named(&servers.skipped));
    let failed_servers: Option<Vec<EjectFailure>> = (!servers.failed.is_empty())
        .then(|| servers.failed.iter().map(|f| EjectFailure { identifier: f.identifier.clone(), error: f.error.clone() }).collect());
    let failed_record = |failed, ejected_count, error, stopped_servers, skipped_servers| {
        darkmux_flow::Payload::ThermalTier5EjectFailed(ThermalTier5EjectFailedPayload {
            reached_checkpoint_boundary,
            failed,
            ejected_count,
            error,
            failed_servers: failed_servers.clone(),
            stopped_servers,
            skipped_servers,
            simulated_host_source: None,
            step_id: None,
            context: None,
        })
    };
    let summary = match lms {
        Ok(summary) => summary,
        // Could not even LIST the residents: there is no per-model detail to
        // report, only the enumeration failure, and the servers it stopped.
        Err(e) => return vec![failed_record(None, None, Some(e.to_string()), stopped, skipped)],
    };
    let ejected: Vec<EjectedModel> = summary
        .ejected
        .iter()
        .map(|m| EjectedModel { identifier: m.identifier.clone(), context: m.context })
        .collect();
    let mut out = vec![darkmux_flow::Payload::ThermalTier5Eject(ThermalTier5EjectPayload {
        reached_checkpoint_boundary,
        ejected,
        user_loaded_count: summary.user_loaded_count as u64,
        stopped_servers: stopped,
        skipped_servers: skipped,
        simulated_host_source: None,
        step_id: None,
        context: None,
    })];
    // (#2774 review C1) A model that refused to unload no longer aborts the
    // sweep, so BOTH outcomes can be real on one trip: some residents
    // released, some still holding the GPU. The failure record is emitted
    // alongside the success one and names every model (and, #3450, every
    // engine server) still resident: on the safety path the operator needs
    // to know exactly which ones darkmux could not release.
    if !summary.failed.is_empty() || failed_servers.is_some() {
        let failed: Vec<EjectFailure> = summary
            .failed
            .iter()
            .map(|f| EjectFailure { identifier: f.identifier.clone(), error: f.error.clone() })
            .collect();
        out.push(failed_record((!failed.is_empty()).then_some(failed), Some(summary.ejected.len() as u64), None, None, None));
    }
    out
}

/// (#557 slice 4 · #1064) Run the always-on lms + host-load telemetry
/// sampler to completion. Loops until `stop_flag` is set (the main thread
/// sets it after `wait_with_output()` returns), sampling the loaded-model
/// set and the host system load each `TELEMETRY_SAMPLE_INTERVAL` and
/// forwarding each observation into the one flow stream as a
/// `category=telemetry` record.
///
/// **lms (`source=lms`)**: `darkmux_profiles::engine::lmstudio().loaded()` is the
/// lms-ps source. Each tick diffs the current loaded set against the
/// previous tick's via `telemetry_sampler::lms_diff`; only CHANGES emit
/// (`{event:"load"|"unload", model, gb?}`).
///
/// **`prev` seeding choice**: the first successful sample emits a BASELINE
/// "load" for every resident model (diffs `cur` against an empty `prev`),
/// then seeds `prev = cur`; subsequent ticks diff normally. The dispatch's
/// model is loaded/selected just BEFORE this sampler thread starts, so the
/// earlier "seed silently, emit nothing" choice meant the run's own model
/// never surfaced and the viewer's model section read "no telemetry yet".
/// Showing the resident set that's serving the dispatch (which is what the
/// `model (lms)` panel is for) beats emitting nothing; any unrelated user
/// models that happen to be resident are minor, informative noise.
/// Implemented via the `seeded` flag.
///
/// **process (`source=process`)**: host **system** load — CPU% (`top`),
/// RAM used% (`vm_stat` + `sysctl -n hw.memsize`), GPU util% (`ioreg`
/// IOAccelerator `"Device Utilization %"`) → `{cpu, mem, gpu}`, all host
/// integer %, each best-effort (a field is omitted for the tick it fails).
/// The container is deliberately NOT sampled: inference runs in LMStudio
/// off-container, so container CPU reads ~0 and answers the wrong question
/// (#814/#1064). Unprivileged — the deeper powermetrics path (sudo) is #2.
///
/// Best-effort throughout — a failed `list_loaded`, a failed `docker
/// stats`, or a failed record never panics or aborts; the worst case is
/// a missing sample. A failed `list_loaded` probe is SKIPPED (the diff
/// runs only against a SUCCESSFUL probe), leaving `prev` untouched for
/// the next tick — so a transient lms hiccup can't emit a flurry of
/// spurious "unload" events.
///
/// (#2111) Every `darkmux_flow::record()` call this function makes —
/// including the periodic `machine.telemetry` write — runs SYNCHRONOUSLY
/// on this thread, the same one that drives the thermal governor's
/// pause/resume timing. A slow sink write (a stalled Redis XADD, a
/// contended local file) blocks the next governor tick, the same class of
/// bounded-but-real latency the `list_loaded()` lms-ps stall already
/// tolerates on this same loop. Bounded by whatever the active
/// `FlowSink` bounds its own writes to — this function adds no timeout of
/// its own.
///
/// (#1934) Stamp a `telemetry.lms` `load`/`unload` payload with the SEAT
/// (`role_for_load`) the model belongs to relative to this dispatch's own
/// declared staffing — `"primary"` / `"compactor"` / `"utility"` /
/// `"resident"`. Applied to every payload `lms_diff` emits, load or unload
/// alike, so an unload's role reads the same as its matching load did.
///
/// Payload-additive AND a `FLOW_SCHEMA_VERSION` MINOR bump (1.45.0). An
/// earlier revision reasoned "payload-additive means no bump" and left the
/// constant alone; that is not this repo's rule, and it matters concretely:
/// fleet skew is computed off that constant, so a fleet with one tagged
/// emitter and one untagged reported NO skew while the viewer was reading
/// two different shapes. See `schema.rs`'s 1.45.0 entry.
///
/// `baseline` marks a `load` from the sampler's FIRST tick — whatever was
/// already resident before this attempt did anything, diffed against an
/// empty `prev` (see `run_telemetry_sampler`'s own doc on the seed choice).
/// Never itself a swap: it is the starting lineup, not an event this
/// attempt caused. Only set (`true`) when the caller says so; omitted
/// (never `false`) on every other payload, so its mere PRESENCE already
/// answers "was this the seed" without a reader having to also check `true`
/// vs `false` vs absent as three different meanings.
fn tag_lms_role(
    mut payload: TelemetryLmsPayload,
    primary: &str,
    utility: &[String],
    baseline: bool,
) -> TelemetryLmsPayload {
    // (#2914 review, C7) The utility SEAT can be declared under two ids
    // at one dispatch (a pinned compactor and the binding itself); a
    // load matching either is the seat. First non-resident answer wins;
    // `role_for_load`'s primary-first order holds for each.
    let model_id = payload.model.as_str();
    payload.role = Some(
        utility
            .iter()
            .map(|u| crate::telemetry_sampler::role_for_load(model_id, primary, Some(u)))
            .find(|r| *r != LmsRole::Resident)
            .unwrap_or_else(|| crate::telemetry_sampler::role_for_load(model_id, primary, None)),
    );
    if baseline {
        payload.baseline = Some(true);
    }
    payload
}

/// (#1934, review round 2) The `telemetry.lms` half of the sampler loop,
/// with its two effects INJECTED — the effect seam
/// [`resolve_dispatch_model_with_hosts`] already established in this module,
/// applied to the producer this time.
///
/// The reason is the same one that seam's own doc gives. Pinning only the
/// pure helpers ([`tag_lms_role`], `role_for_load`, `lms_diff`) left the
/// CALL SITE untested, and the call site is where the contract actually
/// lives. Two mutations proved it: stamping `baseline: true` on EVERY tick
/// (which silences the detector permanently — no specialist load can ever
/// fire again) and deleting both `tag_lms_role` calls outright (which
/// reverts the producer half of #1934 wholesale) each left the entire crate
/// green. Nothing asserted that the sampler calls the stamper, that
/// `baseline` is confined to the seed tick, or that the seed branch is
/// one-shot.
///
/// So the per-tick state machine — `prev`, `seeded`, and the tagging — lives
/// HERE, behind `list_loaded` (which would otherwise shell out to `lms ps`)
/// and `emit` (which would otherwise write to the live flow sink). The loop
/// body in [`run_telemetry_sampler`] is left as one delegating call with no
/// logic of its own, and a unit test can drive a seed tick and a later tick
/// and assert the emitted payload SEQUENCE without touching the operator's
/// LMStudio.
struct LmsTelemetryTracker {
    /// This dispatch's own wire model id (namespaced since #2240 —
    /// `role_for_load` normalizes, so it is stored as given).
    primary: String,
    /// (#2914) The machine's one utility SEAT, under every id this dispatch
    /// declared for it: the compactor's wire id when one is bound, and the
    /// binding itself (the same model in either spelling, normally; a
    /// pinned compactor that differs still shares the seat, #2914 review C7).
    utility: Vec<String>,
    /// The previous SUCCESSFUL `list_loaded` snapshot. A failed probe leaves
    /// this intact so a transient `lms` hiccup can't emit a flurry of
    /// spurious unloads.
    prev: Vec<darkmux_types::LoadedModel>,
    /// False until the first successful probe. Drives the one-shot seed
    /// branch below — and therefore `baseline`.
    seeded: bool,
}

impl LmsTelemetryTracker {
    fn new(primary: String, utility: Vec<String>) -> Self {
        Self { primary, utility, prev: Vec::new(), seeded: false }
    }

    /// One sampler tick. Probes via `list_loaded`, emits one tagged
    /// `telemetry.lms` payload per load/unload delta through `emit`, and
    /// advances the tracker's own state.
    ///
    /// The FIRST successful probe diffs against an EMPTY previous set, so
    /// every already-resident model is emitted as a `load` and the viewer's
    /// model section shows what is actually serving this dispatch (darkmux
    /// loads the model just before this thread starts, so "pre-existing,
    /// emit nothing" made the dispatch's own model never appear at all).
    /// Those seed loads — and ONLY those — carry `baseline: true`: they are
    /// the starting lineup, never an event this attempt caused.
    fn tick(
        &mut self,
        list_loaded: &dyn Fn() -> Result<Vec<darkmux_types::LoadedModel>>,
        emit: &dyn Fn(TelemetryLmsPayload),
    ) {
        let Ok(cur) = list_loaded() else { return };
        let baseline = !self.seeded;
        let payloads = {
            let prev: &[darkmux_types::LoadedModel] = if baseline { &[] } else { &self.prev };
            crate::telemetry_sampler::lms_diff(prev, &cur)
        };
        for payload in payloads {
            emit(tag_lms_role(payload, &self.primary, &self.utility, baseline));
        }
        self.prev = cur;
        self.seeded = true;
    }
}

/// (#2641 follow-up review, MUST FIX 1) Construct the sampler's panic-safe
/// `StopFlagGuard` AND spawn the real `run_telemetry_sampler` thread
/// together, as ONE function — same shape and same reasoning as
/// `spawn_guarded_tailer` (see that function's own doc): a test calling
/// THIS exact function proves `dispatch()`'s own wiring rather than just
/// Drop semantics on a hand-rolled guard. See
/// `spawn_guarded_sampler_wiring_survives_a_real_thread_spawn` for the
/// red-prove.
#[allow(clippy::too_many_arguments)]
fn spawn_guarded_sampler(
    sampler_stop: &Arc<AtomicBool>,
    role_id: String,
    session: SessionId,
    execution: ExecutionId,
    model: String,
    compactor_model: Option<String>,
    utility_model: Option<String>,
    phase_id: Option<String>,
    host_out: PathBuf,
    record_context: Option<darkmux_flow::payload::RecordContext>,
    thermal_config: crate::thermal_governor::ThermalGovernorConfig,
    budget_pacer: Option<crate::budget::BudgetPacer>,
    local_stop: DispatchStop,
    polls_lmstudio: bool,
) -> (StopFlagGuard, thread::JoinHandle<(HostStats, HostExtras, crate::thermal_governor::ThermalLadderSummary)>) {
    let guard = StopFlagGuard(Arc::clone(sampler_stop));
    let stop = Arc::clone(sampler_stop);
    // (#2643) Named via `spawn_detached_named` — see its doc comment.
    let handle = crate::concurrent_dispatch::spawn_detached_named(move || {
        run_telemetry_sampler(
            stop,
            role_id,
            session,
            execution,
            model,
            compactor_model,
            utility_model,
            phase_id,
            host_out,
            record_context,
            thermal_config,
            budget_pacer,
            local_stop,
            polls_lmstudio,
        )
    });
    (guard, handle)
}

/// (#316) Whether the registry this dispatch runs on (`config_path`, else the
/// default search) has anything on LM Studio, so its sampler polls it. A
/// registry that cannot be loaded polls, as before.
fn registry_polls_lmstudio(config_path: Option<&str>) -> bool {
    darkmux_profiles::profiles::load_registry_quiet(config_path).map_or(true, |l| l.registry.needs_lmstudio())
}

/// The per-tier extras a governor's `dispatch.rest` carries beyond its
/// reason, state and pause flag.
#[derive(Default)]
struct RestExtra {
    /// A duty-cycle entry: the delay it instructs.
    delay_ms: Option<u64>,
    /// An episode-limit hold: how many times the machine reached `serious`.
    episode: Option<u64>,
    /// An episode-limit hold: what to check.
    checklist: Option<String>,
    /// An episode-limit hold: the command that continues the run.
    resume_hint: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn run_telemetry_sampler(
    stop_flag: Arc<AtomicBool>,
    role_id: String,
    session: SessionId,
    execution: ExecutionId,
    model: String,
    // (#1934) This dispatch's own declared compactor/utility model ids —
    // `None` when this dispatch runs no compaction, or utility-model
    // resolution came back empty. Used only to tag each `telemetry.lms`
    // load with its SEAT (`role_for_load`); never fed into selection or
    // loading logic.
    compactor_model: Option<String>,
    utility_model: Option<String>,
    phase_id: Option<String>,
    host_out: PathBuf,
    record_context: Option<darkmux_flow::payload::RecordContext>,
    // (#2947) Resolved by the caller, where a bad `pause_at`/`resume_at` is
    // an error the dispatch returns, rather than on this thread, which has
    // no way to refuse.
    thermal_config: crate::thermal_governor::ThermalGovernorConfig,
    // (#2902 step 5) An agentic-remote brain's endpoint budget, when it
    // counts (see `crate::budget::BudgetPacer`). `None` for a local brain.
    budget_pacer: Option<crate::budget::BudgetPacer>,
    // (#2925) Where a phase- or mission-scoped stop lands: this dispatch only.
    local_stop: DispatchStop,
    // (#316) Whether this dispatch's profile registry has anything on LM
    // Studio ([`registry_polls_lmstudio`]); `false` polls it not at all.
    polls_lmstudio: bool,
) -> (HostStats, HostExtras, crate::thermal_governor::ThermalLadderSummary) {
    let records = SamplerRecords { role_id, session, execution, model, phase_id, record_context };
    let mut sampler = DispatchSampler::start(
        &records,
        [compactor_model, utility_model],
        host_out,
        thermal_config,
        budget_pacer,
        local_stop,
        polls_lmstudio,
    );
    while !stop_flag.load(Ordering::SeqCst) {
        sampler.tick(&records);
        // Teardown mid-interval: return what was observed, never a
        // default. A killed or short dispatch still has real stats.
        if nap_until_stopped(&stop_flag) {
            break;
        }
    }
    sampler.finish()
}

/// Wait out the sample interval, but poll the stop flag every
/// `SAMPLER_POLL_INTERVAL` so teardown after `wait_with_output()`
/// is prompt (≤500ms) rather than blocking for a full 2s tick.
/// `true` when the stop flag was seen set before the interval ran out.
fn nap_until_stopped(stop_flag: &AtomicBool) -> bool {
    let mut slept = Duration::ZERO;
    while slept < TELEMETRY_SAMPLE_INTERVAL {
        if stop_flag.load(Ordering::SeqCst) {
            return true;
        }
        let nap = SAMPLER_POLL_INTERVAL.min(TELEMETRY_SAMPLE_INTERVAL - slept);
        thread::sleep(nap);
        slept += nap;
    }
    false
}

/// Who the sampler's records are about: this dispatch's identity, and the
/// crawl's provenance when it is a crawl unit.
struct SamplerRecords {
    role_id: String,
    session: SessionId,
    execution: ExecutionId,
    model: String,
    phase_id: Option<String>,
    record_context: Option<darkmux_flow::payload::RecordContext>,
}

impl SamplerRecords {
    /// (#2774 tiers 2/4) A governor's `dispatch.rest` decision, plus the
    /// per-tier extras: the duty-cycle events want to carry `delay_ms`, the
    /// tier-4 hold wants `episode`, and neither deserves a bespoke one-off
    /// closure. `level` is explicit (not always `Info`) because tier 4's hold
    /// is operator-actionable, not routine pacing telemetry.
    fn emit_rest_with_extra(&self, level: darkmux_flow::Level, reason: &str, state: &str, pause: bool, extra: RestExtra) {
        let mut payload = darkmux_flow::Payload::DispatchRest(DispatchRestPayload {
            reason: Some(reason.to_string()),
            state: Some(state.to_string()),
            pause: Some(pause),
            delay_ms: extra.delay_ms,
            episode: extra.episode,
            checklist: extra.checklist,
            resume_hint: extra.resume_hint,
            ..Default::default()
        });
        // (#2779) `simulated_host_source` when — and only when — this
        // decision was made on scenario readings. Absent on a real run, so
        // its PRESENCE alone answers "were these readings real".
        crate::host_source::stamp(&mut payload);
        merge_record_context(&mut payload, &self.record_context);
        let _ = darkmux_flow::record(crate::dispatch::build_dispatch_record(
            level,
            &self.role_id,
            &self.session,
            &self.execution,
            Some(&self.model),
            self.phase_id.as_deref(),
            payload,
        ));
    }

    fn emit_rest(&self, reason: &str, state: &str, pause: bool) {
        self.emit_rest_with_extra(darkmux_flow::Level::Info, reason, state, pause, RestExtra::default());
    }

    fn emit(&self, source: darkmux_flow::FlowSource, payload: darkmux_flow::Payload) {
        let _ = darkmux_flow::record(crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            source,
            &self.role_id,
            &self.session,
            &self.execution,
            Some(&self.model),
            self.phase_id.as_deref(),
            payload,
        ));
    }

    /// An operator-actionable gap, not routine telemetry: a `Warn` record,
    /// through `merge_record_context` so the crawl's own identifying fields
    /// (unit, source, sha, rule) ride along, same as `emit_rest`.
    fn emit_warning(&self, source: darkmux_flow::FlowSource, mut payload: darkmux_flow::Payload) {
        merge_record_context(&mut payload, &self.record_context);
        let _ = darkmux_flow::record(crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Warn,
            source,
            &self.role_id,
            &self.session,
            &self.execution,
            Some(&self.model),
            self.phase_id.as_deref(),
            payload,
        ));
    }
}

/// The dispatch-side telemetry sampler's state between ticks.
struct DispatchSampler {
    // (#2107) Relative to THIS sampler's own start, not wall-clock — the
    // reduction only needs the gaps BETWEEN samples, and a relative clock
    // makes `reduce_host_stats` testable with plain integers instead of
    // `SystemTime`.
    started: Instant,
    raw: Vec<HostSampleAt>,
    // (#2108) The power/thermal half of the same series, reduced by
    // `reduce_host_extras` at the end exactly as `raw` is by
    // `reduce_host_stats`. Kept as a SECOND list rather than widening
    // `HostSampleAt` so the cpu/mem/gpu reduction the envelope has emitted
    // since #2107 stays byte-identical.
    extras: Vec<HostExtraAt>,
    // Field order is drop order: the sampler lock is released before the
    // probe is dropped, as when both were this thread's own locals.
    // (#2413) See `DispatchSampler::start`.
    sampler_lock: Option<crate::host_sampler_lock::SamplerLockGuard>,
    // A probe PRIVATE to this dispatch: `cpu_pct` and every power rail are
    // counter deltas, so a probe of our own gives deltas that line up with
    // this sampler's own 2s cadence rather than with whoever sampled last.
    // Construction is ~80-100ms once; each sample is ~5-10ms.
    probe: crate::host_probe::HostProbe,
    host_out: PathBuf,
    thermal_stop_file: Option<PathBuf>,
    // (#2110/#2109 review finding 5) `Some(reason)` only when this dispatch
    // looked crawl-shaped but the STOP path came back `None` because
    // derivation failed (not because this simply isn't a crawl dispatch) —
    // see `stop_file_unresolved_reason`'s own doc for the distinction.
    thermal_stop_unresolved_reason: Option<&'static str>,
    governors: crate::governor_tick::GovernorPair,
    // (#2902 step 5) An agentic-remote brain's endpoint budget, when it
    // counts (see `crate::budget::BudgetPacer`). `None` for a local brain.
    budget_pacer: Option<crate::budget::BudgetPacer>,
    // (#2925) Where a phase- or mission-scoped stop lands: this dispatch only.
    local_stop: DispatchStop,
    machine_sampler_interval_ms: u64,
    // (#2413 review finding) The MEASURED write duration of the PREVIOUS
    // `machine.telemetry` emission — `None` until the first one has
    // happened. A record cannot honestly report its OWN write cost (the
    // write hasn't happened yet when the payload is built), so this stamps
    // last time's measured cost instead of a build-only proxy mislabeled
    // as "the write".
    prev_record_write_ms: Option<u64>,
    // (#2413 M2, review round 2) `at_ms` of the last `machine.telemetry`
    // EMISSION (not heartbeat) — feeds `telemetry_emission_due` so the
    // curve honors `machine_sampler_interval_ms` instead of the 2s outer
    // loop tick. `None` before the first emission.
    last_telemetry_emit_at_ms: Option<u64>,
    // (#1934, review round 2) `prev`/`seeded` and the role/baseline tagging
    // all moved into `LmsTelemetryTracker` — see its doc for why the state
    // machine lives behind an injected-effect seam instead of inline here.
    // (#316) `None` when nothing in the profile registry runs on LM Studio
    // (every model on the default engine or another unmanaged endpoint):
    // LM Studio is not polled at all, as on a machine without it.
    lms_tracker: Option<LmsTelemetryTracker>,
    // (N1 of the #2110/#2109 review) The REAL wall-clock gap since the
    // last thermal sample — NOT a hardcoded per-tick constant. A tick can
    // block far longer than TELEMETRY_SAMPLE_INTERVAL_MS (the
    // `lms list_loaded()` call can stall up to ~30s), and the whole
    // process can sleep/suspend between ticks — feeding a fixed 2000ms in
    // either case would under-report real elapsed time to the governor's
    // hysteresis/max-pause/heartbeat accounting, which could let a
    // thermal-critical pause's written_at_ms go stale past what the
    // runtime's own ceiling honors. `0` on the very first tick is correct
    // (there is no "last sample" yet).
    prev_thermal_at_ms: u64,
}

impl DispatchSampler {
    /// Everything the sampler sets up before its first tick, in the order
    /// it always ran: the probe, the stale pace file, the thermal governor
    /// and its start warnings, the STOP path, the battery governor, the
    /// host source's warning, and the machine sampler lock.
    fn start(
        records: &SamplerRecords,
        utility_ids: [Option<String>; 2],
        host_out: PathBuf,
        thermal_config: crate::thermal_governor::ThermalGovernorConfig,
        budget_pacer: Option<crate::budget::BudgetPacer>,
        local_stop: DispatchStop,
        polls_lmstudio: bool,
    ) -> Self {
        let started = Instant::now();
        let probe = crate::host_probe::HostProbe::new();
        // (N6 of the #2110/#2109 review) Clear any pace.json already sitting
        // in this out-dir BEFORE the sampler's first tick — see
        // `clear_stale_pace_file`'s own doc for why.
        clear_stale_pace_file(&host_out);
        let record_context = records.record_context.as_ref();
        let thermal_governor = start_thermal_governor(thermal_config, &records.session, record_context);
        let thermal_stop_file = crate::thermal_governor::stop_file_path_from_record_context(record_context);
        let thermal_stop_unresolved_reason = crate::thermal_governor::stop_file_unresolved_reason(record_context);
        // (#2706) The battery governor rides this SAME tick — the probe
        // already reads `sample.battery` every 2s, so no separate poller is
        // needed, exactly as the thermal governor rides the thermal half.
        //
        // `pause_supported(true)`: this sampler exists only on the
        // CONTAINER-backed dispatch path (its caller `spawn_guarded_sampler`
        // is reached after a `child` is spawned), whose pause is an in-memory
        // rest at a turn boundary — `runtime/src/pace.rs`'s bounded ≤2s poll
        // loop, which keeps the whole conversation in memory and continues
        // from exactly where it rested. That run type CAN be resumed, so it
        // is allowed to pause. A run type that could not would pass `false`
        // and get `BatteryEvent::PauseUnsupported` instead of a park it could
        // not leave.
        let battery_governor =
            crate::power_policy::BatteryGovernor::new(crate::power_policy::PowerPolicyConfig::from_env());
        // (#2779) The two governors tick THROUGH the shared seam, not as two
        // inline calls here. The order, the `is_pausing` gate and the one-clock
        // rule live in `governor_tick::GovernorPair::tick` so a scenario test
        // proves the REAL wiring rather than a reimplementation of it — see
        // that module's doc for the F1 inversion it exists to keep proven.
        let governors = crate::governor_tick::GovernorPair::new(thermal_governor, battery_governor);
        // (#2779) A simulated host source is never silent. Same surface and
        // same shape as the ladder's disarm notes, rendered off
        // `host_source::provenance()` so doctor and the dispatch cannot
        // disagree about what is driving the readings.
        if let Some(warning) = crate::host_source::provenance().warning() {
            eprintln!("darkmux: ⚠ host source — {warning}");
        }
        // (#2413) This dispatch is, by definition, LIVE for as long as this
        // sampler thread runs — so if it becomes the machine's singleton host
        // sampler, it always emits at the base `host_sampler_interval_ms()`
        // cadence (never the daemon's idle 10x backoff, which exists only
        // because the DAEMON runs when nothing may be live). `try_acquire`
        // returns `None` when a daemon (or another dispatch) already holds a
        // fresh lock — in that case this dispatch emits NO `machine.telemetry`
        // records at all, matching the rule "at most one emitter per machine."
        // The guard lives in the sampler's state: RAII releases it on every
        // exit from `run_telemetry_sampler` (normal return, a stop seen
        // mid-interval, or a panic-unwind through it), same lifecycle
        // contract as every other bookend guard in this codebase.
        let machine_sampler_interval_ms = darkmux_types::config_access::host_sampler_interval_ms();
        let sampler_lock = if machine_sampler_interval_ms > 0 {
            crate::host_sampler_lock::try_acquire("dispatch", machine_sampler_interval_ms)
        } else {
            None
        };
        // (#2914) One utility seat, under every id this dispatch declared for
        // it: the compactor's resolved wire id and the binding (normally the same
        // model; a pinned compactor that differs still shares the seat).
        let lms_tracker = polls_lmstudio
            .then(|| LmsTelemetryTracker::new(records.model.clone(), utility_ids.into_iter().flatten().collect()));
        Self {
            started,
            raw: Vec::new(),
            extras: Vec::new(),
            sampler_lock,
            probe,
            host_out,
            thermal_stop_file,
            thermal_stop_unresolved_reason,
            governors,
            budget_pacer,
            local_stop,
            machine_sampler_interval_ms,
            prev_record_write_ms: None,
            last_telemetry_emit_at_ms: None,
            lms_tracker,
            prev_thermal_at_ms: 0,
        }
    }

    /// One tick: the lms deltas, one host reading, what the governors and
    /// the budget pacer decide on it, the reading recorded for the
    /// reduction, and the machine-scoped curve.
    fn tick(&mut self, records: &SamplerRecords) {
        // lms load/unload deltas — the seed/diff rule, the `role`/`baseline`
        // tagging, and the skip-on-failed-probe behavior all live in
        // `LmsTelemetryTracker::tick` so they are unit-testable without a
        // live `lms` or a live flow sink. Nothing but the wiring is here.
        if let Some(tracker) = self.lms_tracker.as_mut() {
            tracker.tick(&|| engine::lmstudio().loaded(), &|payload| {
                records.emit(darkmux_flow::FlowSource::Lms, darkmux_flow::Payload::TelemetryLms(payload))
            });
        }

        // Host system load — CPU / RAM / GPU utilization%, plus (#2108) the
        // per-cluster frequency, power and thermal state the same probe
        // reads for free. Inference runs in LMStudio (off-container), so the
        // load worth watching is the HOST's, not the runtime container's
        // (which idles waiting on the model and reads ~0 — the
        // wrong-question problem, #814/#1064). Each read is best-effort and
        // unprivileged; a tick emits whichever fields succeed.
        let sample = self.probe.sample();
        let at_ms = self.started.elapsed().as_millis() as u64;
        // (N1 of the #2110/#2109 review) REAL elapsed since the last
        // thermal tick, not TELEMETRY_SAMPLE_INTERVAL_MS — see
        // `prev_thermal_at_ms`'s own doc for why the constant was
        // wrong. `saturating_sub` on two `started.elapsed()` reads is
        // monotonic (never underflows) regardless of how long this
        // iteration's earlier work (the lms diff above) took.
        let thermal_elapsed_ms = at_ms.saturating_sub(self.prev_thermal_at_ms);
        self.prev_thermal_at_ms = at_ms;
        // (#2779) BOTH governors decide here, through the shared seam — the
        // order, the `is_pausing` gate and the one-clock rule are the
        // seam's, not this loop's. This loop reports what they decided.
        let tick_events = self.governors.tick(
            &crate::host_source::HostReading {
                thermal: sample.thermal.clone(),
                battery: sample.battery,
            },
            thermal_elapsed_ms,
            &self.host_out,
            self.thermal_stop_file.as_deref(),
            self.budget_pacer.as_ref().is_some_and(crate::budget::BudgetPacer::is_pausing),
        );
        // Every state change (pause/resume/breaker) is a
        // `dispatch.rest`-family flow record, so a slowed or stopped run
        // is attributable on the flow stream.
        if let Some(event) = tick_events.thermal {
            self.on_thermal_event(records, event);
        }
        // (#2706) The battery governor's decision for this tick — made in
        // `governors.tick` above, fed the SAME reading and the SAME
        // measured `thermal_elapsed_ms` the thermal governor got (one
        // clock, so their heartbeat accounting can never disagree), and
        // gated on the thermal governor's POST-decision `is_pausing`.
        //
        // (#2774 review F1 / #2779) That gate is deliberately `is_pausing`,
        // NOT `is_pacing` — and it now lives in
        // `governor_tick::GovernorPair::tick` rather than inline here, so
        // a scenario test can prove it. See that module's doc for what the
        // `is_pacing` version cost: a live battery-critical pause rewritten
        // to `pause: false` for the whole duration of a duty-cycle episode,
        // the run still working, the battery still draining.
        //
        // A machine with NO battery decides nothing at all: `sample.battery`
        // is `None` on a desktop, and the governor's first act is to return
        // on that — before any config read, threshold comparison or file
        // write.
        if let Some(event) = tick_events.battery {
            on_battery_event(records, event);
        }
        self.pace_budget(records, thermal_elapsed_ms);
        self.record_host_sample(at_ms, &sample);
        self.machine_telemetry_tick(at_ms, &sample);
    }

    fn on_thermal_event(&self, records: &SamplerRecords, event: crate::thermal_governor::ThermalEvent) {
        match event {
            crate::thermal_governor::ThermalEvent::Paused { state } => {
                records.emit_rest("thermal", &state, true);
            }
            crate::thermal_governor::ThermalEvent::Resumed { state } => {
                records.emit_rest("thermal", &state, false);
            }
            crate::thermal_governor::ThermalEvent::Breaker { state } => {
                self.on_thermal_breaker(records, &state);
            }
            crate::thermal_governor::ThermalEvent::DutyCycleEntered { state, delay_ms } => {
                // (#2774 tier 2) `pause: false` — this is NOT a rest
                // the run stops for; it is the duty-cycle instruction
                // itself. `delay_ms` rides the SAME `dispatch.rest`
                // record family so a reader watching that one action
                // string sees every pacing decision, tier 2 included.
                records.emit_rest_with_extra(
                    darkmux_flow::Level::Info,
                    "thermal-duty-cycle",
                    &state,
                    false,
                    RestExtra { delay_ms: Some(delay_ms), ..Default::default() },
                );
            }
            crate::thermal_governor::ThermalEvent::DutyCycleExited { state } => {
                records.emit_rest("thermal-duty-cycle", &state, false);
            }
            crate::thermal_governor::ThermalEvent::OperatorHold { state, episode } => {
                self.hold_for_operator(records, &state, episode);
            }
        }
    }

    fn on_thermal_breaker(&self, records: &SamplerRecords, state: &str) {
        records.emit_rest("thermal-critical", state, true);
        // (#2110/#2109 review finding 5, widened by #2456) Two
        // DISTINCT ways the breaker can fail to stop a crawl,
        // both surfaced through the same warning shape because
        // from the operator's point of view they mean the
        // same thing — "the breaker tried and could not write
        // a STOP" — and both must be LOUD, never a silent
        // no-op that lets the crawl keep dispatching units
        // past a tripped breaker with no trace of why:
        //
        // - No trustworthy STOP path could even be DERIVED
        //   (finding 5's original case — never write one at a
        //   guessed path).
        // - A path WAS derived, but the write itself was
        //   REFUSED (#2456 — a symlink was sitting at the path
        //   or its parent).
        //
        // The two are DISTINGUISHABLE in the record — `cause`
        // is `"path_underivable"` vs `"write_refused"` — because
        // the remedies differ sharply: the first is a crawl
        // `record_context` bug, the second means something is
        // sitting at the STOP path as a symlink and wants an
        // operator to go LOOK. The selection lives in
        // `thermal_governor::stop_unresolved_cause` (a pure,
        // unit-tested function) rather than inline here: this
        // sampler runs on its own thread inside a live dispatch
        // and no test reaches it, so an inline version was
        // pinned by nothing.
        self.warn_stop_unresolved(records, state);
        // (#2774 tier 5) A literal `critical` OS thermal state
        // — not the speed-limit-sustained trigger, and not the
        // pre-existing max-pause-exceeded-while-paused
        // escalation, both of which also reach this arm — gets
        // the operator's own "hard stop plus eject" treatment
        // on top of the breaker's existing pause+STOP-file
        // behavior. Scoped to the literal state name (the
        // issue's own condition), deliberately NOT widened to
        // the speed-limit trigger: that one is a proxy signal,
        // this is the hardware's own worst-case report.
        //
        // (#2774 review C6) **What "hard stop" reaches, stated
        // exactly:** THIS dispatch (the pace file pauses it)
        // and, if this is a crawl unit, that crawl's remaining
        // units (the STOP file the breaker wrote).
        // Plus every `darkmux:`-namespaced resident on
        // this host, which the eject below releases. It does
        // NOT reach other concurrent dispatches, other
        // missions, or the fleet: a MACHINE-WIDE thermal
        // broadcast is #2774's open half and is not built.
        // An earlier wording here said "no question asked,"
        // which read as a claim about scope it never had.
        if state == "critical" {
            let trip_wall = SystemTime::now();
            tier5_eject_on_critical(&self.host_out, trip_wall, &|payload| {
                records.emit(darkmux_flow::FlowSource::Thermal, payload)
            });
        }
    }

    /// (#2774 tier 4) The episode-limit hold: told to the operator on
    /// stderr and in a `Warn` rest record, then the same STOP warning the
    /// breaker gives.
    fn hold_for_operator(&self, records: &SamplerRecords, state: &str, episode: u32) {
        // (#2774 tier 4) LOUD and operator-actionable, never a
        // diagnosis (CLAUDE.md: darkmux describes, never
        // adjudicates) — the checklist names things to CHECK,
        // it does not assert what is wrong. `resume_hint` names
        // the concrete, already-wired mechanism
        // (`--resume-from`, #2114 follow-up) rather than
        // leaving the operator to guess how to continue.
        let checklist = "worth checking: ambient temperature / air conditioning, an external \
             fan or active cooling on this machine, proximity to other hot machines, and \
             airflow obstruction";
        // (#2774 review F2) Built from this dispatch's OWN
        // the host-only origin record — the same file the resume gate
        // reads — so the command the operator pastes is one
        // darkmux accepts. The earlier bare
        // `--resume-from <dir>` form was refused by
        // `validate_resume_checkpoint` for every dispatch; see
        // `resume_hint_from_origin`'s own doc.
        let resume_hint =
            resume_hint_from_origin(&self.host_out, &records.role_id);
        // (#2774 round-3 C9) "this mission", not "this run":
        // F5 made the episode count MISSION-scoped (seeded
        // across dispatches from the ladder-state file), so a
        // unit whose own governor saw exactly one episode
        // legitimately prints "2 time(s)". The old wording made
        // that read as a bug in the count.
        eprintln!(
            "darkmux: this machine reached `serious` {episode} time(s) this mission — \
             pausing indefinitely, no further turns until you say to. {checklist}. \
             To continue: {resume_hint}"
        );
        records.emit_rest_with_extra(
            darkmux_flow::Level::Warn,
            "thermal-episode-limit",
            state,
            true,
            RestExtra {
                episode: Some(u64::from(episode)),
                checklist: Some(checklist.to_string()),
                resume_hint: Some(resume_hint),
                ..Default::default()
            },
        );
        // (#2774 tier 4) Tier 4 also drops the crawl's STOP
        // file (see `enter_paused`'s own doc) — same
        // "the breaker tried and could not stop the crawl"
        // warning shape the Breaker arm uses, reused
        // rather than re-derived, since both mean the same
        // thing to an operator reading the flow stream.
        self.warn_stop_unresolved(records, state);
    }

    /// (N3, final re-check) The breaker (or the tier-4 hold) could not stop
    /// the crawl: say why, as a `Warn` — this is an operator-actionable gap,
    /// not routine telemetry.
    fn warn_stop_unresolved(&self, records: &SamplerRecords, state: &str) {
        let unresolved = crate::thermal_governor::stop_unresolved_cause(
            self.thermal_stop_file.as_deref(),
            self.thermal_stop_unresolved_reason,
            self.governors.thermal.last_stop_write_error(),
        );
        if let Some((cause, reason)) = unresolved {
            let payload = thermal_stop_unresolved_payload(
                cause.as_str(),
                reason,
                state,
                crate::host_source::provenance(),
            );
            records.emit_warning(darkmux_flow::FlowSource::Thermal, payload);
        }
    }

    /// (#2902 step 5) The endpoint budget of an agentic-remote brain,
    /// whose calls the runtime makes inside the container: under `wait`
    /// a full window pauses the runtime between turns through the pace
    /// file (reason `budget`), yielding to a thermal or battery pause
    /// that already holds it. Decided AFTER both governors, so it reads
    /// their post-decision state; reported as `dispatch.rest` like theirs.
    fn pace_budget(&mut self, records: &SamplerRecords, thermal_elapsed_ms: u64) {
        let Some(pacer) = self.budget_pacer.as_mut() else { return };
        let others = self.governors.other_pacing();
        let caller = crate::budget::BudgetCaller {
            role_id: Some(&records.role_id),
            session: &records.session,
            execution: &records.execution,
            model: Some(&records.model),
            phase_id: records.phase_id.as_deref(),
            profiles_file: None,
        };
        let event =
            crate::budget::with_env(|env| pacer.on_tick(thermal_elapsed_ms, &self.host_out, &others, &caller, env));
        match event {
            Some(crate::budget::PacerEvent::Paused { state }) => {
                records.emit_rest(crate::budget::PACE_REASON, &state, true)
            }
            Some(crate::budget::PacerEvent::Resumed { state }) => {
                records.emit_rest(crate::budget::PACE_REASON, &state, false)
            }
            Some(crate::budget::PacerEvent::Stopped { reason }) => {
                // (#2902 step 5 review MF1) The run was stopped while the
                // pacer held it (`mission abort` writes only terminal state;
                // this is where it reaches a paused container). End it
                // the way an interrupt does, for THIS dispatch only (#2925): the
                // tailer kills this container on the stop, and the launcher
                // takes its abort path. The process-global interrupt flag is
                // not touched: it would end every other phase's dispatch. The
                // pace file still says pause, so no turn goes out first.
                self.local_stop.request(reason);
            }
            None => {}
        }
    }

    /// Keep the tick's readings for the end-of-run reduction.
    fn record_host_sample(&mut self, at_ms: u64, sample: &crate::host_probe::HostSampleFull) {
        // (#2107) Record the raw reading, timestamped against this
        // sampler's own clock. The REDUCTION (peak/mean/p95/duty) is a
        // pure fold over `raw` computed once at the end
        // (`reduce_host_stats`) — this loop's only job is to capture
        // what was observed, not to fold it live, so the reduction
        // logic has exactly one implementation, shared with the unit
        // tests that drive it directly.
        self.raw.extend(host_sample_at(at_ms, sample));
        // (#2108) Recorded on EVERY tick, including one where cpu/mem/gpu
        // all failed: a tick that read power but not utilization is still a
        // power measurement, and `reduce_host_extras` skips the `None`s
        // rather than zeroing them. Deliberately NOT emitted as a flow
        // record — the live telemetry stream's `{cpu,mem,gpu}` payload is a
        // viewer contract, and widening it is a schema change with no
        // consumer yet; the reduction reaches the envelope instead.
        self.extras.extend(host_extra_at(at_ms, sample));
    }

    /// (#2413) The machine-scoped `machine.telemetry` curve — emitted
    /// ONLY when this dispatch is the machine's singleton host sampler
    /// (no daemon, and no other dispatch, currently holds the lock).
    /// Every tick, never every Nth: unlike the retired per-dispatch
    /// curve, a dispatch-owned sampler exists only because a dispatch
    /// (itself) is live, so there is no idle backoff to apply here —
    /// that only makes sense for the DAEMON's sampler (see
    /// `darkmux-serve::host_sampler`), which keeps running when nothing
    /// is live. `heartbeat` returning `false` means another process won
    /// a steal race; drop the guard so this loop stops trying (and lets
    /// whoever won be the sole emitter, per the "at most one" rule).
    fn machine_telemetry_tick(&mut self, at_ms: u64, sample: &crate::host_probe::HostSampleFull) {
        if let Some(guard) = self.sampler_lock.as_ref() {
            if guard.heartbeat(self.machine_sampler_interval_ms) {
                self.emit_machine_telemetry(at_ms, sample);
            } else {
                self.sampler_lock = None;
            }
        } else if self.machine_sampler_interval_ms > 0 {
            // (#2413 C1) Retry every tick even after failing (or never
            // holding) the lock — a file read every `TELEMETRY_SAMPLE_
            // INTERVAL_MS` (2s) is cheap, and it means a live dispatch
            // takes over the machine's sampler role as soon as whoever
            // held it (typically the daemon) dies mid-run, instead of the
            // machine going emitter-less until this dispatch happens to
            // restart. `0` (disabled) never retries, matching the initial
            // acquire's own `> 0` gate.
            // (#2413 C2, and round 3 MF1) This is the SAME "opportunistic,
            // usually-declined" shape as the daemon's own per-tick retry
            // (see `darkmux-serve::host_sampler`'s identical comment) —
            // `try_acquire` never records a routine decline as contention
            // (the channel is retired; see `host_sampler_lock`'s module
            // doc), so this call is exactly as quiet as the initial
            // acquire.
            self.sampler_lock = crate::host_sampler_lock::try_acquire("dispatch", self.machine_sampler_interval_ms);
            if self.sampler_lock.is_some() {
                // Fresh acquisition: the next tick's heartbeat branch
                // above will find `last_telemetry_emit_at_ms` still
                // reflecting whatever it was before (`None` at dispatch
                // start, or a stale past value if we previously held and
                // lost the lock) — either way `telemetry_emission_due`
                // treats a `None` as always-due, and a stale `Some` from
                // long before `at_ms` also reads as due, so the newly
                // reacquired sampler emits promptly rather than waiting a
                // full stale interval.
                self.last_telemetry_emit_at_ms = None;
            }
        }
    }

    /// One `machine.telemetry` emission, when one is due.
    fn emit_machine_telemetry(&mut self, at_ms: u64, sample: &crate::host_probe::HostSampleFull) {
        // (#2413 M2 / round 3 MF2) The outer loop ticks every
        // `TELEMETRY_SAMPLE_INTERVAL_MS` (2s) — right for the lms
        // diffs and thermal governor, which want fine-grained
        // sampling, but wrong for the `machine.telemetry` curve,
        // which must honor the operator's `host_sampler_interval_ms`
        // knob (`machine_sampler_interval_ms` here) or it silently
        // emits ~2.5x more records than its own `interval_ms` field
        // claims. The heartbeat still runs every tick (cheap,
        // keeps the lock's staleness window nowhere near tripping);
        // only the flow-record emission itself is gated — decided
        // and built by `maybe_build_machine_telemetry_record`
        // (extracted so this call site is directly testable with a
        // fake clock; see that function's own test).
        //
        // (#2111 review finding, kept) `at_ms` is RELATIVE to
        // this sampler's own start (`started.elapsed()`) — correct
        // for the reduction math and the thermal governor's gap
        // timing, but wrong for a flow record's `sampled_at_ms`:
        // `machine.thermal` (the daemon sampler) and
        // `/machine/resources` both stamp real UNIX epoch ms, so a
        // relative offset here would read as 1970 next to either
        // of them on a chart. `epoch_ms_now()` is the one shared
        // wall-clock read every `sampled_at_ms` producer uses.
        let sampled_at_epoch_ms = crate::host_probe::epoch_ms_now();
        let Some((mut rec, new_last_emit_at_ms)) = maybe_build_machine_telemetry_record(
            self.last_telemetry_emit_at_ms,
            at_ms,
            sampled_at_epoch_ms,
            self.machine_sampler_interval_ms,
            sample,
        ) else {
            return;
        };
        // (CLAUDE.md "samplers stamp their own cost") This
        // record's OWN write hasn't happened yet — it can't
        // honestly report its own cost — so it carries the
        // PREVIOUS emission's measured write duration instead.
        // `None` on the first emission (no previous write to
        // report).
        if let (Some(ms), Some(darkmux_flow::Payload::MachineTelemetry(p))) =
            (self.prev_record_write_ms, rec.payload.as_mut())
        {
            p.prev_record_write_ms = Some(ms);
        }
        let write_start = Instant::now();
        let _ = darkmux_flow::record(rec);
        self.prev_record_write_ms = Some(write_start.elapsed().as_millis() as u64);
        self.last_telemetry_emit_at_ms = Some(new_last_emit_at_ms);
    }

    /// The run's readings, reduced: what was observed, never a default.
    fn finish(self) -> (HostStats, HostExtras, crate::thermal_governor::ThermalLadderSummary) {
        (
            reduce_host_stats(&self.raw),
            reduce_host_extras(&self.extras, Some(TELEMETRY_SAMPLE_INTERVAL_MS)),
            self.governors.thermal.ladder_summary(),
        )
    }
}

/// (#2110/#2109) The thermal governor/breaker — see its module doc — built
/// for this dispatch, with its start warnings printed.
fn start_thermal_governor(
    thermal_config: crate::thermal_governor::ThermalGovernorConfig,
    session: &SessionId,
    record_context: Option<&darkmux_flow::payload::RecordContext>,
) -> crate::thermal_governor::ThermalGovernor {
    // `stop_file` resolves once, up front: the crawl `STOP` path (if this
    // dispatch is a crawl unit) never changes mid-dispatch.
    // (#2454) `.owned_by` stamps this mission into any STOP file the
    // breaker drops, so the NEXT mission on the same workspace can tell a
    // previous run's thermal event from its own and is not refused by it
    // forever — nothing removes that file. See `thermal_governor::
    // stop_file_body`.
    // (#2774 review F5) `.seeded_from_mission` is what makes the ratchet
    // and the episode count mean the whole crawl MISSION, not just this
    // one dispatch: `ThermalGovernor` is constructed fresh per `dispatch()`
    // call, and a crawl mission calls `dispatch()` once per unit — without
    // this, "the delay doubles for the rest of the run" and "the Nth
    // `serious` episode" would both silently reset every single unit.
    let thermal_ladder_state_file =
        crate::thermal_governor::ladder_state_file_path_from_record_context(record_context);
    let thermal_governor =
        crate::thermal_governor::ThermalGovernor::new(thermal_config)
            .owned_by(session.mission_id())
            .seeded_from_mission(thermal_ladder_state_file.as_deref());
    // (#2774 round-3 MF1) A `pause_at`/`resume_at` pair that leaves a tier
    // no usable band runs that tier not at all. `darkmux doctor` warns
    // about the config itself, but an operator who never ran doctor would
    // otherwise watch a hot machine simply never pace and have no way to
    // know why — the exact "never wonder where a decision came from"
    // failure operator sovereignty (#44) exists to prevent. Says it at
    // dispatch start, not per sample.
    //
    // (#2774 round-4) Reports whatever the governor's OWN bands value says
    // is disarmed, rather than restating one hardcoded reason. Round 3's
    // version was gated on the WHOLE ladder being disarmed and phrased for
    // a single cause, so it stayed silent for both of round 4's findings: a
    // typo'd `pause_at` (which used to rank above `critical` and therefore
    // "armed" the ladder, silencing this very warning), and `resume_at =
    // nominal` (which disarms tier 2 alone). These are the same notes
    // doctor renders, so the two surfaces cannot disagree.
    //
    // (#2774 round-9 MF1) …and the COMPOSITION of those lines moved onto
    // the governor itself (`dispatch_start_warnings`), for the same
    // reason the notes did. The sentence printed here used to assert
    // unconditionally that "The breaker … still runs", with no
    // `min_cpu_speed_limit_pct` check anywhere on this path — so a floor
    // above the reading's own 100% ceiling (a breaker that trips on every
    // dispatch of a cold machine) was disclosed by neither this surface
    // nor doctor. This loop now prints whatever the governor says its
    // config earns, and the `enabled` gate lives in there too so the two
    // cannot drift apart.
    for line in thermal_governor.dispatch_start_warnings() {
        eprintln!("{line}");
    }
    thermal_governor
}

/// (#2706) The battery governor's decision for one tick, reported: a rest
/// record, or a `Warn` when a pause was asked for and this run cannot take
/// one.
fn on_battery_event(records: &SamplerRecords, event: crate::power_policy::BatteryEvent) {
    // The `state` string carries BOTH numbers the decision was made
    // on (the observation and the operator's floor), or for a blind
    // probe the charge it is holding at (#3074), so the flow record
    // answers "why did this rest" without a reader having to go look
    // up the config that was in force at the time.
    if let Some((level, state, pause)) = event.rest_decision() {
        records.emit_rest_with_extra(
            level,
            crate::power_policy::PACE_REASON,
            &state,
            pause,
            RestExtra::default(),
        );
    } else if let crate::power_policy::BatteryEvent::PauseUnsupported { charge_pct, floor_pct } = event {
        // WARN, not Info: the operator asked for a pause and is
        // not getting one. Loud beats quiet — a silent
        // non-pause is exactly the "silently disables itself"
        // failure #2706 exists to prevent. Names the numbers
        // and the field, and gives no advice, same contract as
        // the start refusal.
        let payload = battery_pause_unsupported_payload(
            charge_pct,
            floor_pct,
            crate::host_source::provenance(),
        );
        records.emit_warning(darkmux_flow::FlowSource::Battery, payload);
    }
}

/// (#2107) The utilization half of one reading, for `reduce_host_stats`:
/// `None` when the probe read none of cpu, mem or gpu.
fn host_sample_at(at_ms: u64, sample: &crate::host_probe::HostSampleFull) -> Option<HostSampleAt> {
    (sample.cpu_pct.is_some() || sample.mem_pct.is_some() || sample.gpu_pct.is_some()).then_some(HostSampleAt {
        at_ms,
        cpu: sample.cpu_pct,
        mem: sample.mem_pct,
        gpu: sample.gpu_pct,
    })
}

/// (#2108) The power/thermal half of one reading, for `reduce_host_extras`:
/// `None` when the probe read neither.
fn host_extra_at(at_ms: u64, sample: &crate::host_probe::HostSampleFull) -> Option<HostExtraAt> {
    (sample.power.is_some() || sample.thermal.is_some()).then(|| HostExtraAt {
        at_ms,
        power: sample.power,
        thermal: sample.thermal.clone(),
    })
}

/// State machine for tailing `trajectory.jsonl`. Tracks the file offset,
/// Drain complete (newline-terminated) lines from a byte buffer,
/// returning each as a decoded `String`. The buffer is mutated in
/// place: drained line bytes are removed; any partial tail without a
/// trailing `\n` stays in the buffer for the next call.
///
/// Decoding via `from_utf8_lossy` happens ONCE per complete line —
/// never on a partial read. This is the load-bearing invariant for
/// #329: multi-byte UTF-8 sequences (emoji, CJK) that straddle a
/// read boundary stay intact across calls. Pre-fix, the buffer was a
/// `String` with per-poll `from_utf8_lossy(&buf)`, which replaced
/// any partial multi-byte tail with U+FFFD and silently corrupted
/// the subsequent JSON payload.
///
/// Empty lines are skipped (matches the pre-fix loop's semantics).
fn drain_complete_lines_from_bytes(pending: &mut Vec<u8>) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(nl) = pending.iter().position(|&b| b == b'\n') {
        // Drain through and including the newline; line content is
        // everything before the newline byte.
        let line_bytes: Vec<u8> = pending.drain(..=nl).collect();
        let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]).into_owned();
        if !line.is_empty() {
            out.push(line);
        }
    }
    out
}

/// (#1959, revised — no bespoke per-finding action; `record_context`
/// rides EVERY tailer/bookend record instead) Merge `record_context` under
/// `payload.context` — provenance a dispatch caller supplied (the crawl
/// launcher's `workspace`/`source`/`sha`/`rule`/`unit`) that no runtime
/// signal can derive on its own. Applied uniformly wherever a flow record
/// leaves this dispatch's surface: the `dispatch start`/`dispatch
/// complete`/`dispatch error` bookends (call sites in `dispatch()`) and
/// every `TailerState`-emitted record (`dispatch.tool`, `dispatch.turn`,
/// `dispatch.checkpoint`, `telemetry.*`, …, via `emit`/`emit_telemetry`).
/// One nested key so it can never collide with a record's own top-level
/// fields. A `None` context, or a payload type with no `context` field, is a
/// no-op — never a partial/corrupted merge.
/// The container path's `dispatch.start` payload, from the runtime metadata
/// [`dispatch_start_payload`] built. Split out (#3125) so the `beats` promise,
/// the one fact a reader needs to read this dispatch's lost beat as its end,
/// is tested without Docker.
fn container_start_payload(
    mut payload: DispatchStartPayload,
    endpoint_label: Option<&str>,
    resume_from: Option<&std::path::Path>,
    session_emitter: Option<&darkmux_flow::session_presence::SessionEmitter>,
    record_context: &Option<darkmux_flow::payload::RecordContext>,
) -> darkmux_flow::Payload {
    // (#1187 follow-up) Mirror `dispatch_unmanaged`'s `"endpoint": label` field —
    // its absence, not just its presence, is meaningful to the viewer (no
    // field ⇒ rendered as local LMStudio), so this must be set whenever the
    // container's brain is actually remote.
    if let Some(label) = endpoint_label {
        payload.endpoint = Some(label.to_string());
    }
    // (#2114 follow-up) Resume provenance the viewer/flow log render —
    // names the SOURCE dir (the prior dispatch's host_out), distinct from
    // this dispatch's own `out_dir` (recorded elsewhere on the result).
    // Absence ⇒ this dispatch started fresh, same convention as `endpoint`
    // above.
    if let Some(resume_from) = resume_from {
        payload.resumed_from = Some(resume_from.display().to_string());
    }
    // (#3125) The beat this dispatch publishes, promised on its start.
    payload.beats = darkmux_flow::session_presence::beats(session_emitter);
    // (#1959) Provenance the runtime can't derive on its own (the crawl
    // launcher's workspace/source/sha/rule/unit) — see `merge_record_context`'s
    // own doc. A no-op for every caller that leaves `DispatchOpts::record_context`
    // unset.
    let mut payload = darkmux_flow::Payload::DispatchStart(payload);
    merge_record_context(&mut payload, record_context);
    payload
}

fn merge_record_context(payload: &mut darkmux_flow::Payload, record_context: &Option<darkmux_flow::payload::RecordContext>) {
    if let Some(ctx) = record_context {
        payload.attribute_context(ctx);
    }
}

/// (#2869) Most bytes one tailer poll reads. A long trajectory streams
/// across polls; a sparse or runaway one cannot make the host allocate its
/// whole claimed size.
const TAILER_MAX_POLL_BYTES: u64 = 8 * 1024 * 1024;

/// (#2869) Longest trajectory line the tailer will carry across polls.
/// Real events are bounded far below this; a line past it is dropped.
const TAILER_MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

/// (#2869) Most polls the tailer's final drain makes after stop.
const TAILER_MAX_DRAIN_POLLS: usize = 128;

/// any partial-line tail bytes carried across polls, and the last
/// heartbeat instant for rate limiting.
///
/// (#2869) The trajectory file is model-writable, so its size is not a
/// number the host may trust: one poll reads at most
/// [`TAILER_MAX_POLL_BYTES`], and an unterminated line longer than
/// [`TAILER_MAX_PENDING_BYTES`] is dropped (one warning) rather than
/// buffered without bound.
struct TailerState {
    trajectory_path: PathBuf,
    /// (#2869) Set once the tailer has warned that the trajectory file was
    /// refused (a symlink, a non-regular file, a swapped directory), so a
    /// 250ms poll loop warns once, not four times a second.
    trajectory_refusal_warned: bool,
    /// (#2869) Most bytes one poll reads (`TAILER_MAX_POLL_BYTES`).
    max_poll_bytes: u64,
    /// (#2869) Largest unterminated line the tailer carries across polls
    /// (`TAILER_MAX_PENDING_BYTES`).
    max_pending_bytes: usize,
    /// (#2869) Skipping the remainder of an oversize line until its newline.
    discarding_line: bool,
    /// (#2869) The oversize-line warning has been given (once per tailer).
    pending_overflow_warned: bool,
    offset: u64,
    /// Trailing partial line carried from one poll to the next when the
    /// file ends mid-line (a write was in progress at our read).
    ///
    /// Raw bytes — NOT a string. Multi-byte UTF-8 characters (emoji,
    /// CJK) can split across `poll_and_emit` rounds; decoding via
    /// `from_utf8_lossy` on partial bytes would emit U+FFFD
    /// replacement chars and silently corrupt the JSON payload (#329).
    /// We accumulate bytes here and decode per-line, after the
    /// trailing newline arrives.
    pending: Vec<u8>,
    /// (#2863) Turns whose generation time a `dispatch.turn` record already
    /// carried.
    generation_reported: std::collections::HashSet<u64>,
    session: SessionId,
    /// The execution every record this tailer writes is about.
    execution: ExecutionId,
    role_id: String,
    model: String,
    /// (#2265) The profile this dispatch resolved to, when one did. Names the
    /// proposer on a mod this execution's `create_mod` call records.
    profile: Option<String>,
    /// (#2265, 5.0) `DispatchOpts::finding_sites`: stamped onto the findings
    /// this execution records, never onto its flow records.
    finding_sites: Option<serde_json::Value>,
    /// (#714) Mission/phase this dispatch belongs to (when phase-bound),
    /// stamped onto every per-event flow record so they group under the
    /// mission in the observability view. `None` for a one-off dispatch.
    phase_id: Option<String>,
    /// (#1483) The mission-graph step id this dispatch runs as, stamped into
    /// every live per-event flow record's payload (`dispatch.turn`,
    /// `dispatch.tool`, `telemetry.tokens`, …) so the viewer attributes the
    /// live turn/tool/token climb to the seat card. `None` for a non-graph
    /// dispatch — those records attribute via `session_id` alone.
    step_id: Option<String>,
    last_heartbeat_at: Option<Instant>,
    /// (#2889 review, M2) Set by the opening heartbeat and by an emitted
    /// writing tick; the next real `model.partial` then emits (and resets
    /// the inactivity deadline) regardless of the 2 s coalescing window.
    chunk_owed: bool,
    /// (#3210) The latest prefill progress the engine reported on the open
    /// stream, with its turn: every heartbeat of that turn carries it, so a
    /// report the 2 s window held back still reaches the record. Cleared
    /// when a stream opens.
    prompt_progress: Option<(u64, darkmux_trajectory::PromptProgressSample)>,
    /// (#3210) Which of this execution's generation beats also ride the hub.
    hub_relay: darkmux_flow::HubRelayGate,
    /// (#3210) The turn whose reply has started streaming chunks, since its
    /// stream opened: a prefill report after that writes no beat of its own.
    reply_started: Option<u64>,
    summary: TrajectorySummary,
    /// (#2947 review M-A) Turn seqs the `warn` policy already warned on.
    /// Under `conclude` the first degenerate finding in a turn acts and the
    /// turn ends; under `warn` the turn keeps streaming, so every later
    /// gate observation and every continuation's `would_conclude`
    /// checkpoint in the SAME turn is the same finding again. One warning
    /// per turn is what "warn where `conclude` would have acted" means.
    warned_turns: std::collections::HashSet<u64>,
    /// (#2947 review C-a) Where a `warn`-policy warning line goes. The
    /// production default prints it on stderr (`style::warn`); a test
    /// captures it.
    warning_sink: Arc<dyn Fn(&str) + Send + Sync>,
    /// (#457) Shared with the watchdog thread. Tailer writes a new
    /// deadline (`now + inactivity_secs`) when a `compaction` event
    /// fires; watchdog reads each tick to decide whether to kill the
    /// container. `None` in test fixtures that don't exercise the
    /// reset path.
    inactivity_deadline: Option<Arc<Mutex<Instant>>>,
    inactivity_secs: u64,
    /// (#threshold) Effective compaction threshold — the prompt-token level the
    /// runtime triggers compaction at — forwarded on every context telemetry
    /// record so the viewer can draw the trigger line. `None` in tests / when
    /// no window is configured.
    /// (#2794) The UTILITY model that performs compaction — the registry's
    /// `internal.utility` binding — as distinct from `model` above, which is
    /// the SPECIALIST this dispatch is for. `None` when no compactor is bound.
    compactor_model: Option<String>,
    /// (#2915 review) Compaction attempts seen in this execution (the job
    /// id's counter), and the one in flight: its job id, start ms and the
    /// execution it is (each attempt is a utility role's own role execution,
    /// contract 8, never the specialist's).
    compaction_attempts: u64,
    open_compaction: Option<(String, u64, ExecutionId)>,
    compaction_threshold: Option<u32>,
    /// (#2902 step 1a) The endpoint this dispatch's model calls went to, as
    /// a fact: the hosted label for an endpoint-staffed brain, else the
    /// resolved LMStudio base. Stamped on every per-turn usage record.
    /// `None` only in test fixtures that never set it.
    endpoint: Option<String>,
    /// (#2902 step 5) The `endpoints` id of a hosted brain's endpoint,
    /// stamped as `endpoint_id` on each per-turn usage record (what the
    /// endpoint's window budget sums). `None` for a local brain.
    endpoint_id: Option<String>,
    /// (#3035) This dispatch's token cap (`limits.tokens_per_dispatch` on its
    /// brain's endpoint): each model call settles into it, and the first
    /// crossing warns once. `None` when the endpoint sets no counting cap.
    dispatch_cap: Option<Mutex<crate::dispatch_budget::DispatchBudget>>,
    /// (#2902 step 1b) The endpoint the runtime's COMPACTOR client called:
    /// always the resolved LMStudio base (host-side form), because the
    /// runtime never routes the compactor through a hosted brain's URL or
    /// auth (`runtime/src/main.rs`, #1187). Stamped on every
    /// `call_kind: "compaction"` usage record. `None` only in test fixtures.
    /// (#3207) The utility endpoint's route label instead, when the binding
    /// is on an unmanaged endpoint the runtime's compactor client dials.
    compactor_endpoint: Option<String>,
    /// (#3207) That unmanaged endpoint's `endpoints` id, stamped on each
    /// compaction usage record so the endpoint's window counts it. `None`
    /// for an LM Studio compactor (as before) and an inline endpoint.
    compactor_endpoint_id: Option<String>,
    /// (#1959 flow-record vocabulary retirement) `DispatchOpts::record_context`
    /// forwarded from the call site — provenance the runtime cannot know
    /// (e.g. the crawl launcher's `workspace`/`source`/`sha`/`rule`/`unit`),
    /// merged under `payload.context` on every record this dispatch's
    /// tailer emits. `None` for every caller that doesn't set
    /// `DispatchOpts::record_context` — a complete no-op.
    record_context: Option<darkmux_flow::payload::RecordContext>,
    /// (#2928) The live channel for this execution: the sampler and the
    /// sender to the local daemon. `None` when the channel is off
    /// (`runtime.live_sample_ms: 0`) and in every test that does not opt in.
    /// Nothing it does writes a flow record.
    live: Option<LiveChannel>,
}

/// (#2928) One execution's live channel. See `darkmux_flow::live` for the
/// transport and `crate::live_gate` for which events become samples.
struct LiveChannel {
    sender: darkmux_flow::live::LiveSender,
    gate: crate::live_gate::LiveGate,
    cadence_ms: u64,
    /// Every nanosecond the channel spent on this execution. Summed before
    /// any rounding, so the stamped `sampler_us` can never read below the
    /// sender's `forward_us`, which is rounded once from its own sum.
    spent_ns: u64,
}

/// (#2928) The live channel's own cost for one execution, stamped on its
/// `dispatch complete` record as `payload.live` so the observer's cost is a
/// number in the artifact rather than an assumption. `sampler_ms` is ALL the
/// time the channel spent on this execution (building each chunk's sample,
/// the sampler's decision, and the sends); `forward_ms` is the sends' share.
/// Both are summed in nanoseconds, held in microseconds and written as
/// fractional milliseconds, like every other duration on the wire.
/// Drops are split by cause: `dropped_no_receiver` (no daemon, or a stale
/// socket nobody reads) and `dropped_full` (a daemon too slow to drain).
#[derive(Debug, Default, Clone, PartialEq)]
struct LiveSummary {
    /// (#2928 re-review, C-5) Whether this execution fed the channel at
    /// all. `false` (the lab, or `runtime.live_sample_ms: 0`) reads cadence
    /// 0 and zeros throughout.
    enabled: bool,
    cadence_ms: u64,
    samples_sent: u64,
    dropped_no_receiver: u64,
    dropped_full: u64,
    sampler_us: u64,
    forward_us: u64,
    bytes: u64,
}

impl LiveSummary {
    fn to_payload(&self) -> darkmux_flow::payload::LiveSummary {
        darkmux_flow::payload::LiveSummary {
            enabled: self.enabled,
            cadence_ms: self.cadence_ms,
            samples_sent: self.samples_sent,
            dropped_no_receiver: self.dropped_no_receiver,
            dropped_full: self.dropped_full,
            sampler_ms: self.sampler_us as f64 / 1_000.0,
            forward_ms: self.forward_us as f64 / 1_000.0,
            bytes: self.bytes,
        }
    }
}

/// (#2779) The `dispatch.rest` payload the `runtime.rest` tailer arm emits —
/// the record reporting the rest a run ACTUALLY took, carrying the pace
/// file's own `reason` and thermal `state` forward onto the flow stream.
///
/// Pulled out of the arm as a free function for the reason
/// [`crate::host_source::stamp_with`] exists at all: the arm builds its
/// payload inside a tailer thread against a process-wide `OnceLock`
/// provenance, which in any test process resolves `Real` — so the branch
/// that matters (a scripted run stamping `simulated_host_source`) would be
/// reachable from no test. With `provenance` an argument it is a plain
/// table-driven unit test.
///
/// This is the most pacing-ish record in the system, which is why leaving it
/// unstamped falsified even the narrow reading of the contract ("every
/// pacing flow record"): a scripted `thermal` rest here is indistinguishable
/// on the wire from a real one.
fn runtime_rest_payload(
    r: &darkmux_trajectory::Rest,
    rest_ms: u64,
    rests: u32,
    provenance: &crate::host_source::Provenance,
) -> darkmux_flow::Payload {
    // (2026-08-30 fleet-observability finding) The pace file's own `state`
    // (an OS thermal-state name when the governor wrote the pause), only
    // when the rest carries one (a plain turn-delay rest never does), rather
    // than a `null` a reader has to learn means "not applicable."
    let mut payload = darkmux_flow::Payload::DispatchRest(DispatchRestPayload {
        ms: Some(r.ms),
        turn: Some(r.seq),
        rest_ms: Some(rest_ms),
        rests: Some(u64::from(rests)),
        reason: Some(String::from(r.reason.clone())),
        state: r.state.clone(),
        ..Default::default()
    });
    crate::host_source::stamp_with(provenance, &mut payload);
    payload
}

impl TailerState {
    fn new(
        trajectory_path: PathBuf,
        session: SessionId,
        execution: ExecutionId,
        role_id: String,
        model: String,
        inactivity_deadline: Arc<Mutex<Instant>>,
        inactivity_secs: u64,
    ) -> Self {
        Self {
            compactor_model: None,
            compaction_attempts: 0,
            open_compaction: None,
            trajectory_path,
            trajectory_refusal_warned: false,
            max_poll_bytes: TAILER_MAX_POLL_BYTES,
            max_pending_bytes: TAILER_MAX_PENDING_BYTES,
            discarding_line: false,
            pending_overflow_warned: false,
            offset: 0,
            pending: Vec::new(),
            generation_reported: std::collections::HashSet::new(),
            session,
            execution,
            role_id,
            model,
            profile: None,
            finding_sites: None,
            phase_id: None,
            step_id: None,
            last_heartbeat_at: None,
            chunk_owed: false,
            prompt_progress: None,
            hub_relay: darkmux_flow::HubRelayGate::default(),
            reply_started: None,
            summary: TrajectorySummary::default(),
            warned_turns: std::collections::HashSet::new(),
            warning_sink: Arc::new(stderr_warning_sink),
            inactivity_deadline: Some(inactivity_deadline),
            inactivity_secs,
            compaction_threshold: None,
            endpoint: None,
            endpoint_id: None,
            dispatch_cap: None,
            compactor_endpoint: None,
            compactor_endpoint_id: None,
            record_context: None,
            live: None,
        }
    }

    /// (#2902 step 1a) The endpoint fact every per-turn usage record carries.
    /// Builder-style like its neighbors; only production `run_tailer` opts in.
    /// (#1959 flow-record vocabulary retirement, next fn) Forward
    /// `DispatchOpts::record_context` so every record this tailer emits
    /// can carry provenance the runtime itself has no concept of.
    /// Builder-style, same pattern as `with_step`/`with_compaction_threshold`;
    /// only production `run_tailer` opts in.
    fn with_endpoint(mut self, endpoint: Option<String>) -> Self {
        self.endpoint = endpoint;
        self
    }

    /// (#2265) The resolved profile name; see the field.
    fn with_profile(mut self, profile: Option<String>) -> Self {
        self.profile = profile;
        self
    }

    /// (#2265, 5.0) The planned spans; see the field.
    fn with_finding_sites(mut self, sites: Option<serde_json::Value>) -> Self {
        self.finding_sites = sites;
        self
    }

    /// (#2902 step 5) The hosted brain's `endpoints` id; see the field.
    fn with_endpoint_id(mut self, endpoint_id: Option<String>) -> Self {
        self.endpoint_id = endpoint_id;
        self
    }

    /// (#3035) The dispatch's token cap bucket; see the field.
    fn with_dispatch_cap(mut self, cap: Option<Mutex<crate::dispatch_budget::DispatchBudget>>) -> Self {
        self.dispatch_cap = cap;
        self
    }

    /// (#2902 step 1b) The compactor's endpoint fact; see the field.
    fn with_compactor_endpoint(mut self, endpoint: Option<String>) -> Self {
        self.compactor_endpoint = endpoint;
        self
    }

    /// (#3207) The compactor's unmanaged `endpoints` id; see the field.
    fn with_compactor_endpoint_id(mut self, endpoint_id: Option<String>) -> Self {
        self.compactor_endpoint_id = endpoint_id;
        self
    }

    fn with_record_context(mut self, record_context: Option<darkmux_flow::payload::RecordContext>) -> Self {
        self.record_context = record_context;
        self
    }

    /// (#2928) Open this execution's live channel: `sender` to the local
    /// daemon, sampled at `cadence_ms`. `None` leaves it off.
    fn with_live(mut self, sender: Option<darkmux_flow::live::LiveSender>, cadence_ms: u64) -> Self {
        self.summary.live.enabled = sender.is_some();
        self.summary.live.cadence_ms = if sender.is_some() { cadence_ms } else { 0 };
        self.live = sender.map(|sender| LiveChannel {
            sender,
            gate: crate::live_gate::LiveGate::new(cadence_ms),
            cadence_ms,
            spent_ns: 0,
        });
        self
    }

    /// (#2928) Offer one heartbeat-shaped payload to the live sampler and
    /// send whatever it releases. Never a flow record. `build` makes the
    /// payload, so a dispatch with no channel pays nothing, and building it
    /// is counted in `sampler_us` with everything else the channel does here.
    fn live_model(&mut self, ts: u64, build: impl FnOnce() -> serde_json::Value) {
        if self.live.is_none() {
            return;
        }
        let t0 = Instant::now();
        let released = self.live.as_mut().map(|l| l.gate.offer(ts, build())).unwrap_or_default();
        for p in released {
            let sample = self.model_sample(p);
            if let Some(live) = self.live.as_mut() {
                live.sender.send(&sample);
            }
        }
        self.add_sampler_time(t0);
    }

    fn add_sampler_time(&mut self, t0: Instant) {
        let ns = t0.elapsed().as_nanos() as u64;
        if let Some(live) = self.live.as_mut() {
            live.spent_ns = live.spent_ns.saturating_add(ns);
            self.summary.live.sampler_us = live.spent_ns / 1_000;
        }
    }

    /// (#2928) After a poll, on the host's clock `now_ms`: send the sampler's
    /// held sample once its window has closed (a burst's last state is never
    /// stranded), else, through a silence, refresh the current silent state
    /// (see `LiveGate::refresh_due`).
    fn live_flush(&mut self, now_ms: u64) {
        if self.live.is_none() {
            return;
        }
        let t0 = Instant::now();
        let due = self.live.as_mut().and_then(|l| l.gate.flush_due(now_ms).or_else(|| l.gate.refresh_due(now_ms)));
        if let Some(p) = due {
            let sample = self.model_sample(p);
            if let Some(live) = self.live.as_mut() {
                live.sender.send(&sample);
            }
        }
        self.add_sampler_time(t0);
    }

    /// (#2928 re-review, MF-A) The last flush, after the container exited:
    /// the held sample only, never a refresh (a stream that is over has no
    /// silence to keep fresh).
    fn live_flush_final(&mut self) {
        if self.live.is_none() {
            return;
        }
        let t0 = Instant::now();
        if let Some(p) = self.live.as_mut().and_then(|l| l.gate.flush_due(u64::MAX)) {
            let sample = self.model_sample(p);
            if let Some(live) = self.live.as_mut() {
                live.sender.send(&sample);
            }
        }
        self.add_sampler_time(t0);
    }

    /// (#2928 re-review, C-6) `at_ms` is the HOST's clock at send time: the
    /// daemon's skew check and every ordering use one clock, even if the
    /// container's drifts. The runtime's own time stays in the payload's
    /// `sampled_at_ms`, which is what rates are measured on.
    fn model_sample(&self, payload: serde_json::Value) -> darkmux_flow::live::LiveSample {
        let cadence = self.live.as_ref().map(|l| l.cadence_ms).unwrap_or(0);
        let mut s = darkmux_flow::live::LiveSample::new(darkmux_flow::live::LiveKind::Model, crate::usage::unix_ms_now(), cadence);
        s.session_id = Some(self.session.wire());
        s.role = Some(self.role_id.clone());
        s.model = Some(self.model.clone());
        if let serde_json::Value::Object(map) = payload {
            s.fields = map;
        }
        s
    }

    /// (#2928) A utility job's start or end on the live channel, sent at
    /// once (never gated: a job's two edges are the whole signal).
    /// `at_ms` is the host's send time (C-6); the job's own times ride in
    /// `started_at_ms` / `ended_at_ms`.
    fn live_utility(&mut self, fields: serde_json::Value, model: Option<&str>) {
        let t0 = Instant::now();
        let Some(live) = self.live.as_mut() else { return };
        let mut s = darkmux_flow::live::LiveSample::new(darkmux_flow::live::LiveKind::Utility, crate::usage::unix_ms_now(), live.cadence_ms);
        s.session_id = Some(self.session.wire());
        s.role = Some(COMPACTOR_ROLE.to_string());
        s.model = model.filter(|m| !m.is_empty()).map(str::to_string);
        if let serde_json::Value::Object(map) = fields {
            s.fields = map;
        }
        live.sender.send(&s);
        self.add_sampler_time(t0);
    }

    /// (#2928) Fold the sender's own counters into the summary. Called once,
    /// after the final poll.
    fn finish_live(&mut self) {
        if let Some(live) = self.live.as_ref() {
            let st = live.sender.stats();
            self.summary.live.samples_sent = st.sent;
            self.summary.live.dropped_no_receiver = st.dropped_no_receiver;
            self.summary.live.dropped_full = st.dropped_full;
            self.summary.live.forward_us = st.send_ns / 1_000;
            self.summary.live.bytes = st.bytes;
        }
    }

    /// (#714) Stamp the phase → mission this dispatch belongs to so the
    /// per-event flow records group under the mission. Builder-style so the
    /// `new`/`new_for_test` call sites (incl. unit tests) stay unchanged;
    /// only the production `run_tailer` opts in.
    fn with_phase(mut self, phase_id: Option<String>) -> Self {
        self.phase_id = phase_id;
        self
    }

    /// (#1483) Stamp the mission-graph step id this dispatch runs as, so every
    /// live per-event flow record carries `payload.step_id` and the viewer can
    /// attribute the turn/tool/token climb to the seat card. Builder-style;
    /// only production `run_tailer` opts in (new/test callers keep `None`).
    fn with_step(mut self, step_id: Option<String>) -> Self {
        self.step_id = step_id;
        self
    }

    /// (#threshold) Forward the effective compaction threshold so context
    /// telemetry carries it and the viewer can draw the trigger line.
    /// Builder-style; only production `run_tailer` opts in (new/test callers
    /// keep the `None` default).
    fn with_compaction_threshold(mut self, threshold: Option<u32>) -> Self {
        self.compaction_threshold = threshold;
        self
    }


    /// (#2794) Forward the compactor's own model id so compaction records can
    /// name whose work they describe. Builder-style; a caller that does not
    /// opt in keeps `None` and the records read exactly as before.
    fn with_compactor_model(mut self, compactor_model: Option<String>) -> Self {
        self.compactor_model = compactor_model;
        self
    }

    /// Test-only constructor — no inactivity-deadline plumbing. Used by
    /// the unit tests that exercise event-handling shape without
    /// spawning a watchdog thread.
    #[cfg(test)]
    fn new_for_test(
        trajectory_path: PathBuf,
        session: SessionId,
        role_id: String,
        model: String,
    ) -> Self {
        Self {
            compactor_model: None,
            compaction_attempts: 0,
            open_compaction: None,
            trajectory_path,
            trajectory_refusal_warned: false,
            max_poll_bytes: TAILER_MAX_POLL_BYTES,
            max_pending_bytes: TAILER_MAX_PENDING_BYTES,
            discarding_line: false,
            pending_overflow_warned: false,
            offset: 0,
            pending: Vec::new(),
            generation_reported: std::collections::HashSet::new(),
            session,
            execution: ExecutionId::mint(),
            role_id,
            model,
            profile: None,
            finding_sites: None,
            phase_id: None,
            step_id: None,
            last_heartbeat_at: None,
            chunk_owed: false,
            prompt_progress: None,
            hub_relay: darkmux_flow::HubRelayGate::default(),
            reply_started: None,
            summary: TrajectorySummary::default(),
            warned_turns: std::collections::HashSet::new(),
            warning_sink: Arc::new(stderr_warning_sink),
            inactivity_deadline: None,
            inactivity_secs: 600,
            compaction_threshold: None,
            endpoint: None,
            endpoint_id: None,
            dispatch_cap: None,
            compactor_endpoint: None,
            compactor_endpoint_id: None,
            record_context: None,
            live: None,
        }
    }

    /// One poll round: open the trajectory file, read new bytes since
    /// the previous offset, drain complete lines, dispatch each event.
    /// Silent on errors — file may not exist yet (container hasn't
    /// written) and any IO hiccup is best-effort. The one exception is a
    /// REFUSED open (#2869): the out-dir is model-writable, so the file is
    /// opened with no-follow at `.darkmux-runtime/trajectory.jsonl` and
    /// must be a regular file; a symlink or FIFO planted there is never
    /// read, and the tailer says so once through its warning sink.
    fn poll_and_emit(&mut self) -> u64 {
        use crate::contained_file::{open_path_tail, ContainedFileError};
        use std::io::{Read, Seek, SeekFrom};

        let mut file = match open_path_tail(&self.trajectory_path, 2) {
            Ok(f) => f,
            Err(ContainedFileError::Refused(why)) => {
                if !self.trajectory_refusal_warned {
                    self.trajectory_refusal_warned = true;
                    (self.warning_sink)(&format!(
                        "darkmux: live trajectory {} not read: {why}; this dispatch's \
                         live records and turn counts will be missing",
                        self.trajectory_path.display()
                    ));
                }
                return 0;
            }
            Err(_) => return 0,
        };
        let size = match file.metadata() {
            Ok(m) => m.len(),
            Err(_) => return 0,
        };
        // File truncated below our offset (shouldn't happen in practice
        // since the runtime writes append-only, but defensive): reset.
        if size < self.offset {
            self.offset = 0;
            self.pending.clear();
            // (#2869) A rewritten file starts clean: the oversize line
            // being skipped belonged to the old contents.
            self.discarding_line = false;
        }
        if size <= self.offset {
            return 0;
        }

        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return 0;
        }
        // (#2869) Bounded: never size a buffer from `fstat` (the model can
        // make the file claim any size, e.g. a sparse petabyte, and a
        // `with_capacity` of that aborts the host process). Read at most
        // `max_poll_bytes` and advance by what was ACTUALLY read; the rest
        // streams on later polls.
        let budget = (size - self.offset).min(self.max_poll_bytes);
        let mut buf = Vec::new();
        if (&mut file).take(budget).read_to_end(&mut buf).is_err() {
            return 0;
        }
        let read = buf.len() as u64;
        self.offset += read;

        // (#2869) A line being discarded (it outgrew the cap) is skipped up
        // to and including its newline.
        let mut bytes: &[u8] = &buf;
        if self.discarding_line {
            match bytes.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    self.discarding_line = false;
                    bytes = &bytes[i + 1..];
                }
                None => return read,
            }
        }

        // Append raw bytes; decode happens per-line (after the
        // trailing newline arrives) so multi-byte UTF-8 chars that
        // straddle a poll boundary don't corrupt to U+FFFD (#329).
        self.pending.extend_from_slice(bytes);
        for line in drain_complete_lines_from_bytes(&mut self.pending) {
            self.handle_event(&line);
        }
        // (#2869) What remains is one unterminated line. Past the cap it is
        // dropped, not buffered without bound, and so is the rest of it.
        if self.pending.len() > self.max_pending_bytes {
            let dropped = self.pending.len();
            self.pending = Vec::new();
            self.discarding_line = true;
            if !self.pending_overflow_warned {
                self.pending_overflow_warned = true;
                (self.warning_sink)(&format!(
                    "darkmux: live trajectory {} has a line that exceeds the {}-byte cap \
                     ({dropped} bytes so far with no newline); dropping it and any \
                     further oversize lines",
                    self.trajectory_path.display(),
                    self.max_pending_bytes
                ));
            }
        }
        read
    }

    /// (#2869) Poll until a poll reads nothing, at most
    /// [`TAILER_MAX_DRAIN_POLLS`] times (1 GiB at the default poll size), so
    /// a stopped dispatch's whole backlog is read but a file still growing
    /// under a runaway writer cannot hold the tailer forever.
    fn drain_to_end(&mut self) {
        for _ in 0..TAILER_MAX_DRAIN_POLLS {
            if self.poll_and_emit() == 0 {
                break;
            }
        }
    }

    /// One trajectory line: parsed once into the shared event type, folded
    /// into this execution's counts (`darkmux_trajectory::TrajectoryFold`, the
    /// one reading every surface quotes), then turned into whatever flow
    /// records and deadline resets it calls for. A line that does not parse
    /// (a partial write) is dropped here and by every other reader alike.
    fn handle_event(&mut self, line: &str) {
        use darkmux_trajectory::TrajectoryEvent as E;
        let Some(event) = darkmux_trajectory::parse_line(line) else { return };
        self.summary.fold.apply(&event);
        match &event {
            E::ModelCompleted(m) => self.on_model_completed(m),
            E::ToolCompleted(t) => self.on_tool_completed(t),
            E::CompactionStart(c) => self.on_compaction_start(c),
            E::CompactionCall(c) => self.on_compaction_call(c),
            E::Compaction(c) => self.on_compaction(c),
            E::Checkpoint(c) => self.on_checkpoint(c),
            E::Reasoning(r) => self.on_reasoning(r),
            E::FeedbackInjected(f) => self.on_feedback_injected(f),
            E::StreamingStart(_) | E::StreamingEnd(_) | E::Partial(_) | E::ToolCallWriting(_) | E::PromptProgress(_) => {
                self.on_stream_event(&event)
            }
            E::GateObservation(g) => {
                self.on_detector(&event);
                if let Some(w) = gate_degeneracy_warning(g) {
                    self.surface_degeneracy_warning(w);
                }
            }
            E::CycleSuspected(_)
            | E::ReasoningLoopSuspected(_)
            | E::RepeatedToolFailure(_)
            | E::IntraTurnStallRecovered(_)
            | E::EmptyToolCallsRecovered(_)
            | E::PerTurnCapSalvaged(_)
            | E::MalformedToolNames(_)
            | E::ToolCallDiscarded(_)
            | E::EscalationTriggered(_)
            | E::CompactionSkipped(_)
            | E::GateAbort(_) => self.on_detector(&event),
            E::Context(c) => {
                // (#557 slice 3) Per-turn context-window occupancy: the exact
                // prompt-token count and the configured n_ctx, as the
                // sawtooth the viewer draws.
                self.emit_telemetry(darkmux_flow::FlowSource::Context, darkmux_flow::Payload::TelemetryContext(TelemetryContextPayload {
                    used: c.used,
                    max: c.max,
                    threshold: self.compaction_threshold.map(u64::from),
                    step_id: None,
                    context: None,
                }));
            }
            E::Rest(r) => self.on_rest(r),
            E::Header(h) => warn_on_newer_trajectory(&h.schema_version),
            // The runtime's own bookends (the host emits the canonical
            // dispatch bookends) and the events with no flow consumer are
            // counted by the fold above and forwarded nowhere.
            E::DispatchStart(_)
            | E::DispatchComplete(_)
            | E::ToolCallPromoted(_)
            | E::PromotionSuppressed(_)
            | E::CompactionUnproductive(_)
            | E::StaleContextTokens(_)
            | E::PreSendBound(_)
            | E::ReasoningBoundNotApplied(_)
            // (#3839) Not yet surfaced: the escalation it can end in flows.
            | E::EndpointToolCallRefused(_)
            | E::Unknown => {}
        }
    }

    /// A model call returned: its usage record, and the turn's record when
    /// the call ended the turn.
    fn on_model_completed(&mut self, m: &darkmux_trajectory::ModelCompleted) {
        // (#1221) ONE `dispatch.turn` per LOGICAL turn, emitted when that turn
        // ENDS. A `length` finish mid-checkpointing is a continuation, not a
        // turn boundary: one long reasoning turn once wrote a turn record per
        // API call (66 for a run whose `turns` was 1). Continuations emit
        // `dispatch.checkpoint` instead.
        // (#2967) A salvaged turn (#479) also ends: it keeps the raw `length`
        // but dispatches its well-formed calls, and the next call opens a new
        // `seq`. A continuation's calls are all marked `runs: false`.
        if m.ends_turn() || running_tool_calls(m).is_some_and(|calls| !calls.is_empty()) {
            let payload = DispatchTurnPayload {
                turn_seq: m.seq,
                finish_reason: cap_str(&m.finish_reason, MAX_TRAJ_FIELD_BYTES),
                tool_calls_count: m.tool_calls.as_ref().map_or(0, Vec::len) as u64,
                usage: m.usage.as_ref().map(turn_usage),
                // (#1483) The AUTHORITATIVE running turn count (monotonic,
                // 1-based), so a viewer opened MID-dispatch reads the true
                // count rather than counting from the tail it saw.
                turns_so_far: Some(self.summary.fold.turns() as u64),
                // (#2863) The turn's model time (request sent to stream end),
                // absent (not zero) when no stream was recorded, and reported
                // once: a seq seen ending again never re-reports it.
                generation_ms: self
                    .summary
                    .fold
                    .generation_ms(m.seq)
                    .filter(|_| self.generation_reported.insert(m.seq)),
                // (#2963, FLOW 1.64.0) Each running call's file and tool name, in
                // order, so the viewer names the call running now.
                tool_paths: turn_tool_paths(m),
                tool_names: turn_tool_names(m),
                step_id: None,
                context: None,
            };
            self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchTurn(payload));
        }
        // (#795, #2902 step 1a) ONE usage record per CALL, usage or not: a
        // call whose event carried no usage is marked `token_source:
        // "absent"` and adds zero to every sum. The live odometer climbs
        // DURING the dispatch because each call's record is its own.
        let tokens_payload = turn_tokens_payload(
            m,
            &self.role_id,
            &self.model,
            self.endpoint.as_deref().unwrap_or_default(),
            self.endpoint_id.as_deref(),
        );
        self.settle_dispatch_cap(m);
        self.emit_telemetry(darkmux_flow::FlowSource::Tokens, darkmux_flow::Payload::TelemetryTokens(tokens_payload));
    }

    /// (#3035) Settle one model call's spend into this dispatch's token cap,
    /// warning once when the dispatch's total reaches it. A call that
    /// reported no usage is charged the conservative stand-in
    /// ([`crate::budget::conservative_spend`]: the granted per-call cap), so a
    /// silent endpoint cannot run past the cap unseen.
    ///
    /// COMPACTOR calls are deliberately NOT settled here ([`Self::on_compaction_call`]):
    /// the cap is `limits.tokens_per_dispatch` of the BRAIN's endpoint, and a
    /// compactor call goes to the machine's LMStudio, never through that
    /// endpoint. It is a sub-execution of its own role and model (contract 8),
    /// so its spend rides its own usage record and is never blended into the
    /// specialist's cap.
    fn settle_dispatch_cap(&self, m: &darkmux_trajectory::ModelCompleted) {
        let Some(bucket) = &self.dispatch_cap else { return };
        // The prompt the container sent is not visible here; the granted
        // per-call cap is what bounds a turn that reports no usage.
        let granted = darkmux_types::config_access::max_tokens_per_call().unwrap_or(RUNTIME_MAX_TOKENS_PER_CALL);
        let spent = crate::budget::conservative_spend(
            darkmux_trajectory::UsageCounts::of(m.usage.as_ref()).total_tokens(),
            granted,
            "",
        );
        let caller = crate::budget::BudgetCaller {
            session: &self.session,
            execution: &self.execution,
            role_id: Some(&self.role_id),
            model: Some(&self.model),
            phase_id: self.phase_id.as_deref(),
            profiles_file: None,
        };
        crate::budget::settle_dispatch_live(bucket, spent, &self.role_id, &caller);
    }

    /// A tool call ran: its record, the finding or mod it emitted, and
    /// (when it worked) proof of work for the watchdog.
    fn on_tool_completed(&mut self, t: &darkmux_trajectory::ToolCompleted) {
        // (#464, #469) Tool completion is proof of work: reset the
        // inactivity deadline, but ONLY for a call that worked. A model
        // fast-failing with varying calls would otherwise keep the deadline
        // alive indefinitely; the pathological patterns (cycles, failure
        // cascades) have their own detectors.
        if t.ok {
            self.reset_deadline(Duration::ZERO);
        }
        // (#2265 review) Bound ONCE, then share: the flow record and the
        // finding record must hold the SAME bytes, since `finding sync`
        // replays the (bounded) flow record.
        let bounded_emission = bound_emitted(t.emitted.as_ref());
        let payload = DispatchToolPayload {
            tool_seq: t.tool_seq,
            // (#1483) The AUTHORITATIVE running tool-call count (monotonic,
            // 1-based), same mid-dispatch robustness as `turns_so_far`.
            tool_calls_so_far: Some(self.summary.fold.tool_calls() as u64),
            tool_name: cap_str(&t.tool_name, MAX_TRAJ_FIELD_BYTES),
            // The arguments preview (search pattern / path / command), already
            // capped by the runtime, re-bound here for the flow record.
            args: Some(cap_str(&t.args, MAX_TRAJ_FIELD_BYTES)),
            args_chars: Some(t.args_chars),
            // (#2272) An accepted `create_finding`'s emission, whole (bounded
            // loudly), and its 1-based ordinal. `null` for every other call.
            // The crawl's product rides THIS, never the `args` preview.
            emitted: bounded_emission.clone(),
            emit_seq: t.emit_seq,
            result_chars: Some(t.result_chars),
            // (#2007) The result itself, bounded by eliding its middle; the
            // true length stays in `result_chars`.
            result: Some(cap_result_middle(&t.result, MAX_TOOL_RESULT_BYTES)),
            ok: Some(t.ok),
            // (#2008) The three-way outcome, forwarded as classified, so the
            // viewer can render "exit 1" rather than a bare cross.
            outcome: t.outcome.and_then(tool_outcome),
            exit_code: t.exit_code,
            failure_reason: t.failure_reason.as_deref().map(|r| cap_str(r, MAX_TRAJ_FIELD_BYTES)),
            step_id: None,
            context: None,
        };
        self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchTool(payload));
        // (#2265) The tailer is the LIVE producer of the finding and mod
        // records; `finding sync` replays the same stream for anything this
        // missed, through the same write-once materializers.
        let bounded_emission = bounded_emission.unwrap_or(serde_json::Value::Null);
        self.materialize_finding(t, &bounded_emission);
        self.materialize_mod(t, &bounded_emission);
    }

    /// (#2915) The runtime is about to call its compactor: one lean
    /// `utility.start` (job `compaction`), attributed to the compactor like
    /// the call's usage record (contract 8). Not proof of progress, so the
    /// deadline stays where it was.
    fn on_compaction_start(&mut self, c: &darkmux_trajectory::CompactionStart) {
        let model = model_id(c.requested_model.as_deref()).or_else(|| self.compactor_model.clone()).unwrap_or_default();
        // (#2915 review, MUST 1 / C4) One job id per compaction ATTEMPT (a
        // refused attempt can repeat its generation); the event's own ms `ts`
        // is the start time.
        self.compaction_attempts += 1;
        let job_id = format!("{}:compaction:{}", self.session, self.compaction_attempts);
        let execution = ExecutionId::mint();
        self.open_compaction = Some((job_id.clone(), c.ts, execution.clone()));
        let mut payload = crate::usage::utility_start_payload(
            crate::usage::UtilityJobKind::Compaction,
            &job_id,
            &model,
            Some(&self.session.wire()),
            self.inactivity_secs.saturating_mul(1_000),
            c.ts,
        );
        payload.generation = Some(c.generation);
        // (#2928) The same start on the live channel, at once: a compaction
        // shorter than the durable stream's delivery window is otherwise
        // never seen open.
        let mut live = serde_json::to_value(&payload).unwrap_or_default();
        live["event"] = serde_json::json!("start");
        self.live_utility(live, Some(&model));
        self.emit_telemetry_as(
            &execution,
            COMPACTOR_ROLE,
            Some(&model).filter(|m| !m.is_empty()).map(String::as_str),
            darkmux_flow::FlowSource::Utility,
            darkmux_flow::Payload::UtilityStart(payload),
        );
    }

    /// (#2902 step 1b) One COMPACTOR call, installed or refused: exactly one
    /// usage record, attributed to the compactor (record `handle` + `model`),
    /// never to the specialist (contract 8). Neither a turn nor a
    /// compaction, so the fold does not count it. It is not settled into the
    /// dispatch's token cap either: see [`Self::settle_dispatch_cap`].
    fn on_compaction_call(&mut self, c: &darkmux_trajectory::CompactionCall) {
        let mut payload = compaction_call_tokens_payload(
            c,
            self.compactor_model.as_deref(),
            self.compactor_endpoint.as_deref().unwrap_or_default(),
            self.compactor_endpoint_id.as_deref(),
            &self.role_id,
            &self.model,
        );
        // (#2915 review) The attempt this call served: its job id and ms
        // times.
        let mut execution = None;
        if let Some((job_id, started_at_ms, attempt)) = self.open_compaction.clone() {
            execution = Some(attempt);
            crate::usage::stamp_utility_end(&mut payload, &job_id, started_at_ms, c.ts);
            // (#2928) The job's end on the live channel, at once.
            let live = serde_json::json!({
                "event": "end",
                "job": crate::usage::UtilityJobKind::Compaction,
                "job_id": job_id,
                "ended_at_ms": c.ts,
                "duration_ms": c.ts.saturating_sub(started_at_ms),
            });
            let m = payload.requested_model.clone();
            self.live_utility(live, m.as_deref());
        }
        let model = payload.requested_model.clone();
        // A call with no `compaction.start` before it is still its own
        // execution.
        let execution = execution.unwrap_or_else(ExecutionId::mint);
        self.emit_telemetry_as(
            &execution,
            COMPACTOR_ROLE,
            model.as_deref(),
            darkmux_flow::FlowSource::Tokens,
            darkmux_flow::Payload::TelemetryTokens(payload),
        );
    }

    /// A compaction was installed: proof the dispatch is alive (#457), its
    /// record, and the occupancy drop it made.
    fn on_compaction(&mut self, c: &darkmux_trajectory::Compaction) {
        self.reset_deadline(Duration::ZERO);
        // (#2794) The record's `model` stays the SPECIALIST (the parent
        // execution's identity, which consumers key on); the payload names
        // the utility model that did the work, so cost attribution has the
        // number it was missing rather than a wrong one (contract 8).
        let payload = DispatchCompactionPayload {
            generation: c.generation,
            before_messages: c.before_messages,
            after_messages: c.after_messages,
            summary_chars: c.summary_chars,
            compactor_model: self.compactor_model.clone(),
            parent_model: Some(self.model.clone()),
            step_id: None,
            context: None,
        };
        self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchCompaction(payload));
        // (#557 slice 3) The drop in the context-occupancy sawtooth: the exact
        // prompt-token count that triggered it, and a chars/4 estimate of the
        // compacted buffer.
        self.emit_telemetry(darkmux_flow::FlowSource::Compaction, darkmux_flow::Payload::TelemetryCompaction(TelemetryCompactionPayload {
            from: c.tokens_before,
            to: c.tokens_after,
            compactor_model: self.compactor_model.clone(),
            step_id: None,
            context: None,
        }));
    }

    /// (#1221) The harness decided, mid-turn, whether the model keeps
    /// thinking. Without its own record one long thought reads as a dozen
    /// turns with nothing saying why. `verdict` is the decision and
    /// `tail_ratio` its evidence; `bound`, `policy` and `would_conclude` ride
    /// verbatim (#2165, #2887) so the surfaces can tell an enforced
    /// conclusion from a recorded finding.
    fn on_checkpoint(&mut self, c: &darkmux_trajectory::Checkpoint) {
        match checkpoint_payload(c) {
            Some(payload) => {
                self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchCheckpoint(payload))
            }
            // (#3035) A verdict a newer runtime named has no word in the flow
            // vocabulary, and reporting it as `continue` would be a claim
            // nobody observed: the record is left out, and said so.
            None => eprintln!(
                "darkmux dispatch: ⚠ a checkpoint carried a verdict this darkmux does not know (a newer \
                 runtime wrote it); no checkpoint record is written for it"
            ),
        }
        if let Some(w) = checkpoint_degeneracy_warning(c) {
            self.surface_degeneracy_warning(w);
        }
    }

    /// (#2928) The stream ended: the live sampler stops refreshing.
    fn on_stream_end(&mut self) {
        if let Some(live) = self.live.as_mut() {
            live.gate.end_stream();
        }
    }

    /// (#204, #231) The turn's reasoning text, capped, for the viewer's
    /// collapse/expand block.
    fn on_reasoning(&mut self, r: &darkmux_trajectory::Reasoning) {
        let payload = DispatchReasoningPayload {
            turn_seq: Some(r.seq),
            reasoning_chars: Some(r.reasoning_chars),
            reasoning_text: cap_str(&r.reasoning_text, MAX_REASONING_TEXT_BYTES),
            reasoning_format: r.reasoning_format.clone().unwrap_or_else(|| "inline-think-tags".to_string()),
            step_id: None,
            context: None,
        };
        self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchReasoning(payload));
    }

    /// (#454) The runtime delivered system messages to the model: the
    /// model-visible delivery, which fleet surfaces want to see.
    fn on_feedback_injected(&mut self, f: &darkmux_trajectory::FeedbackInjected) {
        let payload = DispatchFeedbackPayload {
            turn_seq: f.seq,
            message_count: f.message_count,
            signal_kinds: f.signal_kinds.clone(),
            step_id: None,
            context: None,
        };
        self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchFeedbackInjected(payload));
    }

    /// A model stream's own events: its opening and end, each chunk, a
    /// writing tick, and (#3210) a prefill progress report.
    fn on_stream_event(&mut self, event: &darkmux_trajectory::TrajectoryEvent) {
        use darkmux_trajectory::TrajectoryEvent as E;
        match event {
            E::StreamingStart(s) => self.on_stream_start(s),
            E::StreamingEnd(_) => self.on_stream_end(),
            E::Partial(p) => {
                self.reply_started = Some(p.seq);
                self.on_stream_tick(Chunk::of_partial(p));
            }
            E::ToolCallWriting(w) => self.on_stream_tick(Chunk::of_writing(w)),
            E::PromptProgress(p) => self.on_prompt_progress(p),
            _ => {}
        }
    }

    /// (#2889) A stream opens: the opening heartbeat, with the request's size
    /// and `generated_chars: 0`, before the request is sent. Always emitted,
    /// and never proof of work. It must not consume the chunk rate gate
    /// either (#2889 review, M2): the next real chunk is owed an emission.
    fn on_stream_start(&mut self, s: &darkmux_trajectory::StreamingStart) {
        self.chunk_owed = true;
        self.prompt_progress = None;
        self.reply_started = None;
        // (#3210) Every stream's first generation beat rides the hub.
        self.hub_relay.reset();
        self.summary.heartbeats += 1;
        let payload = opening_heartbeat_payload(s);
        // (#2928) The opener is a transition: it goes live at once.
        let live = serde_json::to_value(&payload).unwrap_or_default();
        self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchTurnHeartbeat(payload));
        self.live_model(s.ts, || live);
    }

    /// (#3210) The engine reported how far it has read the prompt. A report
    /// that ADVANCED past the turn's previous one is a heartbeat like a
    /// chunk's (proof of work, coalesced the same way): a wedged engine can
    /// repeat itself, but cannot read more of the prompt.
    ///
    /// A repeat of the same count reaches the live channel only. It writes no
    /// durable heartbeat at all, even when the 2 s window is open: it carries
    /// no fact the turn's previous beat does not, and a durable beat every 2 s
    /// from an engine stuck on one count would read as activity to every
    /// consumer that keys on the action (the lifecycle, the runs board). That
    /// is cleaner than emitting it as a non-proof tick: a tick exists to say
    /// "the model is writing a tool call", which is a state the viewer
    /// shows; a repeat says nothing new.
    fn on_prompt_progress(&mut self, p: &darkmux_trajectory::PromptProgress) {
        let before = self.prompt_progress.filter(|(seq, _)| *seq == p.seq).map_or(0, |(_, s)| s.processed);
        let chunk = Chunk::of_progress(p);
        if p.processed <= before {
            self.live_model(p.ts, || serde_json::to_value(heartbeat_payload(&chunk)).unwrap_or_default());
            return;
        }
        let sample = darkmux_trajectory::PromptProgressSample { processed: p.processed, total: p.total };
        self.prompt_progress = Some((p.seq, sample));
        // (#3210, PR #3293 re-review) A report after the reply's first chunk:
        // the prefill is over. Its count rides the turn's later beats; a beat
        // of its own would read as prefill progress (and ride the hub as a
        // prompt-phase beat) after the reply started.
        if self.reply_started == Some(p.seq) {
            self.live_model(p.ts, || serde_json::to_value(heartbeat_payload(&chunk)).unwrap_or_default());
            return;
        }
        self.on_stream_tick(chunk);
    }

    /// A streamed chunk (`model.partial`) or a writing tick
    /// (`model.tool_call.writing`, #2889): one coalesced heartbeat per
    /// `HEARTBEAT_MIN_INTERVAL`, so topology edges stay animated without
    /// flooding the stream. (#3210) Also a prefill progress report.
    fn on_stream_tick(&mut self, mut chunk: Chunk<'_>) {
        // (#3210) Every heartbeat of the turn carries its latest progress.
        if chunk.prompt.is_none() {
            chunk.prompt = self.prompt_progress.filter(|(seq, _)| *seq == chunk.seq).map(|(_, s)| s);
        }
        // (#2928) The live channel samples every chunk and tick on its own
        // cadence, independent of the durable gate below.
        self.live_model(chunk.ts, || serde_json::to_value(heartbeat_payload(&chunk)).unwrap_or_default());
        let now = Instant::now();
        let window_open = self
            .last_heartbeat_at
            .is_none_or(|prev| now.duration_since(prev) >= HEARTBEAT_MIN_INTERVAL);
        // (#2889 review, M2) A real chunk after an opener or a tick always
        // emits: those are not proof of work, so they must never be what
        // keeps the next proof of work from resetting the deadline.
        if !(window_open || (chunk.is_chunk && self.chunk_owed)) {
            return;
        }
        self.last_heartbeat_at = Some(now);
        // A chunk settles the debt; a tick creates it.
        self.chunk_owed = !chunk.is_chunk;
        self.summary.heartbeats += 1;
        // (#1222) A streamed chunk is proof of work: a wedged server
        // delivers none, so true hangs still die. A writing tick is not: a
        // wedged endpoint produces those too (#2889).
        if chunk.is_chunk {
            self.reset_deadline(Duration::ZERO);
        }
        // (#3210) One generation beat per 20 s also rides the fleet hub, so a
        // peer's card keeps a rate and never reads STALL while this generates.
        let mut beat = heartbeat_payload(&chunk);
        self.hub_relay.mark(&mut beat);
        self.emit(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchTurnHeartbeat(beat));
    }

    /// (#557 slice 2) A detector firing becomes one `category=telemetry,
    /// source=detector` record (`{kind, severity, detail}`), and the same
    /// payload goes to the envelope (#1955): one producer, so the viewer and
    /// the orchestrator cannot disagree about what fired. A clean stream-gate
    /// observation produces none.
    fn on_detector(&mut self, event: &darkmux_trajectory::TrajectoryEvent) {
        if let Some(payload) = detector_telemetry_payload(event) {
            self.summary.detections.push(payload.clone());
            self.emit_telemetry(darkmux_flow::FlowSource::Detector, darkmux_flow::Payload::TelemetryDetector(payload));
        }
    }

    /// (#2094) A rest is host-side proof of work: the runtime sleeps between
    /// turns by design, so the watchdog must not count it as a stall, and the
    /// live view must show it.
    fn on_rest(&mut self, r: &darkmux_trajectory::Rest) {
        // (#2877) The runtime records a rest as it STARTS, so the margin
        // covers the rest itself as well as the usual inactivity window.
        self.reset_deadline(Duration::from_millis(r.ms));
        let payload = runtime_rest_payload(
            r,
            self.summary.fold.rest_ms(),
            self.summary.fold.rest_count(),
            crate::host_source::provenance(),
        );
        self.emit(darkmux_flow::Level::Info, payload);
    }

    /// Push the shared inactivity deadline to `now + inactivity_secs +
    /// extra`. `None` in test fixtures that do not exercise the watchdog.
    fn reset_deadline(&self, extra: Duration) {
        if let Some(deadline) = &self.inactivity_deadline {
            *lock_deadline(deadline) = inactivity_deadline_after(self.inactivity_secs, extra);
        }
    }

    /// (#2947) The `warn` detection policy's surfaces, all three: a line on
    /// this process's stderr (the dispatch's CLI), a Warn-level
    /// `dispatch.degeneracy.warning` flow record the viewer shows, and the
    /// envelope's `degeneracy_warnings` count. Nothing is cut: the runtime
    /// never acts under `warn`.
    fn surface_degeneracy_warning(&mut self, w: DegeneracyWarning) {
        // (#2947 review M-A) Once per turn: the first finding is where
        // `conclude` would have acted; the rest of that turn repeats it.
        if let Some(turn) = w.turn_seq {
            if !self.warned_turns.insert(turn) {
                return;
            }
        }
        (self.warning_sink)(&w.line);
        self.summary.degeneracy_warnings = self.summary.degeneracy_warnings.saturating_add(1);
        self.emit(darkmux_flow::Level::Warn, darkmux_flow::Payload::DispatchDegeneracyWarning(w.payload));
    }

    fn emit(&self, level: darkmux_flow::Level, mut payload: darkmux_flow::Payload) {
        self.attribute(&mut payload);
        let _ = darkmux_flow::record(crate::dispatch::build_dispatch_record(
            level,
            &self.role_id,
            &self.session,
            &self.execution,
            Some(&self.model),
            self.phase_id.as_deref(),
            payload,
        ));
    }

    /// (#2265) Materialize the finding record for an accepted finding call.
    ///
    /// Three conditions, all required: the tool is a finding tool
    /// (`create_finding`, or the pre-2026-09-03 `report_finding` — the stream
    /// is append-only, so the old name stays readable forever), the call
    /// SUCCEEDED, and the runtime carried a non-null `emitted`. A runtime that
    /// predates the field sends no key at all; that call exists in the stream
    /// and cannot become a record, which `finding sync` reports honestly
    /// rather than inventing an empty one.
    ///
    /// **A failure here never fails the dispatch.** The record is a derived
    /// convenience over the flow stream (which already has the emission, and
    /// is the audit trail); a full disk or a permission error must not kill
    /// work in flight. It warns on stderr and returns.
    ///
    /// Cost: one `create_dir_all` + one small file write per ACCEPTED finding
    /// call, and a bare `exists()` on a replay. Nothing on any other tool call.
    fn materialize_finding(
        &self,
        t: &darkmux_trajectory::ToolCompleted,
        bounded_emission: &serde_json::Value,
    ) {
        // A REJECTED citation (a wrong line, an unresolvable path, a spent
        // budget) is a FAILED tool call, and the store is write-once — a bad
        // record written here would be permanent.
        if !t.ok {
            return;
        }
        let tool_name = t.tool_name.as_str();
        if !crate::findings::is_finding_tool(tool_name) {
            return;
        }
        if bounded_emission.is_null() {
            return;
        }
        // The SAME value the flow record carries, never the raw event field.
        let emitted = bounded_emission.clone();
        let Some(seq) = t.emit_seq else {
            return;
        };
        let mut record = crate::findings::build_record(
            self.execution.as_str(),
            seq,
            darkmux_flow::ts_utc_now(),
            tool_name,
            crate::findings::Proposer {
                handle: self.role_id.clone(),
                model: self.model.clone(),
                machine_id: darkmux_flow::resolve_machine_id(),
            },
            crate::findings::Scope {
                // The dispatch's own scope, from the SAME values every record
                // this tailer emits carries. Top-level on the flow record, and
                // deliberately not merged into `context` — that blob is the
                // launcher's, verbatim.
                mission_id: self.session.mission_id().map(str::to_string),
                phase_id: self.phase_id.clone(),
                step_id: self.step_id.clone(),
            },
            self.record_context.clone(),
            emitted,
        );
        if let Some(sites) = &self.finding_sites {
            crate::findings::stamp_site(&mut record, sites);
        }
        let root = crate::findings::findings_dir();
        if let Err(e) = crate::findings::materialize(&root, &record) {
            eprintln!(
                "[darkmux] warning: could not write finding {}: {e:#}",
                record.key
            );
        }
    }

    /// (#2265) Materialize the MOD record for an accepted `create_mod` call.
    ///
    /// Same three conditions as its finding sibling — the right tool, a call
    /// that SUCCEEDED, a non-null emission — and the same contract on failure:
    /// **a failure here never fails the dispatch**, because the record is a
    /// derived convenience over the flow stream, which already carries the
    /// emission and is the audit trail.
    ///
    /// **The kit is never discarded over a bad PART** (#2265 review). A
    /// malformed attachment or a `for` key that addresses no finding drops
    /// that part, records the reason in the mod's own `warnings`, and writes
    /// the record anyway. The first version returned early on either, so one
    /// bad sibling field threw away the entire product of a dispatch — and
    /// silently, since a warning on a successful unit's stderr is kept only as
    /// a byte count. A partial mod that says it is partial beats no mod.
    ///
    /// The one thing that genuinely cannot be written is an emission with no
    /// `kit` at all (`bound_emitted` truncated it, or the call came from a
    /// runtime older than the resolved-attachment wire shape): there is no
    /// change to record. The runtime bounds the emission itself so that case
    /// is unreachable from the current tool.
    fn materialize_mod(
        &self,
        t: &darkmux_trajectory::ToolCompleted,
        bounded_emission: &serde_json::Value,
    ) {
        if !t.ok || t.tool_name != crate::mods::MOD_TOOL_NAME {
            return;
        }
        if bounded_emission.is_null() {
            return;
        }
        let mut warnings: Vec<String> = Vec::new();
        let Some(kit) = bounded_emission.get("kit").and_then(|v| v.as_str()) else {
            eprintln!(
                "[darkmux] warning: a create_mod emission carried no `kit` string \
                 (truncated over the emission cap?); no mod record was written"
            );
            return;
        };
        // A `for` key that can address no finding would be a link nothing
        // could follow. The runtime refuses one at the tool boundary, where
        // the model reads the refusal; anything that still arrives here is
        // dropped from the list rather than taking the mod down with it.
        let mut for_keys: Vec<String> = Vec::new();
        for named in bounded_emission
            .get("for")
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[])
        {
            let Some(key) = named.as_str() else {
                warnings.push(format!("dropped a `for` entry that was not a string: {named}"));
                continue;
            };
            match crate::mods::canonical_finding_key(key) {
                Some(k) => for_keys.push(k),
                None => warnings.push(format!(
                    "dropped `for` key {key:?}: not `<execution>/<seq>`, so it can address \
                     no finding"
                )),
            }
        }
        // Each attachment rode out of the container as base64 — no host path
        // reaches the container's workspace copy, so the bytes ARE the file.
        let mut attachments: Vec<crate::mods::InlineAttachment> = Vec::new();
        for a in bounded_emission
            .get("attach")
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[])
        {
            let (Some(path), Some(b64)) = (
                a.get("path").and_then(|v| v.as_str()),
                a.get("bytes").and_then(|v| v.as_str()),
            ) else {
                warnings.push(format!(
                    "dropped an attachment with no path/bytes pair: {a}"
                ));
                continue;
            };
            let name = std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if !crate::mods::is_safe_basename(&name) {
                warnings.push(format!("dropped attachment {path:?}: unusable file name"));
                continue;
            }
            if attachments.iter().any(|x: &crate::mods::InlineAttachment| x.name == name) {
                warnings.push(format!(
                    "dropped attachment {path:?}: another attachment already uses the \
                     name {name:?}"
                ));
                continue;
            }
            match crate::mods::decode_b64(b64) {
                Ok(bytes) => attachments.push(crate::mods::InlineAttachment { name, bytes }),
                Err(e) => warnings.push(format!("dropped attachment {path:?}: {e:#}")),
            }
        }
        for w in &warnings {
            eprintln!("[darkmux] warning: create_mod: {w}");
        }
        // The same proposer string the finding record's `proposer` names, in
        // the one free-actor field a mod has: role handle plus the model that
        // ran it.
        let by = format!("{} ({})", self.role_id, self.model);
        // (#3112 review) A kit proposed in a sandbox on the host names its
        // files under the root the launcher stamped; in container
        // coordinates it is stored exactly as one proposed in a container.
        let kit = crate::mods::kit_in_container_coords(
            self.record_context.as_ref().and_then(|c| c.root.as_deref()),
            kit,
        );
        if let Err(e) = crate::mods::create_from_emission(
            &crate::mods::mods_dir(),
            &crate::findings::findings_dir(),
            &by,
            &for_keys,
            &kit,
            &attachments,
            crate::findings::Scope {
                mission_id: self.session.mission_id().map(str::to_string),
                phase_id: self.phase_id.clone(),
                step_id: self.step_id.clone(),
            },
            // (#2361) The HOST-known workspace source id, off the SAME
            // launcher `context` the finding record's own mapping reads:
            // the kit left the container in `/workspace/<source>/…`
            // coordinates, and `mods.gate` applies it inside a copy of the
            // source checkout, whose paths are repo-relative. A dispatch
            // whose launcher named no source is not mapped at all.
            crate::findings::source_id_of(self.record_context.as_ref()).as_deref(),
            Some(crate::mods::ModProposer {
                role: self.role_id.clone(),
                profile: self.profile.clone(),
                model: self.model.clone(),
            }),
            warnings,
        ) {
            eprintln!("[darkmux] warning: could not write mod: {e:#}");
        }
    }

    /// (#1483) Attribute a payload to the graph step this dispatch is, so the
    /// mission-graph viewer can attribute this live record to the seat card via
    /// its `payload.step_id` -> step lookup — the attribution path that works
    /// even when `session_id` isn't the `step-<id>` default (the coder-phase
    /// seat's shared `mission-run-<…>` session) — and merge the caller's
    /// `record_context` (#1959). No-op when this dispatch isn't a graph step
    /// (`step_id` unset), and for a payload whose type carries neither field.
    fn attribute(&self, payload: &mut darkmux_flow::Payload) {
        if let Some(step_id) = self.step_id.as_deref() {
            payload.attribute_step(step_id);
        }
        merge_record_context(payload, &self.record_context);
    }

    /// (#557 slice 2) Emit a telemetry flow record. Same plumbing as
    /// `emit` but routes through `build_telemetry_record` so the record
    /// lands under `category=telemetry` with a caller-supplied `source`
    /// (`"detector"`, `"runtime"`, …) the observability viewer keys on.
    fn emit_telemetry(&self, source: darkmux_flow::FlowSource, payload: darkmux_flow::Payload) {
        self.emit_telemetry_as(&self.execution, &self.role_id, Some(&self.model), source, payload);
    }

    /// (#2902 step 1b) `emit_telemetry` for a record whose work was done by
    /// a SUB-EXECUTION: the record's `execution`, `handle` and `model` name
    /// that sub-execution's own identity, role and model (CLAUDE.md contract
    /// 8), while the session, mission, phase and step stay the parent's, so
    /// the record still joins the run it happened in.
    fn emit_telemetry_as(
        &self,
        execution: &ExecutionId,
        role_id: &str,
        model: Option<&str>,
        source: darkmux_flow::FlowSource,
        mut payload: darkmux_flow::Payload,
    ) {
        self.attribute(&mut payload);
        let _ = darkmux_flow::record(crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            source,
            role_id,
            &self.session,
            execution,
            model,
            self.phase_id.as_deref(),
            payload,
        ));
    }
}

/// A streamed chunk (`model.partial`) or a writing tick
/// (`model.tool_call.writing`), as the heartbeat reads it.
struct Chunk<'a> {
    /// A real chunk (proof of work), not a writing tick.
    is_chunk: bool,
    seq: u64,
    ts: u64,
    /// `None` for a progress report: no chunk was read.
    partial_index: Option<u64>,
    cumulative_chars: u64,
    generated_chars: Option<u64>,
    phase: Option<darkmux_trajectory::StreamPhase>,
    tool_name: Option<&'a str>,
    /// (#3210) The turn's latest prefill progress, when the engine reported any.
    prompt: Option<darkmux_trajectory::PromptProgressSample>,
}

impl<'a> Chunk<'a> {
    /// (#3210) A prefill progress report that advanced: proof of work, as a
    /// chunk is (a repeat never becomes one; see `on_prompt_progress`).
    fn of_progress(p: &darkmux_trajectory::PromptProgress) -> Self {
        Self {
            is_chunk: true,
            seq: p.seq,
            ts: p.ts,
            partial_index: None,
            cumulative_chars: 0,
            generated_chars: Some(0),
            phase: None,
            tool_name: None,
            prompt: Some(darkmux_trajectory::PromptProgressSample { processed: p.processed, total: p.total }),
        }
    }

    fn of_partial(p: &'a darkmux_trajectory::Partial) -> Self {
        Self {
            is_chunk: true,
            seq: p.seq,
            ts: p.ts,
            partial_index: Some(p.partial_index),
            cumulative_chars: p.cumulative_chars,
            generated_chars: p.generated_chars,
            phase: p.phase,
            tool_name: p.tool_name.as_deref(),
            prompt: None,
        }
    }

    fn of_writing(w: &'a darkmux_trajectory::ToolCallWriting) -> Self {
        Self {
            is_chunk: false,
            seq: w.seq,
            ts: w.ts,
            partial_index: Some(w.partial_index),
            cumulative_chars: w.cumulative_chars,
            generated_chars: w.generated_chars,
            phase: Some(w.phase),
            tool_name: Some(&w.tool_name),
            prompt: None,
        }
    }
}

/// (#2877) The `dispatch.turn.heartbeat` flow payload for a chunk or a
/// writing tick. Pure, so the mapping is unit-testable apart from the
/// tailer's emission.
///
/// `sampled_at_ms` is the runtime's own millisecond clock and
/// `generated_chars` counts reasoning and tool-call arguments too, unlike
/// `cumulative_chars` (answer text only, which stays 0 while a
/// separate-field-reasoning model reasons); the viewer's rate is measured
/// on those two.
///
/// (#2889) `phase` + `tool_name` are present when the model is writing a
/// named tool call and ABSENT otherwise, never null: the keys mean
/// "writing", so absence is the other reading.
fn heartbeat_payload(c: &Chunk<'_>) -> DispatchHeartbeatPayload {
    DispatchHeartbeatPayload {
        turn_seq: c.seq,
        partial_index: c.partial_index,
        cumulative_chars: c.cumulative_chars,
        sampled_at_ms: Some(c.ts),
        generated_chars: c.generated_chars,
        prompt_chars: None,
        // (#3035) A phase a newer runtime named has no word here: absent.
        phase: c.phase.and_then(|phase| match phase {
            darkmux_trajectory::StreamPhase::WritingToolCall => Some(StreamPhase::WritingToolCall),
            darkmux_trajectory::StreamPhase::Unknown => None,
        }),
        tool_name: c.tool_name.map(|name| cap_str(name, MAX_TRAJ_FIELD_BYTES)),
        prompt_processed: c.prompt.map(|p| p.processed),
        prompt_total: c.prompt.map(|p| p.total),
        hub_relay: None,
        step_id: None,
        context: None,
    }
}

/// (#2889) The turn's OPENING heartbeat, from `model.streaming.start`:
/// `generated_chars: 0` and `prompt_chars`, the size of the request about to
/// be sent. The runtime splits that size into `system_chars` + `prompt_chars`
/// (non-system messages); the model reads both, so the heartbeat carries the
/// sum.
fn opening_heartbeat_payload(s: &darkmux_trajectory::StreamingStart) -> DispatchHeartbeatPayload {
    DispatchHeartbeatPayload {
        turn_seq: s.seq,
        partial_index: None,
        cumulative_chars: 0,
        sampled_at_ms: Some(s.ts),
        generated_chars: Some(0),
        prompt_chars: Some(s.system_chars.saturating_add(s.prompt_chars)),
        phase: None,
        tool_name: None,
        prompt_processed: None,
        prompt_total: None,
        hub_relay: None,
        step_id: None,
        context: None,
    }
}

/// (#2902 step 1a) One turn call's usage record, through the one accounting
/// writer, from the SAME counts the fold sums (`UsageCounts::of`), so the
/// records and every total derived from the trajectory are one number.
/// `turn_seq` is the one field only a turn has; `reported_model` is the
/// reply's own `model`, absent when it named none.
fn turn_tokens_payload(
    m: &darkmux_trajectory::ModelCompleted,
    role_id: &str,
    requested_model: &str,
    endpoint: &str,
    endpoint_id: Option<&str>,
) -> UsagePayload {
    let mut payload = crate::usage::usage_payload(
        &crate::usage::CallFacts {
            call_kind: crate::usage::CallKind::Turn,
            role_id: Some(role_id),
            requested_model,
            reported_model: model_id(m.reported_model.as_deref()).as_deref(),
            endpoint,
            endpoint_id,
        },
        &darkmux_trajectory::UsageCounts::of(m.usage.as_ref()),
    );
    payload.turn_seq = Some(m.seq);
    payload
}

/// (#2902 step 1b) A model id a runtime event names, when non-empty,
/// bounded like every other string lifted out of the container's
/// trajectory: a served model id comes from the endpoint's reply, which
/// darkmux does not control.
fn model_id(m: Option<&str>) -> Option<String> {
    m.filter(|m| !m.is_empty()).map(|m| cap_str(m, MAX_TRAJ_FIELD_BYTES))
}

/// (#2902 step 1b) One COMPACTOR call's usage record, through the one
/// writer. `requested_model` is the model the runtime put on the wire;
/// `compactor_model` (the tailer's own copy of the same id) is only the
/// fallback for an event that omits it. `endpoint` is the compactor's
/// endpoint fact (the LMStudio base). `generation` names the compaction the
/// call served, and `parent_role_id`/`parent_model` the specialist
/// execution it ran inside, so a reader can relate the two without
/// blending them.
fn compaction_call_tokens_payload(
    c: &darkmux_trajectory::CompactionCall,
    compactor_model: Option<&str>,
    endpoint: &str,
    endpoint_id: Option<&str>,
    parent_role_id: &str,
    parent_model: &str,
) -> UsagePayload {
    let requested_model = model_id(Some(&c.requested_model))
        .or_else(|| compactor_model.map(str::to_string))
        .unwrap_or_default();
    let mut payload = crate::usage::usage_payload(
        &crate::usage::CallFacts {
            call_kind: crate::usage::CallKind::Compaction,
            role_id: Some(COMPACTOR_ROLE),
            requested_model: &requested_model,
            reported_model: model_id(c.reported_model.as_deref()).as_deref(),
            endpoint,
            // A compactor call never goes through a hosted BRAIN's endpoint:
            // it goes to the machine's LM Studio (no id), or (#3207) to the
            // utility binding's own unmanaged endpoint (its id).
            endpoint_id,
        },
        &darkmux_trajectory::UsageCounts::of(c.usage.as_ref()),
    );
    payload.generation = Some(c.generation);
    payload.parent_role_id = Some(parent_role_id.to_string());
    payload.parent_model = Some(parent_model.to_string());
    payload
}

/// The role label a compactor call's usage record is attributed to: the
/// JOB, the way a routing call's record is attributed to `radio-router`.
/// No role manifest names the compactor; the machine's utility model
/// (`internal.utility`) runs it. (#2914) Distinct from the model-load SEAT
/// tag on `telemetry.lms` records, which is `utility` for every load of
/// that model whichever job it serves: the seat says WHICH model, the
/// handle says WHICH job.
const COMPACTOR_ROLE: &str = "compactor";

/// The detection policy a runtime event recorded, read through the one
/// config vocabulary (a pre-4.0 spelling maps to its successor). `None`
/// for an absent or unknown policy.
fn recorded_policy(policy: Option<&str>) -> Option<darkmux_types::config::DetectionPolicy> {
    use darkmux_types::config::DetectionPolicy;
    use darkmux_types::config_enum::ConfigEnum;
    let p = policy?;
    DetectionPolicy::from_token(p).or_else(|| {
        DetectionPolicy::RETIRED
            .iter()
            .find(|(old, _)| *old == p)
            .and_then(|(_, new)| DetectionPolicy::from_token(new))
    })
}

/// (#557 slice 2) Map a detector-class trajectory event to its telemetry
/// payload: the `{kind, severity, detail}` object the observability viewer
/// renders, plus the structured fields a reader filters on. Pure (no IO, no
/// global sink), so the mapping is unit-testable apart from the tailer's
/// emission. `None` for an event that is not a detector finding, and for a
/// clean stream-gate observation (the same filter that keeps
/// `dispatch.context` from flooding the stream).
fn detector_telemetry_payload(event: &darkmux_trajectory::TrajectoryEvent) -> Option<TelemetryDetectorPayload> {
    let mut finding = detector_finding(event).or_else(|| compaction_skipped_finding(event))?;
    finding.detail = cap_str(&finding.detail, MAX_TRAJ_FIELD_BYTES);
    Some(finding)
}

/// (#2799) A refused compaction (#2797), live, so an operator watching
/// occupancy stay high sees why no compaction landed. `Warn`, not `Info`:
/// `Info` reads as "recovered" (the viewer draws it with a check mark), and
/// a refusal recovered nothing: the thread is as full as before.
fn compaction_skipped_finding(event: &darkmux_trajectory::TrajectoryEvent) -> Option<TelemetryDetectorPayload> {
    let darkmux_trajectory::TrajectoryEvent::CompactionSkipped(e) = event else { return None };
    Some(TelemetryDetectorPayload::new(DetectorKind::CompactionSkipped, DetectorSeverity::Warn, format!(
        "compaction triggered at turn {} (generation {}, {} messages) and refused: {}; the thread is unchanged (#2797)",
        e.turn, e.attempted_generation, e.messages, e.reason
    )))
}

/// Each detector-class event's finding. See [`detector_telemetry_payload`].
fn detector_finding(event: &darkmux_trajectory::TrajectoryEvent) -> Option<TelemetryDetectorPayload> {
    use darkmux_trajectory::TrajectoryEvent as E;
    let new = TelemetryDetectorPayload::new;
    match event {
        E::CycleSuspected(e) => Some(TelemetryDetectorPayload {
            area: tool_target_area(&e.tool_name, &e.canonical_args, e.code_hash.as_deref()),
            ..new(DetectorKind::Cycle, DetectorSeverity::Warn, format!(
                "`{}` called {}× in the last {} tool calls: repeated-tool-call cycle (#418)",
                e.tool_name, e.count, e.window_size
            ))
        }),
        E::ReasoningLoopSuspected(e) => Some(new(DetectorKind::ReasoningLoop, DetectorSeverity::Warn, format!(
            "same reasoning repeated {}× in {} turns: reasoning loop (#461)",
            e.count, e.window_size
        ))),
        E::RepeatedToolFailure(e) => Some(TelemetryDetectorPayload {
            area: tool_target_area(&e.tool_name, &e.canonical_args, e.code_hash.as_deref()),
            ..new(DetectorKind::ToolFailure, DetectorSeverity::Warn, format!(
                "{} failures of `{}` since it last succeeded (#419)",
                e.failure_count, e.tool_name
            ))
        }),
        E::IntraTurnStallRecovered(e) => Some(TelemetryDetectorPayload {
            bound: e.bound.as_ref().map(bound_ref),
            ..new(DetectorKind::IntraTurnStall, DetectorSeverity::Info, format!(
                "runaway-reasoning turn dropped + recovered; request bound was {} (budget {}/{}, {} tokens) (#414)",
                bound_clause(e.bound.as_ref()), e.recoveries_used, e.recoveries_budget, count_or_unknown(e.completion_tokens)
            ))
        }),
        E::EmptyToolCallsRecovered(e) => Some(TelemetryDetectorPayload {
            bound: e.bound.as_ref().map(bound_ref),
            ..new(DetectorKind::EmptyToolCalls, DetectorSeverity::Info, format!(
                "the model returned finish_reason=tool_calls with no tool calls: turn dropped + \
                 recovered; request bound was {} (budget {}/{}, {} tokens) (#2190)",
                bound_clause(e.bound.as_ref()), e.recoveries_used, e.recoveries_budget, count_or_unknown(e.completion_tokens)
            ))
        }),
        E::PerTurnCapSalvaged(e) => Some(TelemetryDetectorPayload {
            bound: e.bound.as_ref().map(bound_ref),
            ..new(DetectorKind::PerTurnCap, DetectorSeverity::Info, format!(
                "{} tool call(s) salvaged; request bound was {} ({}/{} tokens) (#479)",
                e.salvaged_tool_calls, bound_clause(e.bound.as_ref()), e.completion_tokens, e.cap
            ))
        }),
        E::ToolCallDiscarded(e) => Some(TelemetryDetectorPayload {
            name: Some(e.name.clone()),
            arguments_chars: Some(e.arguments_chars),
            cut: Some(e.cut.to_string()),
            ..new(DetectorKind::DiscardedToolCall, DetectorSeverity::Warn, format!(
                "tool call `{}` was cut after {} character{} of arguments (cut={}): the JSON does \
                 not parse, so it was neither dispatched nor sent back; that turn's work is gone (#2836)",
                e.name, e.arguments_chars, if e.arguments_chars == 1 { "" } else { "s" }, e.cut
            ))
        }),
        E::MalformedToolNames(e) => Some(TelemetryDetectorPayload {
            count: Some(e.count),
            model: Some(e.model.clone()),
            sample_name_prefix: Some(e.sample_name_prefix.clone()),
            reason: Some(serde_json::to_value(e.reason).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()),
            ..new(DetectorKind::MalformedToolNames, DetectorSeverity::Warn, malformed_detail(e))
        }),
        E::EscalationTriggered(e) => Some(TelemetryDetectorPayload {
            reason: Some(e.reason.to_string()),
            model: Some(e.model.clone()),
            prompt_tokens: Some(e.prompt_tokens),
            ..new(DetectorKind::Escalation, DetectorSeverity::Warn, format!(
                "escalated out of local-tier ({}): model={}, prompt_tokens={} (#2190)",
                e.reason, e.model, e.prompt_tokens
            ))
        }),
        E::GateObservation(g) => gate_observation_detail(g).map(|d| TelemetryDetectorPayload {
            turn_seq: Some(g.seq),
            observation: Some(g.observation),
            tail_ratio: g.tail_ratio,
            slice_chars: Some(g.slice_chars),
            policy: g.policy.clone(),
            acted: g.acted,
            ..new(DetectorKind::Repetition, DetectorSeverity::Warn, d)
        }),
        E::GateAbort(g) => Some(TelemetryDetectorPayload {
            turn_seq: Some(g.seq),
            observation: Some(g.observation),
            slice_chars: Some(g.slice_chars),
            generated_chars: Some(g.generated_chars),
            policy: g.policy.clone(),
            acted: Some(g.acted),
            ..new(DetectorKind::Repetition, DetectorSeverity::Warn, format!(
                "observation {}: the degeneracy gate ended the call at {} characters ({} from this call) (#2836)",
                g.observation, g.slice_chars, g.generated_chars
            ))
        }),
        E::DispatchStart(_)
        | E::DispatchComplete(_)
        | E::StreamingStart(_)
        | E::Partial(_)
        | E::ToolCallWriting(_)
        | E::PromptProgress(_)
        | E::StreamingEnd(_)
        | E::ModelCompleted(_)
        | E::Reasoning(_)
        | E::ToolCompleted(_)
        | E::ToolCallPromoted(_)
        | E::PromotionSuppressed(_)
        | E::Rest(_)
        | E::CompactionStart(_)
        | E::CompactionCall(_)
        | E::Compaction(_)
        | E::CompactionSkipped(_)
        | E::CompactionUnproductive(_)
        | E::Context(_)
        | E::StaleContextTokens(_)
        | E::PreSendBound(_)
        | E::Checkpoint(_)
        | E::ReasoningBoundNotApplied(_)
        | E::FeedbackInjected(_)
        | E::EndpointToolCallRefused(_)
        | E::Header(_)
                | E::Unknown => None,
    }
}

/// `completion_tokens` a stall event carries: `unknown` when the upstream
/// response omitted `usage`, never a misleading 0.
fn count_or_unknown(n: Option<u64>) -> String {
    n.map_or_else(|| "unknown".to_string(), |n| n.to_string())
}

/// (#2169) A malformed-names firing names WHY the calls never ran: a
/// permission refusal is not a garbage name.
fn malformed_detail(e: &darkmux_trajectory::MalformedToolNames) -> String {
    let (count, model, sample) = (e.count, &e.model, &e.sample_name_prefix);
    match e.reason {
        darkmux_trajectory::MalformedReason::RealToolNotGranted => format!(
            "{count} tool call(s) this turn named a REAL tool this dispatch's role is not granted \
             (model={model}, sample=\"{sample}\"): never dispatched, coalesced into one feedback \
             message (#2169)"
        ),
        // (#3035) A reason a newer runtime named: say only what is known, that
        // the calls never ran. Never "not a real tool", which is a claim.
        darkmux_trajectory::MalformedReason::Unknown => format!(
            "{count} tool call(s) this turn were malformed for a reason this darkmux does not know \
             (model={model}, sample=\"{sample}\"): never dispatched (#2169)"
        ),
        darkmux_trajectory::MalformedReason::NotATool => format!(
            "{count} tool call(s) this turn carried a `name` that is not a real tool \
             (model={model}, sample=\"{sample}\"): never dispatched, coalesced into one feedback \
             message (#2169)"
        ),
    }
}

/// (#2887) A stream-gate observation is a finding only when the gate judged
/// it degenerate; the detail says what the policy did about it.
fn gate_observation_detail(g: &darkmux_trajectory::GateObservation) -> Option<String> {
    use darkmux_types::config::DetectionPolicy;
    if !g.degenerate {
        return None;
    }
    let ratio = g.tail_ratio.map_or_else(|| "?".to_string(), |r| format!("{r:.3}"));
    let base = format!(
        "observation {}: tail_ratio={ratio} over {} characters: the degeneracy gate judged this \
         repeating (#2836)",
        g.observation, g.slice_chars
    );
    if g.acted == Some(true) {
        return Some(format!("{base} and ended the call"));
    }
    Some(match recorded_policy(g.policy.as_deref()) {
        Some(DetectionPolicy::Record) => format!("{base}: recorded, not concluded"),
        Some(DetectionPolicy::Warn) => format!("{base}: warned, not concluded"),
        Some(DetectionPolicy::Off) | Some(DetectionPolicy::Conclude) | None => base,
    })
}

/// (#2165) The request bound a detector event names, in words: `the
/// reasoning check-in interval (built-in 1000)`. The per-call cap when the
/// runtime named none.
fn bound_clause(bound: Option<&serde_json::Value>) -> String {
    let Some(bound) = bound else { return "the per-call cap".to_string() };
    let Some(kind) = bound.get("kind").and_then(|v| v.as_str()) else {
        return "the per-call cap".to_string();
    };
    let source = bound.get("source").and_then(|v| v.as_str()).unwrap_or("built-in");
    let value = bound
        .get("value")
        .and_then(|v| v.as_u64())
        .map_or_else(|| "?".to_string(), |v| v.to_string());
    format!("{} ({source} {value})", bound_label(kind))
}

/// (#994) The file a `read`/`edit`/`write` firing is about, with the file's
/// firing-time content hash for staleness ranking. `None` for any other
/// tool, or args that carry no `path`.
fn tool_target_area(tool: &str, canonical_args: &str, code_hash: Option<&str>) -> Option<DetectorArea> {
    if !matches!(tool, "read" | "edit" | "write") {
        return None;
    }
    let path = extract_tool_target_path(canonical_args)?;
    Some(DetectorArea {
        files: vec![cap_str(&path, MAX_TRAJ_FIELD_BYTES)],
        code_hash: code_hash.map(|h| cap_str(h, MAX_TRAJ_FIELD_BYTES)),
    })
}

fn bound_label(kind: &str) -> String {
    match kind {
        "reasoning_checkpoint_interval" => "the reasoning check-in interval".to_string(),
        "generation_checkpoint_interval" => "the generation check-in interval".to_string(),
        "max_tokens_per_call" => "the per-call token cap".to_string(),
        "max_turns" => "the max-turns cap".to_string(),
        "max_tokens" => "the cumulative max-tokens cap".to_string(),
        "inactivity_timeout" => "the inactivity timeout".to_string(),
        other => format!("an unrecognized bound ({other})"),
    }
}

/// (#994) Parse the target file path from a tool call's canonicalized JSON
/// args — the `path` field the runtime's `read`/`edit`/`write` tools carry.
/// This mirrors only the *parse* step of the runtime-side
/// `extract_edit_target_path` (`runtime/src/loop_runner.rs`); the runtime crate
/// is out-of-workspace, so the tiny parser is replicated here per the repo's
/// "inline-over-crate for small needs" convention rather than shared across the
/// boundary. It deliberately does NOT replicate that function's lexical path
/// normalization (#471): the #994 retrieve slice normalizes both the stored
/// keys and the current files *together* at match time, so capturing the path
/// verbatim here is sufficient (and keeps the raw record faithful to what the
/// model passed). The normalizer lands once, in the retrieve slice where it is
/// actually used, rather than speculatively here.
///
/// Returns `None` when the args don't parse as JSON or carry no string `path`.
fn extract_tool_target_path(raw_args: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(raw_args)
        .ok()
        .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(String::from))
}

/// Cap a string at `max` bytes, truncating at a UTF-8 char boundary (so the
/// result stays valid) and appending a marker that records the original size.
/// Short strings are returned unchanged. Container-written trajectory fields
/// flow into flow-record payloads (flow stream, audit chain, Redis, viewer);
/// bounding them at ingest stops an adversarial or buggy container from
/// injecting a pathologically large string (#237 defense-in-depth, layered
/// under the viewer's output encoding).
fn cap_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}… [truncated; original {} chars / {} bytes]",
        &s[..cut],
        s.chars().count(),
        s.len()
    )
}

/// (#2007) Cap a tool RESULT at `max` bytes by removing the MIDDLE, keeping
/// both ends.
///
/// `cap_str` keeps the head, which is right for the fields it guards (a tool
/// name, a command, a finish reason — the meaning is at the front). It is
/// wrong for a tool result: a test run's verdict is the LAST line
/// (`Tests: 2 failed, 86 passed`), so head-only truncation discards precisely
/// the diagnostic the record exists to preserve, while keeping the setup
/// noise. The command echo at the top and the verdict at the bottom are the
/// two regions that carry meaning; the middle is the part nobody reads.
///
/// Deterministic and model-free ON PURPOSE. The obvious alternative — have
/// the utility model summarize an oversized result — is the pattern CLAUDE.md
/// names forbidden ("Using the LLM to observe the LLM ... is the forbidden
/// pattern", #1286, the observer must not join the observed), and it would
/// turn an evidence artifact into an interpretation: a truncation announces
/// itself, whereas a summary reads as fact and misleads whoever is diagnosing
/// if it drops the line that mattered. This record feeds the tamper-evident
/// audit chain, where derived text has no business.
///
/// The elision marker carries the true original size, so the cut is never
/// silent — the same in-band contract `cap_str` established.
fn cap_result_middle(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let marker_budget = 96;
    let keep = max.saturating_sub(marker_budget);
    // 3:1 head:tail. The head carries the command and the first failures; the
    // tail carries the verdict. Weighted to the head because a result that is
    // ONLY long is usually long at the front (a file listing, a build log),
    // while the tail's value is concentrated in its last few lines.
    let head_len = keep * 3 / 4;
    let tail_len = keep - head_len;

    let mut head_cut = head_len.min(s.len());
    while head_cut > 0 && !s.is_char_boundary(head_cut) {
        head_cut -= 1;
    }
    let mut tail_start = s.len().saturating_sub(tail_len);
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    // Degenerate bounds (a tiny `max`) must not produce overlapping slices.
    if tail_start <= head_cut {
        return cap_str(s, max);
    }

    format!(
        "{}\n… [middle elided; original {} chars / {} bytes]\n{}",
        &s[..head_cut],
        s.chars().count(),
        s.len(),
        &s[tail_start..]
    )
}

/// (#2963) The turn's tool calls that RUN, in order: the runtime marks a
/// call it will not dispatch (ungranted, not a tool, cut off mid-arguments;
/// its `plan_tool_calls`) `runs: false`. `None` when the record does not
/// say its calls were planned, or carries no calls: neither list is then
/// written, so a call never reads as "running" without the runtime saying
/// so.
fn running_tool_calls(m: &darkmux_trajectory::ModelCompleted) -> Option<Vec<&darkmux_trajectory::ToolCallEntry>> {
    if !m.calls_planned {
        return None;
    }
    Some(m.tool_calls.as_ref()?.iter().filter(|c| c.runs != Some(false)).collect())
}

/// (#2963 review, CONSIDER 2) A name the runtime knows as a tool: one some
/// role-vocab token grants (`role_to_runtime` over `KNOWN_ROLE_VOCAB`, the
/// one mapping). A model-invented name never rides the flow stream (#2169
/// cleans them for the same reason).
fn is_known_runtime_tool(name: &str) -> bool {
    KNOWN_ROLE_VOCAB.iter().any(|token| role_to_runtime(token).contains(&name))
}

/// (#2963) `dispatch.turn`'s `tool_names`: the tool name of each call that
/// RUNS (`running_tool_calls`), in order, `null` for a name that is not a
/// known runtime tool. Present (possibly empty) whenever the turn made any
/// calls, so its length is how many will complete; `None` for a turn with
/// none. The viewer names `tool_names[k]` (the word and the icon) while the
/// turn's k-th running call runs.
fn turn_tool_names(m: &darkmux_trajectory::ModelCompleted) -> Option<Vec<Option<String>>> {
    let running = running_tool_calls(m)?;
    if m.tool_calls.as_ref()?.is_empty() {
        return None;
    }
    Some(running.into_iter().map(|c| is_known_runtime_tool(&c.name).then(|| c.name.clone())).collect())
}

/// (#2963) `dispatch.turn`'s `tool_paths`: the runtime's `path` (the path
/// argument only, never the content) of each call that RUNS, aligned with
/// `tool_names`, `null` for a call without one. A path over
/// `MAX_TRAJ_FIELD_BYTES` is `null`, not clipped, since a clipped path names
/// a different file. `None` (the key is left out) when no running call has
/// a path.
fn turn_tool_paths(m: &darkmux_trajectory::ModelCompleted) -> Option<Vec<Option<String>>> {
    let paths: Vec<Option<String>> = running_tool_calls(m)?
        .into_iter()
        .map(|c| match c.path.as_deref() {
            Some(p) if !p.is_empty() && p.len() <= MAX_TRAJ_FIELD_BYTES => Some(p.to_string()),
            _ => None,
        })
        .collect();
    paths.iter().any(Option::is_some).then_some(paths)
}

/// A turn reply's usage block as the payload carries it.
fn turn_usage(u: &darkmux_trajectory::Usage) -> TurnUsage {
    TurnUsage {
        prompt_tokens: u.prompt_tokens,
        completion_tokens: u.completion_tokens,
        total_tokens: u.total_tokens,
        reasoning_tokens: u.reasoning_tokens,
        cached_tokens: u.cached_tokens,
    }
}

/// How a tool call ended, as the payload carries it. `None` for an outcome a
/// newer runtime named (#3035): the payload has no word for it, and absent is
/// what a record from before the field reads as.
fn tool_outcome(o: darkmux_trajectory::ToolOutcomeKind) -> Option<ToolOutcome> {
    match o {
        darkmux_trajectory::ToolOutcomeKind::Ok => Some(ToolOutcome::Ok),
        darkmux_trajectory::ToolOutcomeKind::Reported => Some(ToolOutcome::Reported),
        darkmux_trajectory::ToolOutcomeKind::Failed => Some(ToolOutcome::Failed),
        darkmux_trajectory::ToolOutcomeKind::Unknown => None,
    }
}

/// The request bound a runtime event names, as the payload carries it. The
/// runtime forwards it as an opaque object; a shape it does not name is left
/// out rather than guessed.
fn bound_ref(bound: &serde_json::Value) -> BoundRef {
    BoundRef {
        kind: bound.get("kind").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
        value: bound.get("value").and_then(|v| v.as_u64()),
        source: bound.get("source").and_then(|v| v.as_str()).map(str::to_string),
    }
}

/// Result of probing the host for the internal Docker runtime's two
/// prerequisites (daemon reachable + `darkmux-runtime:latest` built).
///
/// Single source of truth shared by two consumers with different
/// presentation: the dispatch-time `check_docker_preflight()` maps these
/// to a hard bail (a stuck dispatch is worse than a refused one), while
/// `darkmux doctor`'s `check_docker_runtime` maps them to a non-fatal Warn
/// so a fresh operator learns the requirement at setup time rather than
/// only when their first dispatch fails (#680).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerRuntimeStatus {
    /// Docker daemon reachable AND the `RUNTIME_IMAGE` is built — ready.
    Ready,
    /// The `docker` binary isn't on PATH.
    BinaryMissing,
    /// `docker` is present but `docker version` failed (daemon not running).
    /// Carries the trimmed stderr for diagnostics.
    DaemonUnreachable(String),
    /// Docker is up but no runtime image built for this darkmux is local —
    /// the dispatch pulls the version-pinned one.
    ImageMissing,
    /// (#2923) Docker is up and a runtime image is present where dispatch
    /// would take it from, but it does not match this darkmux and dispatch
    /// refuses it rather than pulling (a present pinned image with a
    /// contradicting or missing label, or one that could not be inspected).
    /// Carries the refusal dispatch would print.
    ImageRefused(String),
    /// Couldn't run the image probe even though the daemon answered (rare —
    /// same binary as the version probe). Carries the error string.
    ProbeError(String),
}

/// Probe the host for Docker availability + the runtime image. Pure of any
/// presentation decision — callers map the returned status to a bail
/// (dispatch) or a Warn (doctor).
pub fn docker_runtime_status() -> DockerRuntimeStatus {
    // (#2923) This crate's unit tests never touch the host's Docker: the
    // daemon is taken as up and the image plan runs against the same fixed
    // store `ensure_darkmux_image_present` uses under `cfg(test)`.
    #[cfg(test)]
    {
        status_for_plan(crate::runtime_image::plan_default_image(
            &crate::runtime_image::UnitTestMatchingLatest,
            env!("CARGO_PKG_VERSION"),
            None,
        ))
    }
    #[cfg(not(test))]
    docker_runtime_status_live()
}

#[cfg(not(test))]
fn docker_runtime_status_live() -> DockerRuntimeStatus {
    // Step 1: docker binary exists + daemon is reachable.
    if let Some(down) = probe_docker_daemon(crate::runtime_image::INSPECT_TIMEOUT) {
        return down;
    }

    // Step 2: a darkmux runtime image is present locally — either the dev-built
    // `RUNTIME_IMAGE` tag OR the version-pinned GHCR image pulled on demand
    // (#759). `Ready` means at least one is present (no pull needed); otherwise
    // `ImageMissing`, which the dispatch preflight resolves by pulling GHCR.
    // (Daemon-unreachable cases were caught in Step 1.)
    //
    // (#2923) "Present" means a USABLE image: one whose version matches this
    // darkmux. A stale or unlabeled local `:latest` next to an absent pin is
    // `ImageMissing`, because the dispatch will pull.
    // (#2923 review C8) A plan dispatch would REFUSE is reported as such, so
    // doctor never says "will pull" where dispatch refuses.
    status_for_plan(crate::runtime_image::plan_default_image(
        &crate::runtime_image::DockerImageInspector::default(),
        env!("CARGO_PKG_VERSION"),
        None,
    ))
}

/// `docker version`, bounded: `None` when the daemon answered, otherwise why
/// not. A wedged Docker Desktop leaves this call hanging, so an unbounded
/// probe would hang doctor and every dispatch preflight with it.
fn probe_docker_daemon(timeout: Duration) -> Option<DockerRuntimeStatus> {
    use crate::bounded_command::{run_bounded, Bounded};
    match run_bounded(darkmux_sandbox::DockerBackend::version(), timeout) {
        Bounded::Finished { success: true, .. } => None,
        Bounded::Finished { stderr, .. } => Some(DockerRuntimeStatus::DaemonUnreachable(
            String::from_utf8_lossy(&stderr).trim().to_string(),
        )),
        Bounded::TimedOut { seconds } => Some(DockerRuntimeStatus::DaemonUnreachable(format!(
            "`docker version` did not answer within {seconds}s; Docker Desktop may be stuck (quit and reopen it)"
        ))),
        Bounded::Interrupted => Some(DockerRuntimeStatus::ProbeError("`docker version` was interrupted".into())),
        Bounded::SpawnFailed(_) => Some(DockerRuntimeStatus::BinaryMissing),
    }
}

/// Pure: the default-image plan → the status doctor shows. A plan dispatch
/// would refuse is `ImageRefused`, never `ImageMissing` ("will pull").
fn status_for_plan(plan: Result<crate::runtime_image::DefaultImagePlan>) -> DockerRuntimeStatus {
    match plan {
        Ok(plan) if !plan.needs_pull => DockerRuntimeStatus::Ready,
        Ok(_) => DockerRuntimeStatus::ImageMissing,
        Err(e) => DockerRuntimeStatus::ImageRefused(e.to_string()),
    }
}

/// Verify Docker is reachable, then resolve the darkmux runtime image —
/// pulling the version-pinned GHCR image on demand if no local image exists
/// (#759). Returns the resolved image ref. Called by `dispatch()` BEFORE the
/// role-load / model-probe / workspace setup so a new user without Docker gets
/// a clean, operator-actionable bail, and a `brew install` user without a
/// local image gets a one-time pull instead of a "build from source" dead-end.
///
/// `remedy` is why Docker was needed and the way to need none, from the
/// caller's one read of the setting ([`darkmux_sandbox::Selection::docker_remedy`]).
fn check_docker_preflight(explicit: Option<&str>, remedy: Option<String>) -> Result<crate::runtime_image::ResolvedImage> {
    match docker_runtime_status() {
        // Daemon up (image present OR absent) — resolve the darkmux image,
        // pulling the version-pinned GHCR image on demand if none is local.
        // `ImageRefused` resolves too: an explicitly named image may still be
        // fine, and on the default path the resolver produces the refusal.
        DockerRuntimeStatus::Ready
        | DockerRuntimeStatus::ImageMissing
        | DockerRuntimeStatus::ImageRefused(_) => ensure_darkmux_image_present(explicit),
        // Docker missing / daemon unreachable / probe error → actionable bail
        // (reuse the pure mapper, which returns Err for all of these). The
        // `.and_then` only adapts the Ok type so the signature lines up —
        // these variants never produce Ok.
        other => preflight_result_for(other, remedy.as_deref())
            .and_then(|()| Err(anyhow!("docker preflight produced no runtime image"))),
    }
}

/// The darkmux runtime image as a dispatch resolves it (Docker reachable,
/// the version-checked local or pinned image, pulled when absent), by the
/// content id that was checked. For containers darkmux runs beside
/// dispatch: client previews (#3456). It reads `runtime.sandbox` for its
/// Docker remedy; a run that already read it uses
/// [`resolved_runtime_image_with`].
pub fn resolved_runtime_image() -> Result<String> {
    resolved_runtime_image_with(darkmux_sandbox::selection().ok().and_then(|s| s.docker_remedy()))
}

/// (#906, #3355 review) [`resolved_runtime_image`] with the Docker remedy of
/// the caller's own read of the setting (`None`: no remedy is named), for a
/// lab run's tests: the same preflight and version check a dispatch gets,
/// by the content id that was checked, so a tag re-pointed after the check
/// cannot swap the image.
pub fn resolved_runtime_image_with(remedy: Option<String>) -> Result<String> {
    check_docker_preflight(None, remedy).map(|image| image.id)
}

/// The `--user` a darkmux container runs as, as the dispatch container
/// gets it: the operator's `runtime.container_user`, else the platform's
/// answer (`None` keeps the image's user). Files written into a bind mount
/// then belong to whoever owns it.
pub fn runtime_container_user() -> Result<Option<String>> {
    let user = resolve_container_user(
        darkmux_types::config_access::container_user_override().as_deref(),
        darkmux_platform::current(),
    )?;
    Ok(user.docker_user())
}

/// (#3112) `\n<why Docker, and the way to need none>`, or nothing when the
/// sandbox read is not Docker (`remedy` is `None`).
fn docker_remedy_line(remedy: Option<&str>) -> String {
    remedy.map(|r| format!("\n{r}.")).unwrap_or_default()
}

/// Map a probe result to the dispatch-time bail (pure — unit-testable
/// without Docker on the host). `remedy` is the caller's
/// [`darkmux_sandbox::Selection::docker_remedy`].
fn preflight_result_for(status: DockerRuntimeStatus, remedy: Option<&str>) -> Result<()> {
    match status {
        DockerRuntimeStatus::Ready => Ok(()),
        // (#3112) Each names why Docker was asked for (the sandbox setting)
        // and, where Seatbelt can run, how to need no Docker.
        DockerRuntimeStatus::DaemonUnreachable(stderr) => bail!(
            "darkmux's runtime requires Docker, but `docker version` failed:\n  {}\n\
             Start Docker Desktop and retry.{}",
            stderr,
            docker_remedy_line(remedy)
        ),
        DockerRuntimeStatus::BinaryMissing => bail!(
            "darkmux's runtime requires Docker, but the `docker` binary isn't on PATH.\n\
             Install Docker Desktop (https://www.docker.com/products/docker-desktop) and retry.{}",
            docker_remedy_line(remedy)
        ),
        DockerRuntimeStatus::ImageMissing => bail!(
            "no darkmux runtime image for darkmux {version} found locally. darkmux pulls the \
             version-pinned image `{}` from GHCR on demand; if that pull \
             can't run, build it once from the root of a darkmux {version} source checkout:\n  \
             {}",
            ghcr_runtime_image(),
            crate::runtime_image::rebuild_command(RUNTIME_IMAGE, env!("CARGO_PKG_VERSION")),
            version = env!("CARGO_PKG_VERSION"),
        ),
        DockerRuntimeStatus::ProbeError(e) => {
            Err(anyhow!("running `docker images` to check for runtime image: {e}"))
        }
        DockerRuntimeStatus::ImageRefused(refusal) => Err(anyhow!(refusal)),
    }
}

/// (#450, E14 refactor 1b) Resolve the model id this internal-runtime
/// dispatch should target for the given role.
///
/// Selection chain:
/// 1. Load the profile registry, then resolve the active profile via
///    `ProfileRegistry::resolve_active(profile_override)` (#1054): the CLI
///    `--profile` override when it names a profile defined here, else
///    `registry.default_profile`. An override that ISN'T defined on this
///    machine falls back to `default_profile` (logged) rather than failing —
///    a machine-agnostic caller names the profile it wants and each machine
///    maps it to a lab-validated model. When nothing resolves, a hard error
///    naming the fix.
/// 2. Look up the profile + call `select_model(role, profile, skill_lookup)`,
///    which capability-scores the role against the profile's models (#590),
///    falling back to the profile's default model when no vectors
///    are populated (ModelRole removed in #601).
/// 3. On no-default / no-model failures (a registry that LOADED fine but has
///    nothing usable), a hard error naming the profile and the fix. (4.0)
///    There is no fallback to "whatever LMStudio happens to have loaded":
///    that is the contaminating-dispatch anti-pattern (a user-loaded model
///    has unknown load configuration, the #1135 ghost).
///
/// (#1269) A registry-LOAD failure (step 1 itself erroring — malformed
/// JSON, a bad profile) gets its own named error too: one config mistake,
/// ONE clear error.
///
/// `skip_lmstudio_residency`: mock-model harness escape hatch (real Docker
/// dispatch, fake "model" — see `crates/darkmux-crew/tests/mock_dispatch_proof.rs`
/// and `tools/darkmux-mock-model`). When `true` (set by `dispatch()` exactly
/// when `opts.model_base_url_override` is `Some`), this function resolves
/// the model NAME only — it skips `ensure_model_loaded_at_ctx` (a REAL `lms
/// load` call) and the loaded-vs-selected cross-check (a REAL `lms ps`
/// call). Without this, a dispatch pointed at a scripted mock server still
/// tried to load the mock's made-up model id into the operator's REAL
/// LMStudio — `lms load <unknown-id>` fell into an interactive
/// disambiguation picker and hung forever waiting on a TTY that a
/// non-interactive test never provides (found empirically building the
/// mock-model harness: `resolve_dispatch_model_internal` looked I/O-free
/// from its name and doc, but touches real LMStudio as a side effect of
/// "just resolving a model id"). `false` everywhere else preserves
/// existing behavior exactly.
///
/// (#2240) The wire `model` id for a REAL LMStudio dispatch of the selected
/// `id`: the SAME darkmux-namespaced identifier `ensure_model_resident`
/// derives for its `lms load`/`lms ps` calls (`bare_model_key` +
/// `darkmux_gestalt::namespaced_identifier`), so the id landing in the HTTP
/// `model` field / the container's `--model` flag is byte-identical to the
/// one LMStudio just loaded (or reused) it under.
///
/// Before this, `resolve_dispatch_model_internal` put the BARE `id` on the
/// wire while the residency preflight loaded the model under `darkmux:<id>`
/// — a real contract split, not a cosmetic one: the namespace convention
/// (registry item 4, ABSOLUTE for model lifecycle, #1274) says darkmux
/// dispatches only TO `darkmux:*` instances, because a user-loaded copy of
/// the right model has unknown load configuration (the #1135 ghost — a
/// model silently JIT-loaded at LMStudio's 4096 default instead of the
/// profile's declared `n_ctx`, producing confident-but-truncated output a
/// smoke test can't catch). A bare-key dispatch happened to resolve
/// correctly when darkmux's was the ONLY resident under that base model —
/// but the planner deliberately creates co-residency on purpose (loading
/// `darkmux:foo` alongside a foreign `foo` is a sanctioned outcome), and
/// LMStudio's own bug tracker documents bare-key resolution across
/// multiple same-key residents as undocumented/ambiguous (its own
/// maintainers have open "more-info-needed" reports on exactly this
/// shape). LMStudio's own docs confirm the fix direction is valid: an
/// instance loaded under `--identifier <name>` is addressed in the chat
/// completions `model` field BY that identifier — the documented way to
/// disambiguate multiple resident copies of the same base model, and
/// exactly the mechanism `is_reloadable_target`/`ensure_model_resident`
/// already lean on for load/unload. This function now returns that same
/// identifier for dispatch, not just for residency bookkeeping.
///
/// (#2902 step 3) Takes the selected model itself (`Target::wire_model`
/// calls it), so the pre-#2902 "id not found in the profile" fallback is
/// gone with the lookup it guarded.
///
/// **This trades a silent wrong answer for a loud failure, and the loud
/// failure is NEW.** A bare model key always resolves — worst case by
/// LMStudio JIT-loading a fresh copy at its own 4096 default (the #1135
/// ghost). A namespaced identifier exists only while darkmux's own
/// instance is resident, and LMStudio answers a request naming an absent
/// identifier with a hard 400 "not found" rather than loading anything.
/// So if the instance disappears BETWEEN the residency preflight and the
/// call — a TTL expiry, an `lms unload` or `darkmux machine eject` from
/// another shell, an LMStudio restart — this dispatch now fails instead of
/// silently running against a JIT-loaded copy at the wrong context. That
/// is the right trade (a confidently-truncated answer is worse than an
/// error), but it is a real behavior change, and
/// [`residency_lost_detail`] exists so the operator reads it as "darkmux's
/// instance went away" and not as a raw LMStudio 400.
pub(crate) fn managed_wire_model(pm: &darkmux_types::ProfileModel) -> String {
    darkmux_gestalt::namespaced_identifier(bare_model_key(&pm.id), pm.identifier.as_deref())
}

/// (#2240) Re-word a dispatch failure that means *darkmux's own instance is
/// no longer resident* — the new hard-failure mode
/// [`managed_wire_model`] introduces.
///
/// Pre-#2240 the wire carried a bare model KEY, which LMStudio would always
/// resolve, JIT-loading a copy at its own default context if it had to. The
/// wire now carries the darkmux IDENTIFIER, which exists only while our
/// instance is loaded — so a preflight-then-vanish window (TTL expiry, an
/// `lms unload`/`darkmux machine eject` from another shell, an LMStudio
/// restart) surfaces as LMStudio's raw 400 "model not found", which reads
/// like the profile names a model the operator never downloaded. It does
/// not; it names an instance that was there a moment ago.
///
/// Deliberately NARROW: `None` unless the wire id carries the darkmux
/// namespace, so this can never re-word a genuine "you typed a model id
/// that does not exist". That does leave the documented `identifier`
/// opt-out uncovered — an operator who named their own alias sees
/// LMStudio's own error naming that same alias back, which is already
/// recognizable to the person who chose it.
///
/// Pure over its inputs so the classification is unit-testable without a
/// live LMStudio, exactly like [`identifier_already_resident`].
pub(crate) fn residency_lost_detail(wire_model: &str, detail: &str) -> Option<String> {
    if !darkmux_gestalt::is_darkmux_owned(wire_model) {
        return None;
    }
    let lower = detail.to_ascii_lowercase();
    if !(lower.contains("not found")
        || lower.contains("model_not_found")
        || lower.contains("no models loaded"))
    {
        return None;
    }
    Some(format!(
        "darkmux dispatch: LMStudio has no instance named `{wire_model}`. darkmux \
         dispatches only to its OWN namespaced instance (#1274), and the residency \
         preflight had just loaded (or reused) one under that identifier — so it went \
         away between the preflight and this call: a TTL expiry, an `lms unload` / \
         `darkmux machine eject` from another shell, or an LMStudio restart. `lms ps` \
         shows what is resident now; re-running the dispatch reloads it. (#2240)"
    ))
}

/// (#2265) What one dispatch's model resolution settled on: the wire model id
/// and the profile it came from, from the ONE resolution (the profile name is
/// provenance for a mod's `proposer`, so it must be the one that selected the
/// model, not a second derivation).
struct ResolvedDispatch {
    wire_id: String,
    profile_name: String,
    /// The lease on the model the preflight just loaded.
    hold: PreflightHold,
}

fn resolve_dispatch_model_internal(
    role: &crate::types::Role,
    profile_override: Option<&str>,
    config_path: Option<&str>,
    skip_lmstudio_residency: bool,
    allow_utility_model: bool,
) -> Result<String> {
    resolve_dispatch_internal(role, profile_override, config_path, skip_lmstudio_residency, allow_utility_model)
        .map(|r| r.wire_id)
}

/// [`resolve_dispatch_model_internal`] keeping the resolved profile name.
fn resolve_dispatch_internal(
    role: &crate::types::Role,
    profile_override: Option<&str>,
    config_path: Option<&str>,
    skip_lmstudio_residency: bool,
    allow_utility_model: bool,
) -> Result<ResolvedDispatch> {
    let hold = std::cell::RefCell::new(None);
    let resolved = resolve_dispatch_model_with_hosts(
        role,
        profile_override,
        config_path,
        skip_lmstudio_residency,
        allow_utility_model,
        &|pm| {
            *hold.borrow_mut() = ensure_model_loaded_at_ctx(pm)?;
            Ok(())
        },
        &|| engine::lmstudio().resident_ids(),
    )?;
    Ok(ResolvedDispatch { hold: hold.into_inner(), ..resolved })
}

/// (#2240) The host-effect seam for [`resolve_dispatch_model_internal`],
/// following the one [`ensure_model_resident`] already established rather
/// than inventing a second shape.
///
/// The RETURN VALUE of this function IS the dispatch's wire `model` id — it
/// reaches LMStudio's chat-completions body and the container's `--model`
/// flag with no further transformation, so the return value is a contract
/// in its own right. Pinning only the pure [`managed_wire_model`]
/// helper left the CALL SITE untested: deleting the
/// `wire_id = target.wire_model()` assignment, and hoisting it OUT
/// of the `!skip_lmstudio_residency` guard (which would put
/// `darkmux:<mock-id>` on the wire for every mock-server dispatch), each
/// left the whole crate green. The two injected effects are precisely the
/// ones that would otherwise shell out to a real `lms`
/// (`ensure_model_loaded_at_ctx` → `lms load`, `engine::lmstudio().resident_ids()`
/// → `lms ps`), so a unit test can drive BOTH arms of that guard and assert
/// the returned wire id without touching the operator's LMStudio.
fn resolve_dispatch_model_with_hosts(
    role: &crate::types::Role,
    profile_override: Option<&str>,
    config_path: Option<&str>,
    skip_lmstudio_residency: bool,
    allow_utility_model: bool,
    ensure_resident: &dyn Fn(&darkmux_types::ProfileModel) -> Result<()>,
    list_loaded: &dyn Fn() -> Result<Vec<String>>,
) -> Result<ResolvedDispatch> {
    use darkmux_profiles::profiles::load_registry;

    let loaded = load_registry(config_path).map_err(|e| {
        // No registry at all is the first-run case and the inner message
        // already says the fix (`darkmux init`). The "fix the file" wrapper
        // is for a registry that EXISTS and is broken; wrapping a not-found
        // in it told a fresh user to fix a file they do not have.
        if e.to_string().contains("no profile registry found") {
            return anyhow!("{e:#}");
        }
        anyhow!(
            "darkmux dispatch: profile registry not loadable ({e}). \
             Fix the registry file named above. This is a hard stop, not a \
             fallback to whatever LMStudio has loaded, since a broken config \
             can't tell us what you intended to dispatch to. (#1269)"
        )
    })?;

    // (#2902 step 3) ONE resolution: quarantine (#1282), the role-aware
    // profile precedence (#1054/#1547), `select_model` with the utility
    // set-aside (#2914), and the selected model's endpoint.
    let mapped = role_profile_binding(Some(&role.id), profile_override);
    let resolution =
        crate::target::resolve_in(&loaded.registry, role, profile_override, mapped, allow_utility_model)?;

    // (#1054) Resolve the active profile: the CLI `--profile` override is
    // tried first, then the registry's `default_profile`. A `--profile` that
    // names a profile NOT defined on this machine falls back to
    // `default_profile` (the machine-agnostic-caller contract — a workflow
    // names the profile it wants; each machine maps it to a lab-validated
    // model or degrades to its default). When nothing resolves, a hard error.
    // (#1547) Role-aware: when no `--profile` override is given, this now
    // honors the `role_profiles.<role.id>` map before falling to
    // `default_profile` — the same precedence the review launcher already
    // applies to this map, now honored on the container dispatch path too.
    // (4.0) No profile, or a profile that selects no model, is a hard error
    // with the one shared message; there is no fallback to whatever LMStudio
    // has loaded (a user-loaded model has unknown load configuration, the
    // #1135 ghost). A quarantined `default_profile` already hard-stopped in
    // `resolve_in`.
    let target = resolution.require(&role.id, profile_override, &loaded.path)?;
    let active_name = target.profile_name.clone();
    // Surface the fallback so the operator isn't surprised which model ran:
    // an explicit `--profile X` that resolved to a different name means X
    // wasn't defined here.
    if let Some(req) = profile_override {
        if req != active_name.as_str() {
            eprintln!(
                "darkmux dispatch: requested profile `{req}` is not defined \
                 on this machine; using default_profile `{active_name}` instead. Define \
                 `{req}` in ~/.darkmux/profiles.json to select a profile-specific \
                 model. (#1054)"
            );
        }
    }

        let id = target.model.id.clone();
        // (#2038) Before anything else: a placeholder id would reach
        // LM Studio and come back as "model not found", which reads as
        // an LM Studio problem. It is an unfilled blank from
        // `darkmux init`, and the message has to say so. Unconditional,
        // so a residency-skipping path cannot carry the placeholder on.
        if is_placeholder_model_id(&id) {
            bail!(placeholder_model_error(&active_name, &id, &loaded.path));
        }
        // (#1135) Load the selected model at the profile's DECLARED n_ctx
        // before dispatch — and before the #408 cross-check below, which
        // then finds it resident. Pre-#1135 the dispatch only resolved the
        // model *id* and let LMStudio JIT-load it at the MODEL default
        // (e.g. 4096 on devstral), silently truncating large inputs (a
        // pr-review diff overflows 4096 → garbage review, no error). The
        // profile *declares* the context; honor it.
        //
        // (#2240) `wire_id` starts as the bare selection and is upgraded
        // below, only for a real LMStudio dispatch, to the SAME
        // darkmux-namespaced identifier the JIT-load just created (or
        // reused). Putting the bare key on the wire let a dispatch aimed
        // at "foo" resolve to a co-resident user-loaded "foo" instead of
        // darkmux's own instance — the namespace convention's registry
        // item 4 is ABSOLUTE for model lifecycle (#1274): darkmux
        // dispatches only TO `darkmux:*` instances, because a
        // user-loaded copy of the right model has unknown load
        // configuration (the #1135 ghost — a model silently JIT-loaded
        // at LMStudio's 4096 default instead of the profile's n_ctx).
        // This mirrors the identifier `ensure_model_resident` itself
        // derives for the `lms load`/`lms ps` calls — see that
        // function's `model_key`/`identifier` derivation — so the id
        // this function hands back to the wire is byte-identical to the
        // one that now answers for it.
        let mut wire_id = id.clone();
        if !skip_lmstudio_residency {
            ensure_resident(&target.model)?;
            wire_id = target.wire_model();
        }
        // (#450 review note / #408) Cross-check against actual
        // LMStudio loaded models. Residents loaded for one profile (a
        // prior dispatch, or a hand `lms load`) don't update
        // `default_profile` in the registry — so this path could select
        // `balanced`'s default model while LMStudio holds `fast`'s
        // models. The dispatch would then fail at the LMStudio call
        // (or worse, silently route to a different model if the id
        // collides). Surfacing the mismatch here makes the
        // misconfiguration operator-visible at dispatch time, not at
        // LMStudio's cryptic "model not loaded" error.
        if !skip_lmstudio_residency {
            if let Ok(loaded_ids) = list_loaded() {
            if !loaded_ids.is_empty() && !loaded_ids.iter().any(|m| m == &id) {
                let loaded = loaded_ids.join(", ");
                if strict_selection_enabled() {
                    // (#408) Strict mode: a selected-vs-loaded
                    // mismatch is the dispatch-contamination case from
                    // the `feedback_model_unload_load_authority` memory
                    // note — proceeding risks measuring or attributing
                    // the wrong model, inheriting class-wide errors
                    // into every downstream claim. In a methodology /
                    // CI run the operator opts into hard-fail rather
                    // than a silent route to whatever LMStudio has
                    // loaded.
                    bail!(
                        "darkmux dispatch: profile `{active_name}` selects \
                         `{id}`, but LMStudio has loaded [{loaded}] and \
                         DARKMUX_STRICT_SELECTION is set: refusing to dispatch \
                         against an unselected model. Fix: `lms load {id}` to load \
                         the selected model, update `default_profile` to match \
                         what's loaded, or unset DARKMUX_STRICT_SELECTION to \
                         proceed anyway. (#408)"
                    );
                }
                eprintln!(
                    "darkmux dispatch: WARNING: profile `{active_name}` \
                     selects `{id}`, but LMStudio has loaded [{loaded}]. \
                     Residents loaded for another profile don't update \
                     `default_profile` in the registry; your loaded model \
                     won't match the selection. To fix: either `lms load {id}` \
                     to align LMStudio with the registry's default, or update \
                     `default_profile` to match what's loaded. Set \
                     DARKMUX_STRICT_SELECTION=1 to make this mismatch fatal \
                     instead of a warning. (#450 review note, #408)"
                );
            }
            }
        }
        // (#2240 review) The #408 mismatch warning ~30 lines above names
        // this model by its KEY (``selects `{id}` ``) and advises
        // ``lms load {id}`` — `lms load` takes a KEY, never an
        // identifier, so THAT remedy has to stay bare. Both lines can
        // fire in one dispatch, so this one names the same key and then
        // discloses the instance actually being dispatched against,
        // rather than silently printing a second spelling of one model
        // and leaving the operator to work out they are the same thing.
        if wire_id == id {
            darkmux_types::diag_eprintln!("darkmux dispatch: selected model `{id}` via profile `{active_name}`");
        } else {
            darkmux_types::diag_eprintln!(
                "darkmux dispatch: selected model `{id}` via profile `{active_name}`; \
                 dispatching against darkmux's own resident instance `{wire_id}` (#2240)"
            );
        }
        Ok(ResolvedDispatch { wire_id, profile_name: active_name, hold: None })
}

/// (#590) Best-effort: the machine's registered utility model
/// (`internal.utility`) and (#2914) its declared window, for overlaying onto
/// the compactor. `None` if the registry isn't loadable or no utility model
/// is registered — (#2571) NOT a case where the runtime keeps a built-in
/// default compactor; there is no runtime default any more. This `None`
/// flows straight through `apply_utility_model` into
/// `compaction.compactor_model`, which stays `None`, which means compaction
/// is OFF outright for the dispatch (disclosed loudly by
/// `unset_compactor_warning` at the call site above). Mirrors the
/// loud-but-soft posture of `resolve_dispatch_model_internal`: a missing
/// binding is not an error, just an absent overlay — but "absent overlay"
/// is a genuinely different, disclosed degraded mode now, not a silent
/// substitution.
///
/// The window is `n_ctx`: `internal.utility.n_ctx`, `None` when none is
/// declared. Since #2914 this is the only source of the compactor's own
/// window — never a profile's `models[]` entry, which would make the
/// utility model a work model.
///
/// (#3207) With its endpoint ([`crate::target::utility_target_in`]): `Err`
/// when the binding names an endpoint that does not resolve or cannot be
/// used as written, never a fall to LM Studio.
pub(crate) fn resolve_utility_target_internal(config_path: Option<&str>) -> Result<Option<crate::target::UtilityTarget>> {
    let Ok(loaded) = darkmux_profiles::profiles::load_registry(config_path) else { return Ok(None) };
    crate::target::utility_target_in(&loaded.registry)
}

/// (#2905) What `dispatch()` resolves about compaction before the container
/// starts: the args (role override, utility model, primary window applied),
/// the compactor's own declared `n_ctx` (#2914: `internal.utility.n_ctx`),
/// and the utility model binding.
#[derive(Debug)]
struct DispatchCompaction {
    compaction: crate::dispatch::CompactionDispatchArgs,
    compactor_n_ctx: Option<u32>,
    utility_model: Option<String>,
    /// (#3207) The binding on an UNMANAGED endpoint, when it is this
    /// dispatch's compactor: no residency, the bare id, and the runtime's
    /// compactor client pointed at that endpoint. `None` otherwise (no
    /// binding, a managed one, or a caller-pinned compactor).
    unmanaged_compactor: Option<crate::target::UtilityTarget>,
}

/// (#2905) `dispatch()`'s compaction resolution, extracted so a test drives
/// it with the SAME inputs `dispatch()` has (the role and the opts) and the
/// live `role_profiles` binding read from config. ONE role-aware profile
/// resolution feeds the primary's compaction-trigger window, with the same
/// precedence model selection uses: `--profile` > `role_profiles.<role>` >
/// `default_profile`. (#2914) The compactor's own `n_ctx` does NOT come
/// from that profile: it is `internal.utility`'s declaration, the same for
/// every profile, so switching profiles never reloads the utility model.
fn resolve_dispatch_compaction(
    role: &crate::types::Role,
    opts: &crate::dispatch::DispatchOpts,
) -> Result<DispatchCompaction> {
    let mut compaction = opts.compaction.clone();
    compaction.apply_role_override(role);
    // (#3207) The binding with its endpoint: one naming an endpoint that does
    // not resolve fails the dispatch here, naming the id, rather than
    // compacting on LM Studio by a guess.
    let utility = resolve_utility_target_internal(opts.config_path.as_deref())?;
    let utility_model = utility.as_ref().map(|u| u.id.clone());
    compaction.apply_utility_model(utility_model.as_deref());
    // The binding's window applies only when the binding IS the compactor
    // (the common case). A caller that pinned a different compactor on
    // `opts.compaction` gets no window from the binding; the primary's
    // window is then the named fallback, as before.
    let binding_compacts = match (&compaction.compactor_model, &utility) {
        (Some(compactor), Some(u)) => bare_model_key(compactor) == bare_model_key(&u.id),
        _ => false,
    };
    let compactor_n_ctx = utility.as_ref().filter(|_| binding_compacts).and_then(|u| u.n_ctx);
    let unmanaged_compactor = utility.filter(|u| binding_compacts && !u.is_managed());
    let primary_window = resolve_dispatch_windows_with(
        role,
        opts.profile_name.as_deref(),
        role_profile_binding(Some(&role.id), opts.profile_name.as_deref()),
        opts.config_path.as_deref(),
        opts.allow_utility_model,
    )?;
    ensure_context_window(&mut compaction, primary_window);
    Ok(DispatchCompaction { compaction, compactor_n_ctx, utility_model, unmanaged_compactor })
}

/// (#632) Resolve the context window the runtime needs to compute its
/// compaction threshold, from the resolved profile's default model.
/// Delegates the derivation to `CompactionDispatchArgs::from_profile` so the
/// default-model → `n_ctx` rule has a single source of truth. Returns
/// `Ok(None)` when the registry/profile can't be resolved — the same edge
/// cases where model selection fails — and `Err`
/// when the requested (or default) profile is QUARANTINED (#1282): the
/// window must never silently come from a DIFFERENT profile than the one
/// the dispatch names.
///
/// (#2905) `role_id` makes the resolution role-aware, with the SAME
/// precedence model selection uses (`target::resolve_role_aware_profile_with`): an
/// explicit `--profile` wins, then `role_profiles.<role>`, then
/// `default_profile`. Pre-#2905 this read only `--profile` / default, so a
/// role mapped to profile X ran X's model but compacted at the default
/// profile's window. `None` is for a caller with no role in hand (the lab
/// A/B brief sizing, where the workload manifest picks the role later).
// `pub` so the mission-run brief path can size its proportional injected-context
// budget (#1011) from the SAME profile resolver the runtime uses for its
// compaction window. They share the resolver; a profile that declares no
// `context_window` falls back independently on each side (the budget to its own
// default), so they agree whenever the profile actually declares a window.
/// (#2902 review M2) The compaction window a dispatch of `role_id` on
/// `profile_override` RUNS with: the selected model's own `n_ctx`, through
/// the same resolver and the same utility set-aside the dispatch uses.
/// `allow_utility_model` is the lab's benchmark opt-in, as on
/// `DispatchOpts`. A role this binary does not know falls back to the
/// profile-level answer, as [`resolve_context_window_internal`] does.
pub fn dispatch_window(
    role_id: &str,
    profile_override: Option<&str>,
    config_path: Option<&str>,
    allow_utility_model: bool,
) -> Result<Option<u32>> {
    match load_roles().ok().and_then(|roles| roles.into_iter().find(|r| r.id == role_id)) {
        Some(role) => {
            let mapped = role_profile_binding(Some(role_id), profile_override);
            resolve_dispatch_windows_with(&role, profile_override, mapped, config_path, allow_utility_model)
        }
        None => {
            let profile = resolve_active_profile_internal(Some(role_id), profile_override, config_path)?;
            Ok(profile.as_ref().and_then(profile_context_window))
        }
    }
}

/// (#3363) [`dispatch_window`] for a lab dispatch: the role from its pinned
/// inputs (`crate::role_inputs`), as the dispatch itself resolves it, with
/// the lab's utility-model opt-in.
pub fn lab_dispatch_window(
    inputs: &crate::dispatch::LabInputs,
    role_id: &str,
    profile_override: Option<&str>,
    config_path: Option<&str>,
) -> Result<Option<u32>> {
    let role = crate::role_inputs::lab_role(inputs, role_id)?;
    let mapped = role_profile_binding(Some(role_id), profile_override);
    resolve_dispatch_windows_with(&role, profile_override, mapped, config_path, true)
}

pub fn resolve_context_window_internal(
    role_id: Option<&str>,
    profile_override: Option<&str>,
    config_path: Option<&str>,
) -> Result<Option<u32>> {
    // (#2902 step 3) With a role in hand, the window is the SELECTED model's
    // own (`resolve_dispatch_windows_with`), the same one the dispatch runs.
    // A role id this binary does not know keeps the profile-level answer.
    if let Some(role_id) = role_id {
        return dispatch_window(role_id, profile_override, config_path, false);
    }
    let profile = resolve_active_profile_internal(role_id, profile_override, config_path)?;
    Ok(profile.as_ref().and_then(profile_context_window))
}

/// (#1616) The registry-resolution half of `resolve_context_window_internal`,
/// extracted so the dispatch path can read the SAME resolved profile's
/// `models[]` for a DIFFERENT model's `n_ctx` (the compactor's) without
/// resolving twice. Owned `Profile` (not a borrow of `loaded`) since `loaded`
/// doesn't outlive this call. Impure wrapper over
/// [`resolve_active_profile_with`]: supplies the live `role_profiles` binding.
fn resolve_active_profile_internal(
    role_id: Option<&str>,
    profile_override: Option<&str>,
    config_path: Option<&str>,
) -> Result<Option<darkmux_types::Profile>> {
    let mapped = role_profile_binding(role_id, profile_override);
    resolve_active_profile_with(role_id, profile_override, mapped, config_path)
}

/// (#2905) Pure-binding core of [`resolve_active_profile_internal`]: the
/// `role_profiles` binding is supplied (`mapped`) rather than read live, so
/// the mapped arm is unit-testable (`config_access` is hard-empty under test
/// builds, #811). Precedence is `resolve_role_aware_profile_with`'s own — the
/// function model selection chains through — so the window and the model can
/// only come from different profiles if the registry changes mid-dispatch.
fn resolve_active_profile_with(
    role_id: Option<&str>,
    profile_override: Option<&str>,
    mapped: Option<String>,
    config_path: Option<&str>,
) -> Result<Option<darkmux_types::Profile>> {
    let Ok(loaded) = darkmux_profiles::profiles::load_registry(config_path) else {
        return Ok(None);
    };
    // (#1282) Quarantine-aware, mirroring `resolve_dispatch_model_internal`:
    // a quarantined requested profile hard-fails instead of taking the
    // #1054 default fallback below.
    if let Some(req) = profile_override {
        if let Some(msg) = loaded.registry.quarantine_error_for(req) {
            bail!(msg);
        }
    }
    // (#1054) Same graceful resolution as model selection — a requested profile
    // undefined here falls back to default_profile. (#2905) Through the SAME
    // role-aware core model selection uses, so the context window comes from
    // the same profile the model does, `role_profiles` mapping included.
    let resolved = resolve_role_aware_profile_with(
        role_id.unwrap_or_default(),
        profile_override,
        mapped,
        &loaded.registry,
    )?;
    let Some((_active_name, profile)) = resolved else {
        // (#1282) A quarantined `default_profile` hard-fails rather than
        // reporting "no window" for a profile that IS in the file, broken.
        if let Some(default_name) = loaded.registry.default_profile.as_deref() {
            if let Some(msg) = loaded.registry.quarantine_error_for(default_name) {
                bail!(msg);
            }
        }
        return Ok(None);
    };
    Ok(Some(profile.clone()))
}

/// (#632) The compaction-trigger window of a resolved profile: its default
/// model's declared `n_ctx` (`dispatch::profile_default_window`). Only for a
/// caller with no role, or a profile with no selectable model.
fn profile_context_window(profile: &darkmux_types::Profile) -> Option<u32> {
    crate::dispatch::profile_default_window(profile)
}

// (#2914) `profile_model_n_ctx` — the #1616 lookup of the compactor's `n_ctx`
// by id in the resolved profile's `models[]` — is gone. The compactor's own
// window is `internal.utility.n_ctx` (`resolve_utility_target_internal`); a
// profile entry for the utility model is a leftover `darkmux doctor` flags,
// never a source.

/// (#2905, #2902 step 3) The dispatch's compaction-trigger window from the
/// ONE resolver: the SELECTED model's own declared `n_ctx`
/// (`Target::n_ctx`). Before #2902 this was the profile's DEFAULT model's
/// window even when `select_model` picked another model from the same
/// profile, so a multi-model profile compacted the selected model at the
/// wrong window. It also cannot come from `default_profile` while the model
/// came from a `role_profiles` mapping (#2905). Takes the binding explicitly
/// (`mapped`) so a test can drive the mapped arm.
///
/// When a profile resolves but no model is selectable (the dispatch itself
/// then fails), the profile's default model's window is kept. A registry that does not load is `Ok(None)`.
fn resolve_dispatch_windows_with(
    role: &crate::types::Role,
    profile_override: Option<&str>,
    mapped: Option<String>,
    config_path: Option<&str>,
    allow_utility_model: bool,
) -> Result<Option<u32>> {
    let Ok(loaded) = darkmux_profiles::profiles::load_registry(config_path) else {
        return Ok(None);
    };
    Ok(match crate::target::resolve_in(&loaded.registry, role, profile_override, mapped, allow_utility_model)? {
        crate::target::Resolution::Target(t) => t.n_ctx(),
        crate::target::Resolution::NoModel { profile, .. } => profile_context_window(&profile),
        crate::target::Resolution::NoProfile => None,
    })
}

/// (#1616) Pick the window the compactor loads at: its OWN declared `n_ctx`
/// when the active profile has an entry for it, else the primary's
/// `context_window` as a NAMED fallback (`used_fallback` tells the caller to
/// say so in the load message — operator sovereignty, #44, never a silent
/// substitution). Pure so the precedence itself is unit-testable without a
/// live registry.
/// (#2808 round-2 merge gate) Resolve the compactor's window AND record it on
/// the dispatch args, as one testable step.
///
/// The assignment used to sit inline in `dispatch_via_internal`'s residency
/// block, which needs a live LMStudio and a real profile to reach — so no test
/// observed it, and a source-sweep guard had to stand in. That guard asserted
/// the SPELLING of the assignment's right-hand side, which a realistic
/// regression walks straight past: rewriting what FEEDS `load_window` (the
/// shape #1616 originally had) left the sweep and all 1,929 crate tests green
/// while reverting #2808 and #1616 together.
///
/// So the three lines became a function over data. `#2536`'s own blocker note,
/// eight lines below the call site, says this is the fix the last defect in
/// this exact function needed; this applies it rather than quoting it.
fn apply_compactor_window(
    compaction: &mut crate::dispatch::CompactionDispatchArgs,
    compactor_n_ctx: Option<u32>,
) -> (Option<u32>, bool) {
    let (load_window, used_fallback) =
        resolve_compactor_load_window(compactor_n_ctx, compaction.context_window);
    compaction.compactor_context_window = load_window;
    (load_window, used_fallback)
}

fn resolve_compactor_load_window(
    compactor_n_ctx: Option<u32>,
    primary_context_window: Option<u32>,
) -> (Option<u32>, bool) {
    match compactor_n_ctx {
        Some(n) => (Some(n), false),
        None => (primary_context_window, true),
    }
}

/// (#632) Guard that the runtime always receives a context window. Some
/// dispatch paths (bare `dispatch`, the lab `prompt` provider) build a
/// `default()` `CompactionDispatchArgs` with `context_window: None`, but the
/// runtime has no built-in default and hard-errors without one. Fill it from
/// the profile-derived `fallback`; a path that already set a window (e.g. the
/// coding-task provider via `from_profile`) is left untouched. Pure so the
/// guard rule is unit-testable without resolving a registry or spawning a
/// container.
fn ensure_context_window(
    compaction: &mut crate::dispatch::CompactionDispatchArgs,
    fallback: Option<u32>,
) {
    if compaction.context_window.is_none() {
        compaction.context_window = fallback;
    }
}

// (#1280) `utility_preflight_warning` (the #590 warn-only preflight) was
// retired: the utility/compactor model is now ENSURED resident at its declared
// context (namespaced) via `ensure_model_loaded_at_ctx` at dispatch start, the
// same guard the dispatch model gets — not merely warned about.

/// (#1280) Build the utility/compactor model's residency spec (the compaction
/// CONTEXT WINDOW is its required `n_ctx` — a compaction payload is sized to
/// that window, so the model must be loaded at least that large). Pure; the
/// wiring's unit-test seam.
pub(crate) fn utility_residency_pm(util_id: &str, context_window: u32) -> darkmux_types::ProfileModel {
    darkmux_types::ProfileModel {
        id: util_id.to_string(),
        n_ctx: Some(context_window),
        ..Default::default()
    }
}

/// (#1280) Ensure the utility/compactor model is resident at the compaction
/// context window via `load` (production: `ensure_model_loaded_at_ctx`, which
/// loads under the `darkmux:` namespace with the bounded #1139 machinery).
/// Returns `Some(warning)` on a load failure. `None` when there is no
/// compactor, no window, or the load succeeded. Pure over the injected `load`
/// so the contract is unit-testable without LMStudio.
///
/// **This function warns rather than aborting, but since #2536 that no longer
/// means the dispatch degrades gracefully.** Pre-#2536 the wire carried a bare
/// model key, so a failed load left compaction to JIT-load a copy at
/// LMStudio's own default context — degraded (truncated summaries) but
/// completing, which is what "WARN, never abort" bought. The wire now carries
/// the darkmux IDENTIFIER (`apply_compactor_residency`), which exists only
/// while our instance is resident: after a failed load LMStudio answers with a
/// hard 400 rather than loading anything, and the runtime propagates a
/// compaction failure (`compaction::compact(..)?` in
/// `runtime/src/loop_runner.rs`) — so the dispatch DIES at its first
/// compaction, hours in, on exactly the long runs compaction exists to save.
/// That is #2240's disclosed loud-over-silent trade inherited here, with one
/// difference worth naming: #2240's version fails BEFORE the dispatch starts,
/// this one fails mid-run. The warning below is therefore an
/// early-abort-worthy signal, not a footnote; whether it should abort here
/// instead is a live question, not a settled design.
///
/// A load refused for memory (`busy`, `memory_in_use`, `wont_fit`) is the
/// one failure that is not a warning: it is returned, code and all, and the
/// dispatch ends before its container starts rather than at its first
/// compaction.
fn ensure_utility_resident(
    compactor_model: Option<&str>,
    context_window: Option<u32>,
    load: impl Fn(&darkmux_types::ProfileModel) -> Result<()>,
) -> Result<Option<String>> {
    let (Some(util_id), Some(window)) = (compactor_model, context_window) else { return Ok(None) };
    let util_pm = utility_residency_pm(util_id, window);
    match load(&util_pm) {
        Ok(()) => Ok(None),
        Err(e) if refused_for_memory(&e) => Err(e),
        Err(e) => Ok(Some(format!(
            "darkmux dispatch: WARNING — utility/compactor model `{util_id}` could not be \
             ensured resident at n_ctx={window}: {e:#}. This dispatch still starts, but \
             compaction now addresses `{}` — darkmux's own instance, which this failed \
             load did not create — so the FIRST compaction will fail and end the run. \
             Fix the load (RAM, model id, LMStudio) before starting a long dispatch. \
             (#1280/#2536)",
            compactor_wire_model_id(util_id)
        ))),
    }
}

/// A load darkmux refused for memory, by its code: retrying later can help,
/// starting the run without the model cannot.
fn refused_for_memory(e: &anyhow::Error) -> bool {
    use darkmux_types::client_code::ClientCode;
    let code = crate::engine_dispatch::refusal_code(e);
    [ClientCode::Busy, ClientCode::MemoryInUse, ClientCode::WontFit].iter().any(|c| code == Some(c.as_str()))
}

/// (#2536) The wire `--compactor-model` id for a compactor darkmux actually
/// ensured resident: the SAME darkmux-namespaced identifier `utility_
/// residency_pm` / `ensure_model_loaded_at_ctx` load it under — the
/// compactor's own instance of the split #2240 closed for the main dispatch
/// model.
///
/// `internal.utility` accepts either spelling (#1615: a bare LMStudio key OR
/// an already-namespaced `darkmux:<key>` identifier). `bare_model_key` strips
/// a leading `darkmux:` if present before `namespaced_identifier` re-applies
/// it, so both spellings converge on the identical wire id here — the same
/// normalize-once shape `ensure_model_resident` and `resolve_compactor_n_ctx_
/// internal` already apply to this same value.
///
/// Unlike `managed_wire_model` (the main dispatch model's sibling), there
/// is no `profile.models[]` entry consulted for an explicit `identifier`
/// opt-out: `utility_residency_pm` synthesizes the compactor's `ProfileModel`
/// fresh with `identifier: None`, so the LOAD itself never honors one either
/// — this mirrors that exactly rather than widening it. The two computations
/// therefore AGREE on a bare key with no opt-out and DIVERGE the moment a
/// profile entry names one; `wire_model_id_computations_agree_without_an_
/// identifier_opt_out_and_diverge_with_one` pins both halves. Collapsing them
/// into one shared helper is #2537's concern, not this fix's.
///
/// (#2571) This function closes the shape where `internal.utility` IS
/// bound. When it is UNSET the host skips the residency block entirely and
/// leaves `compaction.compactor_model` as `None` — the container then
/// receives no `--compactor-model` flag at all
/// (`apply_compaction_flags`'s `if let Some(model) = &compaction.
/// compactor_model`). Pre-#2571 the RUNTIME independently filled that gap
/// with its own hardcoded `DEFAULT_COMPACTOR_MODEL` fallback, addressing a
/// darkmux instance nothing on the host ever loaded — the #2571 fix is
/// entirely on the runtime side (`runtime/src/compaction.rs`:
/// `CompactionConfig.compactor_model` is `Option<String>` now, and
/// `needs_compaction` refuses whenever it's `None`), so the host's own
/// behavior here — correctly reporting "nothing loaded" by omitting the
/// flag — needed no change at all. Host and runtime now agree by
/// construction: no flag in, no compaction attempted.
pub(crate) fn compactor_wire_model_id(compactor_id: &str) -> String {
    darkmux_gestalt::namespaced_identifier(bare_model_key(compactor_id), None)
}

/// (#3074) Resolve the compactor model's context window and residency, or
/// refuse compaction if no context window could be resolved.
///
/// Pre-#3074, when neither the compactor binding nor the primary model declared
/// an `n_ctx`, `apply_compactor_residency` was skipped, leaving
/// `compaction.compactor_model` as a bare key. The runtime would accept an
/// absolute `--compact-threshold-tokens`, causing LM Studio to JIT-load the
/// compactor at default context.
///
/// Here, if no window resolves, compaction is refused for this dispatch by
/// clearing `compaction.compactor_model` to `None` and emitting a loud warning.
/// No bare key is ever posted on the container CLI or wire.
pub(crate) fn apply_compactor_setup(
    compaction: &mut crate::dispatch::CompactionDispatchArgs,
    compactor_id: &str,
    load_window: Option<u32>,
    used_fallback: bool,
    ensure_resident: impl Fn(&darkmux_types::ProfileModel, WindowSource) -> Result<()>,
) -> Result<Option<String>> {
    if let Some(window) = load_window {
        if used_fallback {
            eprintln!(
                "darkmux dispatch: compactor `{compactor_id}` declares no `n_ctx` in \
                 `internal.utility`; loading it at the primary model's context window \
                 ({window}) as a fallback. Declare it once, for every profile: \
                 `\"internal\": {{ \"utility\": {{ \"id\": \"{compactor_id}\", \"n_ctx\": N }} }}` \
                 in ~/.darkmux/profiles.json. (#1616, #2914)"
            );
        }
        let source = if used_fallback {
            WindowSource::UtilityFallback
        } else {
            WindowSource::UtilityBinding
        };
        let warning = apply_compactor_residency(
            compaction,
            compactor_id,
            window,
            |pm| ensure_resident(pm, source),
        )?;
        if let Some(w) = &warning {
            eprintln!("{w}");
        }
        Ok(warning)
    } else {
        compaction.compactor_model = None;
        let warning = format!(
            "darkmux dispatch: compactor `{compactor_id}` has no resolved context window \
             (neither `internal.utility.n_ctx` nor primary model context window is set); \
             refusing compaction for this dispatch. Declare `n_ctx` in ~/.darkmux/profiles.json. (#1616, #2914, #3074)"
        );
        eprintln!("{warning}");
        Ok(Some(warning))
    }
}

/// (#2536) Ensure the compactor is resident AND write the wire id it was made
/// resident under onto `compaction.compactor_model` — the field that becomes
/// the container's `--compactor-model` flag and then the `model` field of the
/// compactor's own chat-completions request (`runtime/src/compaction.rs`).
///
/// The ensure and the WRITE are one function on purpose (#2536 review, blocker
/// 1): a variant that only returned the id left the single assignment at the
/// call site untested, so deleting it restored the bug with a green suite.
/// Everything the call site still has to do is print the returned warning.
///
/// Both parameters are non-optional. Its caller, `apply_compactor_setup`,
/// only calls it once a compactor is configured and a window resolved, so an
/// "ensured nothing, namespace nothing" arm inside here would be unreachable
/// (#2536 review, finding 2). When no window resolves, `apply_compactor_setup`
/// does not call this: it clears `compaction.compactor_model` to `None` and
/// compaction is refused for the dispatch (#3074).
///
/// A load FAILURE still writes the namespaced id (alongside the warning): the
/// load was attempted under that identifier, and addressing a bare key instead
/// would silently JIT-load at the wrong context (the #1135 ghost). See
/// `ensure_utility_resident`'s doc for what that failure now costs — since
/// this change the run dies at its first compaction rather than degrading.
fn apply_compactor_residency(
    compaction: &mut crate::dispatch::CompactionDispatchArgs,
    compactor_id: &str,
    context_window: u32,
    ensure_resident: impl Fn(&darkmux_types::ProfileModel) -> Result<()>,
) -> Result<Option<String>> {
    let warning =
        ensure_utility_resident(Some(compactor_id), Some(context_window), ensure_resident)?;
    compaction.compactor_model = Some(compactor_wire_model_id(compactor_id));
    Ok(warning)
}

/// (#3207) `dispatch()`'s setup of a compactor on an UNMANAGED utility
/// endpoint: [`apply_unmanaged_compactor`] with the endpoint's chat URL as
/// the container reaches it, then the endpoint's auth header when compaction
/// is on (`None` when it was refused, or the endpoint declares no auth).
fn prepare_unmanaged_compactor(
    compaction: &mut crate::dispatch::CompactionDispatchArgs,
    utility: &crate::target::UtilityTarget,
    kind: darkmux_sandbox::BackendKind,
) -> Result<Option<(String, String)>> {
    let compactor_id = compaction.compactor_model.clone().unwrap_or_default();
    let chat_url = url_for(&utility.chat_url, kind);
    match apply_unmanaged_compactor(compaction, &compactor_id, utility, chat_url) {
        Some(_refused) => Ok(None),
        None => remote_auth_header(&utility.endpoint),
    }
}

/// (#3207) The compactor on an UNMANAGED utility endpoint: the window the
/// runtime bounds a compaction payload by (the binding's declared `n_ctx`,
/// else the primary's, disclosed), the BARE id on the wire (contract 4:
/// darkmux owns no instance there), and the runtime's compactor client
/// pointed at the endpoint (`chat_url`, as the container reaches it) in the
/// endpoint's dialect. Nothing is loaded, so nothing can fail to load. With
/// no window at all, compaction is refused for the dispatch exactly as on
/// the managed arm (#3074), and the refusal is returned.
fn apply_unmanaged_compactor(
    compaction: &mut crate::dispatch::CompactionDispatchArgs,
    compactor_id: &str,
    utility: &crate::target::UtilityTarget,
    chat_url: String,
) -> Option<String> {
    let (window, used_fallback) = apply_compactor_window(compaction, utility.n_ctx);
    let Some(window) = window else {
        compaction.compactor_model = None;
        let warning = format!(
            "darkmux dispatch: compactor `{compactor_id}` has no resolved context window \
             (neither `internal.utility.n_ctx` nor primary model context window is set); \
             refusing compaction for this dispatch. Declare `n_ctx` in ~/.darkmux/profiles.json. (#3074, #3207)"
        );
        eprintln!("{warning}");
        return Some(warning);
    };
    if used_fallback {
        eprintln!(
            "darkmux dispatch: compactor `{compactor_id}` declares no `n_ctx` in `internal.utility`; \
             bounding its compaction payload by the primary model's context window ({window}) as a \
             fallback. Declare the window its endpoint serves: \
             `\"internal\": {{ \"utility\": {{ \"id\": \"{compactor_id}\", \"n_ctx\": N, ... }} }}`. (#3207)"
        );
    }
    compaction.compactor_model = Some(utility.wire_model());
    compaction.compactor_chat_url = Some(chat_url);
    compaction.compactor_dialect = Some(utility.dialect);
    None
}

/// (#408) Whether a selected-vs-loaded model mismatch should be fatal.
///
/// Opt-in via `DARKMUX_STRICT_SELECTION` (truthy: `1` / `true` / `yes` /
/// `on`, case-insensitive). Default off keeps back-compat: a mismatch
/// warns but proceeds, since LMStudio may JIT-load the selected model and
/// the operator owns loaded state (operator-sovereignty). Strict mode is
/// the methodology-grade setting — in lab / CI runs where dispatching
/// against the wrong model contaminates downstream measurement claims
/// (#408), the mismatch should hard-fail rather than silently route.
fn strict_selection_enabled() -> bool {
    // env(DARKMUX_STRICT_SELECTION) truthy > config.runtime.strict_selection >
    // false (#661 Slice 4).
    darkmux_types::config_access::strict_selection()
}

/// (#450 review note) Return the list of currently-LOADED LMStudio
/// model identifiers — both `modelKey` (bare, what profiles reference)
/// and `identifier` (namespaced, what darkmux-loaded models surface as).
///
/// Uses `lms ps --json` because LMStudio's `/v1/models` endpoint
/// returns the full CATALOG (including unloaded models), not the
/// loaded set — so `/v1/models` would silently match any catalogued
/// model and defeat the cross-check.
///
/// Returns `Err` on probe failure (caller treats as "can't validate"
/// and proceeds without the warning). The function intentionally
/// returns BOTH modelKey and identifier so a profile that names
/// either form (`qwen3.6-35b-a3b-turboquant-mlx` OR
/// `darkmux:qwen3.6-35b-a3b-turboquant-mlx`) can match correctly.
/// (#1135) Ensure the dispatch's selected profile model is resident in
/// LMStudio AT the profile's declared `n_ctx` before the dispatch runs.
///
/// Pre-#1135 the dispatch sent chat-completions to a model id and let LMStudio
/// JIT-load it at the MODEL default context (e.g. 4096 on devstral) — silently
/// truncating large inputs (a pr-review diff overflows 4096 → garbage review,
/// with no error; a tiny smoke message fits 4096 so the defect hides). Here
/// darkmux loads it at the declared context:
///   - already resident at `>= n_ctx` → reuse (no churn, even if user-loaded);
///   - resident at a SMALLER context → unload + reload at `n_ctx` (standing
///     unload/load authority for dispatch correctness, #408 / the
///     model-unload-load-authority operator note);
///   - not resident → load at `n_ctx` under the `darkmux:<id>` namespace.
///
/// A load failure (insufficient RAM / LMStudio load timeout) returns a clear,
/// operator-actionable error rather than degrading silently to the default —
/// the early-detection half of #1139 (the fallback/eviction half is #1139/#1140).
/// (#1609) Is this resident a legitimate unload/reload target for `want`?
///
/// BOTH conditions, and the second is the one that was missing: the resident
/// must serve the model we want AND be one darkmux owns. `lms ps` reports a
/// darkmux load as `identifier=darkmux:foo, modelKey=foo` and a hand-loaded
/// one as `identifier=foo, modelKey=foo`, so a model-key-only match selects
/// the operator's copy just as readily as ours — and the caller unloads what
/// it selects.
///
/// Extracted as a free function so the namespace guarantee is TESTABLE without
/// a live `lms`. The contract it enforces (#1274) is absolute, and an absolute
/// contract defended only by a line of prose inside a match arm is how this
/// broke in the first place.
/// (#1617 review) Ownership is "the identifier THIS PROFILE declares", not
/// "starts with `darkmux:`". The namespace is the DEFAULT spelling of that
/// declaration, not the whole of it: `ProfileModel.identifier` is a documented
/// opt-out (see `darkmux_gestalt::namespaced_identifier`, and the namespace
/// convention's "Pass-through explicit overrides" rule), and a profile using it
/// loads under a bare name that `is_darkmux_owned` rejects.
///
/// The first shape of this guard tested the prefix alone, which quietly broke
/// that opt-out: a profile declaring `identifier: "myid"` loaded once as
/// `myid`, then FAILED its own ownership check on every later dispatch —
/// darkmux printed the "which darkmux does not own and will not unload" notice
/// about its own load and re-loaded under a name already taken.
///
/// Comparing against the minted identifier recognizes both forms and still
/// excludes a hand-loaded bare copy, because a resident darkmux did not load
/// cannot carry the identifier this profile would have minted. The rule is
/// [`darkmux_gestalt::is_own_instance`], the planner's own: the default
/// `darkmux:<id>` identifier names the instance by itself (a variant or path
/// id is listed under a key other than its id), and an explicit identifier
/// also needs the listed key, so one left in place after the `id` changed
/// never reuses the old model's load.
pub(crate) fn is_reloadable_target(
    resident_model: &str,
    resident_identifier: &str,
    want: &str,
    want_identifier: Option<&str>,
) -> bool {
    let identifier = darkmux_gestalt::namespaced_identifier(want, want_identifier);
    darkmux_gestalt::is_own_instance(resident_identifier, resident_model, want, &identifier)
}

/// What the dispatch residency preflight does about the resident set for one
/// profile model. The single owner of that rule: [`ensure_model_resident_from`]
/// acts on it and the lab's pre-run warning reports it, so the two cannot
/// disagree (#2985 tracks unifying it with the gestalt planner's rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightDecision {
    /// The identifier this profile would mint is resident with enough context.
    Reuse { identifier: String, resident_ctx: u64 },
    /// That identifier is resident but its context is insufficient (an
    /// unreported context of 0 included): unload it, then load.
    Reload { stale_identifier: String, stale_ctx: u64 },
    /// Nothing darkmux may reuse is resident: load a new instance. Carries the
    /// identifier of a foreign (not darkmux-loaded) copy of the same weights
    /// when one is resident, which darkmux loads beside and never touches.
    LoadFresh { foreign_identifier: Option<String> },
}

/// Decide what the preflight does for `model_id` (a key or a `darkmux:`
/// identifier, normalized per #1615) wanting `n_ctx`, given `loaded`.
/// Only the exact identifier [`is_reloadable_target`] recognizes is ever reused
/// or reloaded, because the wire `model` is that identifier (#2240).
pub fn decide_preflight(
    model_id: &str,
    want_identifier: Option<&str>,
    n_ctx: u32,
    loaded: &[darkmux_types::LoadedModel],
) -> PreflightDecision {
    let model_key = bare_model_key(model_id);
    match loaded
        .iter()
        .find(|m| is_reloadable_target(&m.model, &m.identifier, model_key, want_identifier))
    {
        Some(m) if darkmux_gestalt::ctx_sufficient(m.context, n_ctx) => {
            PreflightDecision::Reuse { identifier: m.identifier.clone(), resident_ctx: m.context }
        }
        Some(m) => PreflightDecision::Reload {
            stale_identifier: m.identifier.clone(),
            stale_ctx: m.context,
        },
        None => PreflightDecision::LoadFresh {
            foreign_identifier: loaded
                .iter()
                .find(|m| m.model == model_key)
                .map(|m| m.identifier.clone()),
        },
    }
}

// The loadable model key is `darkmux_gestalt::bare_model_key` (#1615): the
// namespace is a load-time decoration, never part of the key. One definition.
use darkmux_gestalt::bare_model_key;

/// (#2318) Serializes the residency preflight's check-then-load window inside
/// this process.
///
/// The preflight is a classic check-then-act: read `lms ps`, decide the model
/// is absent, then `lms load` it. A mission phase that runs sibling steps
/// CONCURRENTLY (the wave scheduler) runs one preflight per sibling on its own
/// worker thread, so every sibling can read the same "absent" answer before any
/// of them has finished loading. They then all mint the SAME
/// `darkmux:<model-key>` identifier and all call `lms load`; LMStudio admits
/// the first and refuses the rest with "A model with identifier … already
/// exists", which surfaced as five of six steps failing before dispatch while
/// the sixth ran fine (mission `crawl-followon-1788459820-486c3d`).
///
/// One process-wide lock is the right grain: `lms load` is serialized by
/// LMStudio anyway, and holding it across check+load means the losers re-read
/// residency AFTER the winner's load has landed and take the reuse arm. It does
/// NOT cover two darkmux processes racing each other — that is what the
/// already-resident recovery below the load is for.
static RESIDENCY_PREFLIGHT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// (#2318) Does this `lms load` failure detail mean the identifier we tried to
/// mint is ALREADY resident?
///
/// The real refusal, verbatim from the failing run:
/// `Error: A model with identifier darkmux:qwen/qwen3.8-27b already exists.`
///
/// A refusal of that shape is not a load failure at all — it is proof that the
/// thing we wanted resident IS resident. Pure and case-insensitive so the
/// classification is unit-testable without a live `lms`.
pub(crate) fn identifier_already_resident(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("identifier") && detail.contains("already exists")
}

pub(crate) fn ensure_model_loaded_at_ctx(pm: &darkmux_types::ProfileModel) -> Result<PreflightHold> {
    ensure_model_loaded_at_ctx_from(pm, WindowSource::Profile)
}

/// The lease on a model a preflight just loaded (`None` when it reused one
/// already resident): the caller keeps it until the dispatch that runs on
/// the model holds it with its own ([`crate::lms_room::hold_dispatch_models`]),
/// so the model never reads as idle in between.
pub(crate) type PreflightHold = Option<darkmux_types::residency_lease::LeaseGuard>;

/// (#2914 review, C5) Where the `n_ctx` a residency load is asked for came
/// from, so the load message can say so: a work model's window is its
/// profile entry's; the utility model's is the `internal.utility` binding,
/// or the named fallback when the binding declares none. Wording only; the
/// load itself is identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSource {
    Profile,
    UtilityBinding,
    UtilityFallback,
}

impl WindowSource {
    fn describe(self) -> &'static str {
        match self {
            WindowSource::Profile => "the profile's declared context",
            WindowSource::UtilityBinding => "the `internal.utility` binding's declared context",
            WindowSource::UtilityFallback => "the fallback window, since `internal.utility` declares none",
        }
    }
}

/// The one line printed before a fresh residency load. Pure, so the wording
/// per [`WindowSource`] is pinned by a test.
pub(crate) fn loading_message(model_key: &str, n_ctx: u32, source: WindowSource) -> String {
    format!(
        "darkmux dispatch: loading `{model_key}` at n_ctx={n_ctx} ({}) before dispatch. (#1135)",
        source.describe()
    )
}

/// (#316, ENGINES.md open question 5) A model sent to this machine's default
/// engine when that engine loads whatever a request names (`mlx_lm.server`
/// holds one model and switches to the one asked for): the operator is told
/// once per dispatch that this dispatch may replace the model the engine
/// holds. Decided from the engine's declared capabilities, never its name,
/// and said only when the engine could be holding another model (#3283).
fn engine_switch_notice(model: &darkmux_types::ProfileModel) -> Option<String> {
    let endpoint_id = model.endpoint.as_ref()?.named_id()?;
    let default_engine = darkmux_types::config_access::default_engine();
    if default_engine.trim() != endpoint_id {
        return None;
    }
    let local = engine::local();
    let loading = local.capabilities().loading;
    if loading != engine::Loading::Unknown {
        return None;
    }
    switch_notice_for(endpoint_id, loading, models_it_could_hold(local.as_ref()).as_deref(), &model.id)
}

/// Every model `engine` could be holding, or `None` when it can't say. An
/// engine that reports residency names what it holds. One that only lists
/// models (`mlx_lm.server`: its Hugging Face cache plus the model it was
/// started with, never which one it holds) can hold only a model it lists.
fn models_it_could_hold(engine: &dyn engine::Engine) -> Option<Vec<String>> {
    match engine.capabilities().residency {
        engine::Residency::Reported => engine.resident_ids().ok(),
        engine::Residency::NotReported => engine.catalog().ok().map(|c| c.into_iter().map(|m| m.model_key).collect()),
    }
}

/// The decision and wording of [`engine_switch_notice`], pure. Said when the
/// engine loads on request and could be holding a model other than
/// `model_id`, or can't say what it holds (`could_hold` is `None`).
fn switch_notice_for(engine_id: &str, loading: engine::Loading, could_hold: Option<&[String]>, model_id: &str) -> Option<String> {
    let holds_only_this = could_hold.is_some_and(|ids| ids.iter().all(|id| id == model_id));
    (loading == engine::Loading::Unknown && !holds_only_this).then(|| {
        format!(
            "darkmux dispatch: `{engine_id}` loads the model a request names; this dispatch sends `{model_id}`, \
             which may replace the model it holds. (#316)"
        )
    })
}

/// [`ensure_model_loaded_at_ctx`] with the window's source named in the
/// load messages (#2914 review, C5).
///
/// (#3514) Its loads follow the residency protocol (lock, reservation),
/// and a stale reload never unloads an instance a running dispatch holds.
/// Each load makes a wave's memory decision first
/// ([`crate::lms_room::load_reserved`]): it stops darkmux's idle engine
/// servers and unloads its idle LM Studio loads to make room, or is refused
/// `wont_fit`, `busy` or `memory_in_use`.
pub(crate) fn ensure_model_loaded_at_ctx_from(pm: &darkmux_types::ProfileModel, source: WindowSource) -> Result<PreflightHold> {
    let hold = preflight_load(pm, source, &crate::lms_room::ThisPreflight)?;
    // (#3578) A resident model is no use while LM Studio's local server is
    // off: when LM Studio reports it off on this machine, start it, as
    // darkmux starts the engine servers it manages. No report (a stand-in
    // `lms`) starts nothing. One process starts it once (the check holds
    // its own lock); a start that fails refuses the dispatch.
    let port = darkmux_types::endpoint::url_port(&darkmux_types::config_access::lmstudio_url());
    lmstudio_server_for_dispatch(engine::ensure_lmstudio_server(), port, &mut |r| {
        let _ = darkmux_flow::record(r);
    })?;
    Ok(hold)
}

/// (#3578) What a dispatch does with the LM Studio server check's outcome:
/// a start is said on stderr and recorded (`machine.engine_server.start`);
/// a start that failed is recorded at error level
/// (`machine.engine_server.error`) and refuses the dispatch
/// `engine_unavailable`, naming the command to run, so it never goes on to
/// a refused connection.
pub(crate) fn lmstudio_server_for_dispatch(
    outcome: std::result::Result<engine::ServerStart, engine::ServerStartFailed>,
    port: Option<u16>,
    sink: &mut dyn FnMut(darkmux_flow::FlowRecord),
) -> Result<()> {
    use darkmux_flow::{payload::EngineServerPayload, Level, Payload};
    let payload = |command: String, elapsed_ms, error| EngineServerPayload {
        engine: darkmux_types::default_engine::LMSTUDIO.to_string(),
        port,
        command,
        elapsed_ms,
        error,
    };
    match outcome {
        Ok(engine::ServerStart::NotNeeded) => Ok(()),
        Ok(engine::ServerStart::Started { command, elapsed_ms }) => {
            eprintln!("darkmux dispatch: started LM Studio's local server (`{command}`). (#3578)");
            sink(machine_record(Level::Info, Payload::MachineEngineServerStart(payload(command, Some(elapsed_ms), None))));
            Ok(())
        }
        Err(failed) => {
            let p = payload(failed.command.clone(), None, Some(failed.detail.clone()));
            sink(machine_record(Level::Error, Payload::MachineEngineServerError(p)));
            Err(crate::engine_dispatch::refuse(darkmux_types::client_code::ClientCode::EngineUnavailable, failed.to_string()).into())
        }
    }
}

/// A record of this machine's state: no session, no execution.
fn machine_record(level: darkmux_flow::Level, payload: darkmux_flow::Payload) -> darkmux_flow::FlowRecord {
    darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level,
        category: darkmux_flow::Category::Machinery,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action: payload.action(),
        handle: "darkmux".to_string(),
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: None,
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: Some(payload),
    }
}

/// [`ensure_model_loaded_at_ctx_from`] against `gate`'s LM Studio and
/// machine, so a test drives the preflight exactly as a dispatch does.
pub(crate) fn preflight_load(pm: &darkmux_types::ProfileModel, source: WindowSource, gate: &dyn crate::lms_room::Preflight) -> Result<PreflightHold> {
    let hold = std::cell::RefCell::new(None);
    ensure_model_resident_from(
        pm,
        source,
        &|| gate.loaded(),
        &|identifier| crate::lms_room::unload_for_reload(gate, identifier),
        &|model_key, identifier, n_ctx| {
            let lease = crate::lms_room::load_reserved(gate, model_key, identifier, n_ctx, &|k, id, ctx| gate.load(k, id, ctx))?;
            *hold.borrow_mut() = Some(lease);
            Ok(())
        },
        &|model_key| gate.host().and_then(|mut host| host.context_limit(model_key)),
    )?;
    Ok(hold.into_inner())
}

/// (#1135/#2318) The residency preflight, pure over its host effects so the
/// concurrency + recovery contracts are unit-testable without LMStudio.
/// (#2914 review, C5) Test-facing shorthand for [`ensure_model_resident_from`]
/// with the profile as the window's source; production callers name theirs.
#[cfg(test)]
fn ensure_model_resident(
    pm: &darkmux_types::ProfileModel,
    list: &dyn Fn() -> Vec<darkmux_types::LoadedModel>,
    unload: &dyn Fn(&str) -> Result<()>,
    load: &dyn Fn(&str, &str, u32) -> Result<()>,
) -> Result<()> {
    ensure_model_resident_from(pm, WindowSource::Profile, list, unload, load, &|_| None)
}

/// (#3083) Unload the stale instance a reload replaces. It can vanish between
/// `lms ps` and the unload; that is the end state the reload wants, so a
/// not-resident answer is success and the caller goes on to load.
fn unload_stale_for_reload(
    unload: &dyn Fn(&str) -> Result<()>,
    stale_identifier: &str,
    n_ctx: u32,
) -> Result<()> {
    match unload(stale_identifier) {
        Err(e) if engine::is_not_resident(&e) => Ok(()),
        other => other.with_context(|| {
            format!("unloading `{stale_identifier}` to reload at n_ctx={n_ctx}")
        }),
    }
}

/// `limit` is the model's maximum context as the engine's catalog states it
/// (`ModelHost::context_limit`), read only when the preflight would load.
fn ensure_model_resident_from(
    pm: &darkmux_types::ProfileModel,
    source: WindowSource,
    list: &dyn Fn() -> Vec<darkmux_types::LoadedModel>,
    unload: &dyn Fn(&str) -> Result<()>,
    load: &dyn Fn(&str, &str, u32) -> Result<()>,
    limit: &dyn Fn(&str) -> Option<u64>,
) -> Result<()> {
    // (#1282) This is a LOCAL load path (remote-brained dispatches skip it) —
    // a model without a declared `n_ctx` is a resolution error here, with the
    // uniform require_n_ctx message, never a parse-stage failure.
    let n_ctx = pm.require_n_ctx()?;
    // (#1615) Normalize ONCE, at the point the key is first derived from the
    // profile, so the residency check, the operator-facing messages and the
    // load all speak the same vocabulary. A config that names its utility
    // model as `darkmux:qwen3-4b-instruct-2507` (a namespaced IDENTIFIER where
    // a KEY belongs — `internal.utility` accepts both spellings) otherwise
    // failed in two places at once: the load could never resolve, AND
    // `is_reloadable_target` compared the prefixed string against `lms ps`'s
    // bare `modelKey`, so the model read as absent even when it was resident.
    // The compactor was therefore unloadable, and every dispatch that compacted
    // fell through to LMStudio's JIT-load at the model default with truncated
    // summaries — silently, behind one warning line.
    //
    // Stripping is safe in both directions: a bare key is unchanged, and a
    // namespaced string could never have been a valid key. `namespaced_
    // identifier` below is idempotent over the prefix, so the identifier
    // darkmux mints is byte-identical either way.
    let model_key = bare_model_key(&pm.id);
    // (#1617 review) "What it loaded" is the identifier this profile DECLARES,
    // which is the `darkmux:` form by default and the operator's own string
    // when they take the documented `identifier` opt-out — see
    // `is_reloadable_target`.
    let want_identifier = pm.identifier.as_deref();
    let identifier = darkmux_gestalt::namespaced_identifier(model_key, want_identifier);

    // (#2318) Held across the read AND the load — concurrent siblings on this
    // process's wave now serialize here instead of all reading "absent" and all
    // issuing the same `lms load`. A poisoned lock still admits us: the guarded
    // state is the host's residency, which the re-read below establishes
    // afresh, so there is nothing corrupt to inherit.
    let _serialized = RESIDENCY_PREFLIGHT.lock().unwrap_or_else(|e| e.into_inner());

    let loaded = list();
    // (#1609) Consider ONLY darkmux-owned residents. This used to match on the
    // bare model key alone — and `lms ps` reports a darkmux load as
    // `identifier=darkmux:foo, modelKey=foo` and a hand-loaded one as
    // `identifier=foo, modelKey=foo`, so BOTH matched. The unload below then
    // took whichever came first, which on the sanctioned ForeignDuplicate path
    // is the operator's own copy: darkmux deleted user state mid-dispatch,
    // with a stderr line that read like a routine reload.
    //
    // The namespace convention exists precisely so this is impossible by
    // construction (#1274, ABSOLUTE for model lifecycle): darkmux loads,
    // unloads and reconciles only what IT loaded. `darkmux-gestalt` enforces
    // that structurally through `OwnedTarget`; this legacy path unloads through
    // `Engine::unload`, which takes identifiers verbatim, so the guarantee has
    // to be restated here until the call moves to the `ModelHost` seam.
    let decision = decide_preflight(&pm.id, want_identifier, n_ctx, &loaded);
    if !prepare_load(model_key, n_ctx, source, decision, unload, limit)? {
        return Ok(());
    }
    match load(model_key, &identifier, n_ctx) {
        Ok(()) => Ok(()),
        // (#2318) A refusal naming the identifier as already taken is the
        // cross-process half of the race the lock above closes in-process
        // (another darkmux, or an operator, loaded it between our read and our
        // load). Re-read residency and reuse when the instance now there
        // satisfies the declared context — the namespace contract says a
        // resident `darkmux:<id>` at the right context IS the thing to reuse.
        Err(e) if identifier_already_resident(&format!("{e:#}")) => {
            let listed = list();
            match decide_preflight(&pm.id, want_identifier, n_ctx, &listed) {
                PreflightDecision::Reuse { resident_ctx, .. } => {
                    eprintln!(
                        "darkmux dispatch: `{identifier}` was already resident at context {resident_ctx} \
                         when this load ran (another dispatch loaded it first); reusing it \
                         rather than failing. (#2318)"
                    );
                    Ok(())
                }
                PreflightDecision::Reload { stale_ctx, .. } => bail!(
                    "darkmux: `{identifier}` is already resident at context {stale_ctx} but this \
                     dispatch declares n_ctx={n_ctx}, and the load that would have fixed \
                     that was refused because the identifier is taken: {}. (#2318)",
                    free_identifier_hint(&identifier)
                ),
                PreflightDecision::LoadFresh { .. } => {
                    Err(identifier_taken_error(model_key, n_ctx, &identifier, &listed, &e))
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// (#2318) How the operator frees `identifier` after a load was refused
/// because it is taken. `darkmux machine eject` unloads only the `darkmux:`
/// namespace, so it is named only for such an identifier; an opt-out
/// identifier is freed with `lms unload`, or the profile model is given a
/// namespaced one.
pub(crate) fn free_identifier_hint(identifier: &str) -> String {
    if darkmux_gestalt::is_darkmux_owned(identifier) {
        return "evict it with `darkmux machine eject`, then retry".to_string();
    }
    format!(
        "`{identifier}` is outside the `darkmux:` namespace, so free it with `lms unload {identifier}` if \
         nothing else needs it, or give this profile model a `darkmux:`-prefixed `identifier`, then retry"
    )
}

/// (#2318) The refusal when a load was refused as identifier-taken and the
/// re-probe of `listed` found nothing darkmux may reuse or reload.
fn identifier_taken_error(model_key: &str, n_ctx: u32, identifier: &str, listed: &[darkmux_types::LoadedModel], e: &anyhow::Error) -> anyhow::Error {
    let hint = free_identifier_hint(identifier);
    // A holder the probe listed is a load of another model under this
    // identifier (an opt-out identifier is matched with its key).
    if let Some(holder) = listed.iter().find(|m| m.identifier == identifier) {
        return anyhow::anyhow!(
            "darkmux: loading `{model_key}` at n_ctx={n_ctx} was refused because `{identifier}` is \
             already taken by a load of `{}`, which is not this profile model's instance: {hint}. (#2318)",
            holder.model
        );
    }
    // Say only what is known. LMStudio refused the load as already-resident,
    // and the follow-up `lms ps` probe did not list it, which is equally
    // consistent with the probe itself failing (`list_loaded()
    // .unwrap_or_default()` yields an empty list on error) as with a
    // residency the match missed. #2318 is cited as where this was first
    // seen, not as a diagnosis.
    anyhow::anyhow!(
        "darkmux: loading `{model_key}` at n_ctx={n_ctx} was refused because `{identifier}` is already \
         taken, but the follow-up `lms ps` probe listed no resident under that identifier, so either the \
         probe failed or something holds the identifier that darkmux cannot see. Check `lms ps`; if a stale \
         instance is holding it, {hint}. (seen in #2318) Original error: {e:#}"
    )
}

/// What the residency preflight does before it loads, given its decision.
/// `false` when the resident is reused (no load). Otherwise the model's
/// own maximum context comes first (#1135 class): a profile asking more
/// than the model takes is refused before anything is unloaded or loaded.
/// Then the load is announced, and a reload's stale instance unloaded.
fn prepare_load(
    model_key: &str,
    n_ctx: u32,
    source: WindowSource,
    decision: PreflightDecision,
    unload: &dyn Fn(&str) -> Result<()>,
    limit: &dyn Fn(&str) -> Option<u64>,
) -> Result<bool> {
    if matches!(decision, PreflightDecision::Reuse { .. }) {
        return Ok(false);
    }
    darkmux_gestalt::refuse_beyond_limit(model_key, n_ctx, limit(model_key)).map_err(|e| load_error(e, model_key, n_ctx))?;
    clear_for_load(model_key, n_ctx, source, decision, unload)?;
    Ok(true)
}

/// [`prepare_load`]'s announcement, and a reload's unload of the stale
/// instance.
fn clear_for_load(
    model_key: &str,
    n_ctx: u32,
    source: WindowSource,
    decision: PreflightDecision,
    unload: &dyn Fn(&str) -> Result<()>,
) -> Result<()> {
    match decision {
        // `prepare_load` returns before a reuse reaches here.
        PreflightDecision::Reuse { .. } => {}
        PreflightDecision::Reload { stale_identifier, stale_ctx } => {
            eprintln!(
                "darkmux dispatch: `{}` is resident at context {} but n_ctx={} is wanted \
                 ({}); reloading at {} so the dispatch gets that context. (#1135)",
                model_key,
                stale_ctx,
                n_ctx,
                source.describe(),
                n_ctx
            );
            unload_stale_for_reload(unload, &stale_identifier, n_ctx)?;
        }
        PreflightDecision::LoadFresh { foreign_identifier } => {
            // (#1609) A foreign resident of the same model is NOT an error and
            // NOT ours to remove — the contract is "surface a reason naming the
            // blocking instance and suggest; never touch". darkmux loads its
            // own namespaced copy alongside it, exactly as the gestalt planner
            // already decides for a ForeignDuplicate.
            if let Some(foreign) = foreign_identifier {
                eprintln!(
                    "darkmux dispatch: `{}` is already resident as `{}`, which darkmux \
                     does not own and will not unload; loading darkmux's own copy at \
                     n_ctx={} alongside it. Free the RAM yourself with `lms unload {}` \
                     if that is not what you want. (#1609)",
                    model_key, foreign, n_ctx, foreign
                );
            } else {
                eprintln!("{}", loading_message(model_key, n_ctx, source));
            }
        }
    }
    Ok(())
}

/// (#1139) Load `model_key` under `identifier` at `n_ctx` through the local
/// engine's bounded `ModelHost` port (#1276; `LmsHost` today) instead of the raw, uncapped
/// `lms::load_with_identifier` (since removed; `Command::status`, which blocked indefinitely on
/// a RAM-starved / stuck load until the workflow's outer kill). The port
/// enforces the resolved model-load deadline and classifies the failure into a
/// TYPED error, so a RAM-exhausted load becomes a clear, operator-actionable
/// message — never a hang or a silent degrade.
///
/// `model_key` must already be BARE (`ensure_model_loaded_at_ctx` normalizes it
/// via [`bare_model_key`], #1615) — the namespace belongs only in `identifier`.
pub(crate) fn load_at_ctx_bounded(model_key: &str, identifier: &str, n_ctx: u32) -> Result<()> {
    use darkmux_gestalt::Deadline;
    // (#316) As `concurrent_dispatch::lms_host_factory`: a managed model
    // loads on LM Studio, which always has a load lifecycle.
    let mut host = engine::lmstudio()
        .host()
        .expect("LM Studio has a load lifecycle");
    let deadline = Deadline::from_secs(darkmux_types::config_access::model_load_timeout_seconds());
    // (#1135 class) The context LM Studio reports for the load is checked
    // against `n_ctx`: a load that landed below it is an error, never a
    // dispatch that runs truncated.
    map_load_result(darkmux_gestalt::load_verified(host.as_mut(), model_key, identifier, n_ctx, deadline), model_key, n_ctx)
}

/// (#1139) Map the bounded [`ModelHost::load`] outcome to an operator-actionable
/// `anyhow` result — the RAM-exhaustion case becomes a clear, named error, not a
/// hang or silent degrade. Pure so the message mapping is unit-testable without
/// a live host.
/// `darkmux init` writes `profiles.example.json`, whose worker profiles name
/// `<your-worker-model-id>` (#2038). A fresh install dispatching that id got
/// "model `<your-worker-model-id>` was not found by LMStudio", which reads as
/// an LM Studio problem. It is a fill-in-the-blank the operator has not
/// filled in yet, and the message has to say so.
pub(crate) fn is_placeholder_model_id(id: &str) -> bool {
    id.len() > 2 && id.starts_with('<') && id.ends_with('>')
}

pub(crate) fn placeholder_model_error(profile: &str, id: &str, registry: &std::path::Path) -> String {
    format!(
        "darkmux: profile `{profile}` still names the placeholder `{id}` that `darkmux init` \
         wrote. Edit {} and replace it with a model id from `lms ls` (a model you have \
         downloaded in LM Studio), then retry. (#2038)",
        registry.display()
    )
}

/// The curl exit code for "could not connect" (CURLE_COULDNT_CONNECT).
const CURL_COULDNT_CONNECT: i32 = 7;

/// One sentence a first-run user can act on. The same helper serves LM
/// Studio (the local single-shot path, `single_shot.rs`) and hosted
/// endpoints, so it never calls the target "hosted": it names the URL and,
/// for a refused connection, the server that most likely is not running.
pub(crate) fn describe_curl_failure(url: &str, exit: i32, stderr: &str) -> String {
    let stderr = stderr.trim();
    if exit == CURL_COULDNT_CONNECT {
        format!(
            "could not connect to {url}: {stderr}. If this is LM Studio, its local server is \
             not running: start it from the Developer tab, or run `lms server start`, then retry."
        )
    } else {
        format!("chat request to {url} failed (curl exit {exit}): {stderr}")
    }
}

fn map_load_result(
    result: Result<darkmux_gestalt::LoadReport, darkmux_gestalt::HostError>,
    model_key: &str,
    n_ctx: u32,
) -> Result<()> {
    result.map(drop).map_err(|e| load_error(e, model_key, n_ctx))
}

/// [`map_load_result`]'s error: a failed load as the operator acts on it.
fn load_error(e: darkmux_gestalt::HostError, model_key: &str, n_ctx: u32) -> anyhow::Error {
    use darkmux_gestalt::HostError;
    match e {
        HostError::InsufficientResources { detail } => anyhow!(
            "darkmux: model `{model_key}` could not load at n_ctx={n_ctx} — insufficient RAM \
             ({detail}). Free resources, lower the profile's n_ctx, or evict a resident \
             darkmux model (`darkmux machine eject`), then retry. (#1139)"
        ),
        HostError::Timeout { phase, waited } => anyhow!(
            "darkmux: model `{model_key}` load did not finish within the bounded {phase} \
             deadline ({waited:?}) — the load is likely stuck (wrong id, waiting on a \
             download, or a RAM-starved host). Raise DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS if \
             the machine is just slow. (#1139/#1276)"
        ),
        HostError::UnknownModel { model_key } => anyhow!(
            "darkmux: model `{model_key}` was not found by LMStudio at load time. Check the id \
             against `lms ls`; if it is not there, download it in LM Studio or point the \
             profile at a model you have. (#1139)"
        ),
        // A command that failed to run or exited non-zero already carries
        // its own detail (a missing `lms`, a load error text). Guessing
        // "insufficient RAM" on top of it sent first-run users after the
        // wrong problem.
        HostError::CommandFailed { detail } => anyhow!(
            "darkmux: loading `{model_key}` at n_ctx={n_ctx} failed: {detail} (#1139)"
        ),
        // (#1135 class) The context the load was asked for is more than the
        // model takes, or more than it landed at: the error says which, and
        // that the profile's `n_ctx` is what to change.
        e @ (HostError::ContextBeyondModel { .. } | HostError::ContextShort { .. }) => anyhow!("darkmux: {e} (#1135)"),
        e => anyhow!(
            "darkmux: loading `{model_key}` at n_ctx={n_ctx} failed: {e}. Likely insufficient \
             RAM or an LMStudio load error. (#1139)"
        ),
    }
}


// `first_user_symlink_in` and `is_macos_firmlink` moved to
// `darkmux_types::workdir` as part of Wave-E.2 (#255). Runners + both runtime
// paths now share one implementation via `workdir::validate_workdir`.

/// Map a role's tool_palette (allow/deny in role-vocab) to the list of
/// runtime-vocab tool names that should be exposed to the model via
/// `--allowed-tools`.
///
/// Role-vocab and runtime-vocab don't align 1-to-1:
///   - role "read" → runtime ["read", "search"] (search is a specialized
///     read; "you may read files" implies it)
///   - role "edit" → runtime ["edit"]
///   - role "write" → runtime ["write"]
///   - role "exec" → runtime ["bash"]
///   - role "process", "update_plan" → no runtime equivalent (silently
///     dropped; no runtime tool implements these concepts today)
///
/// Allow first, then deny removes. Deny wins on conflict. Unknown
/// role-vocab tokens are silently dropped — keeps forward-compatibility
/// for roles that name tools the runtime doesn't yet implement.
///
/// Returns `None` when the palette is empty (no allow, no deny) so the
/// caller can decide between "fail loud (no tools)" and "back-compat
/// default (full catalog)." Today the caller passes `None` →
/// runtime's `--allowed-tools` flag is omitted → runtime exposes full
/// catalog. The empty-palette case usually means "role definition is
/// incomplete," not "no tools allowed."
/// All role-vocab tokens darkmux currently knows how to map to
/// runtime tools. Source of truth for `role_to_runtime` (mapping)
/// AND `unknown_role_vocab_tokens` (typo detection). When the
/// runtime gains a new tool or roles gain a new capability token,
/// add it here AND to the match in `role_to_runtime`.
const KNOWN_ROLE_VOCAB: &[&str] =
    &["read", "edit", "write", "exec", "process", "update_plan", "create_finding", "create_mod"];

/// Single source of truth for role-vocab → runtime-vocab. Add new
/// mappings here when the runtime gains a new tool or roles gain
/// new capability tokens. Unknown tokens return an empty slice;
/// detection of unknowns lives in `unknown_role_vocab_tokens` so
/// the caller can warn loudly (#340).
fn role_to_runtime(role_name: &str) -> &'static [&'static str] {
    match role_name {
        "read" => &["read", "search"],
        "edit" => &["edit"],
        "write" => &["write"],
        "exec" => &["bash"],
        // (#1959) The crawler's output channel. Granted on its own token rather
        // than folded into `write`, because a role that may RECORD A CLAIM is
        // categorically different from one that may modify the tree — the
        // crawler is read-only and must stay that way.
        "create_finding" => &["create_finding"],
        // (#2265) The mod channel, granted on its own token for the same
        // reason: a role that may RECORD A PROPOSED CHANGE is categorically
        // different from one that may make it, and the two grants are
        // independent — a read-only reviewer can propose without editing.
        "create_mod" => &["create_mod"],
        // Known role-vocab tokens with no runtime equivalent today.
        // NOT typos — silently dropped is correct behavior.
        "process" | "update_plan" => &[],
        // Truly unknown. Empty result here; the caller should run
        // `unknown_role_vocab_tokens` separately to surface this as
        // an operator-visible warning (#340 — silent drops are
        // typo-prone). Don't bail here; doing so would break valid
        // dispatches when a future role manifest references a token
        // we haven't wired yet.
        _ => &[],
    }
}

/// Tokens in a role's tool_palette that aren't in [`KNOWN_ROLE_VOCAB`]
/// — typos, future tokens, vendor-specific names. Returned sorted +
/// deduplicated. Empty when the palette only contains known tokens.
///
/// Caller pattern: call before dispatch; if non-empty, warn the
/// operator with the unknown tokens + the list of known ones so
/// they can correct the manifest. Doctor uses the same helper to
/// surface unknowns across all role manifests proactively (#340).
pub fn unknown_role_vocab_tokens(palette: &crate::types::ToolPalette) -> Vec<String> {
    let mut unknowns: Vec<String> = palette
        .allow
        .iter()
        .chain(palette.deny.iter())
        .filter(|name| !KNOWN_ROLE_VOCAB.contains(&name.as_str()))
        .cloned()
        .collect();
    unknowns.sort();
    unknowns.dedup();
    unknowns
}

fn compute_runtime_allowed_tools(palette: &crate::types::ToolPalette) -> Option<Vec<String>> {
    // Empty palette: caller decides; today we return None so the
    // runtime exposes its full catalog (back-compat).
    if palette.allow.is_empty() && palette.deny.is_empty() {
        return None;
    }

    // Allow first.
    let mut allowed: Vec<String> = palette
        .allow
        .iter()
        .flat_map(|name| role_to_runtime(name).iter().map(|s| s.to_string()))
        .collect();

    // Deny removes. Deny wins on conflict.
    let denied: Vec<String> = palette
        .deny
        .iter()
        .flat_map(|name| role_to_runtime(name).iter().map(|s| s.to_string()))
        .collect();
    allowed.retain(|t| !denied.contains(t));

    // Dedupe while preserving order (a role manifest could allow both
    // "read" and "edit" — `read` brings ["read","search"] and we don't
    // want duplicates of either if some future mapping overlaps).
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    allowed.retain(|t| seen.insert(t.clone()));

    Some(allowed)
}

/// Comma-separated list of all known role-vocab tokens, for use in
/// operator-facing warning messages (#340). Wrapped in a helper so
/// the formatting stays consistent across dispatch + doctor surfaces.
pub fn known_role_vocab_csv() -> String {
    KNOWN_ROLE_VOCAB.join(", ")
}

#[cfg(test)]
#[path = "dispatch_internal_tests.rs"]
mod tests;
