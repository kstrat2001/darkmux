//! Dispatch a crew member (role) for a single turn.
//!
//! This is the operator-facing entry point that ties the crew schema
//! (`templates/builtin/roles/<id>.{json,md}`) to the in-house container-
//! bounded runtime (`dispatch_internal`). This module owns the pieces that
//! are runtime-neutral: session
//! id generation, cross-phase message/output threading, flow-record
//! builders, and fleet routing decisions. The actual dispatch execution
//! (Docker container spawn, agent loop, trajectory) lives in
//! `dispatch_internal.rs`.
//!
//! (2.0: the `openclaw` shell-out runtime and `darkmux crew sync` were
//! removed — see #1405. The in-house runtime is the only dispatch path.)

use anyhow::Result;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use darkmux_types::execution_id::ExecutionId;
use darkmux_types::session_id::SessionId;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub struct DispatchOpts {
    pub role_id: String,
    pub message: String,
    /// (#2295) The darkmux records whose stored content was appended to
    /// `message` by `dispatch --finding <key>` / `dispatch --mod <key>`.
    /// Recorded on the `dispatch start` flow record so a reader can tell WHICH
    /// records a dispatch was briefed on — the brief itself is capped in the
    /// record, and a key is the address its store answers to. A `mod` ref also
    /// decides which attachment directories the container gets mounted.
    /// Empty on every other path.
    pub brief_refs: Vec<crate::brief_refs::BriefRef>,
    /// The session this dispatch's records land under. Required: it names
    /// the run, which the caller owns (a mission step's run, the crew-of-one
    /// run a top-level `dispatch` minted, a lab run, a fleet relay), so
    /// every record the dispatch emits carries that run without a lookup.
    pub session: SessionId,
    /// (#2480) Despite the name, this bounds ONLY the tool-less single-call
    /// paths: `dispatch_unmanaged`'s `curl -m <n>` on a hosted-endpoint call,
    /// and `dispatch_local_single_shot`'s equivalent (the RADIO answering
    /// seat). The container-agentic path (`dispatch_internal::dispatch`,
    /// what `darkmux dispatch <role>` runs by default) never reads this
    /// field — that path has no single blocking call to bound; it has a
    /// multi-turn agent loop, bounded instead by the inactivity budget
    /// (`config.runtime.inactivity_timeout_seconds` /
    /// `DARKMUX_INACTIVITY_TIMEOUT_SECONDS`). See `timeout_override_seconds`
    /// below for the container path's per-invocation knob.
    pub timeout_seconds: u32,
    /// Skip the pre-flight checks. Use only when explicitly debugging.
    pub skip_preflight: bool,
    /// When `true`, request the runtime emit a machine-parseable JSON
    /// envelope on stdout instead of the human-readable format —
    /// plumbed through to `--json` on the container's CLI.
    pub json: bool,
    /// Explicit working-directory override for the dispatch (#143).
    /// When `Some(path)`, the internal runtime mounts the given path
    /// into the container as the workspace. When `None`, a fresh
    /// tempdir is allocated. Per the operator-sovereignty contract,
    /// darkmux never auto-creates or auto-removes an operator-named
    /// `--workdir` — see `dispatch_internal`'s workspace setup.
    pub workdir: Option<PathBuf>,
    /// Optional phase id binding this dispatch to a phase of its run. When
    /// set, the dispatch's flow records are stamped with `phase_id`.
    /// Provenance stamping ONLY — no message rewriting, no output
    /// persistence. The mission a record carries comes from `session`,
    /// never from this.
    pub phase_id: Option<String>,
    /// Target machine for the dispatch (#246 PR-C.3, #2916). When
    /// `Some(<id>)` and `<id>` differs from the local machine_id, the
    /// dispatch is SUBMITTED to that machine's fleet listener
    /// (`darkmux_fleet::submit_work`), which runs it only if its allow-list
    /// trusts this machine; the named machine runs it or refuses it, never
    /// another one. When `None`, the dispatch runs locally.
    ///
    /// (#2916 stage 2) No flag sets this any more: the machine comes from a
    /// `profile@machine` address in `profile_name`, which
    /// `darkmux_fleet::apply_profile_address` splits into the two fields.
    pub machine: Option<String>,
    /// Whether to block on completion when the dispatch routes to a
    /// remote machine (#246 PR-C.3). `true` — the default for
    /// `dispatch` — tails the local flow stream for the matching
    /// `session_id`'s `dispatch.complete` record and returns the
    /// outcome (preserves today's "spawn, block, see result" CLI
    /// ergonomics). `false` returns immediately with a synthetic
    /// success result; the operator polls via `darkmux flow tail`.
    ///
    /// Ignored when the dispatch runs locally — local dispatches are
    /// always synchronous.
    pub wait: bool,
    /// Compaction config to pass to the internal runtime (#368). Each
    /// field is operator-derived from the active
    /// `profile.runtime.compaction.*` and translated to a runtime CLI
    /// flag. When `None`, the runtime falls back to its default. Env
    /// vars are NOT consulted by the runtime — the operator's tuning
    /// surface is the profile JSON, with these struct fields as the
    /// in-process plumbing layer between profile-read and CLI-emit.
    pub compaction: CompactionDispatchArgs,
    /// (#549) The resolved profile name the dispatch should use for
    /// model selection — the CLI `--profile` override when set, else
    /// `None` to fall back to the registry's `default_profile`. Set by
    /// the lab provider (which knows the resolved profile); `None`
    /// everywhere else preserves the default-profile behavior.
    pub profile_name: Option<String>,
    /// (#984) The profiles-registry path (`lab run --profiles-file`) the
    /// dispatch's model + context-window + utility-model resolution must load
    /// from. Without this, those resolvers call `load_registry(None)` —
    /// `env(DARKMUX_PROFILES) > default` — so a `--profiles-file` reached lab
    /// run's own lookup but NOT the dispatch, silently selecting the default
    /// registry's model. Set by the lab providers; `None` everywhere else
    /// preserves today's behavior (`env > default`).
    pub config_path: Option<String>,
    /// (#1199) Force the container/agentic path even for a tool-less role
    /// whose profile model is remote. The single-shot hosted path is a
    /// host-side curl — no container, no trajectory, no per-turn telemetry —
    /// so a bench comparing a local CONTAINERIZED run against a remote curl
    /// compares different substrates. Benches set this for the consistency
    /// guarantee; `false` everywhere else preserves the cheap path.
    pub force_container: bool,
    /// (#1199) Cap on the single-shot hosted path's completion tokens.
    /// `None` → the historical 4096 default. Length-axis bench tasks would
    /// silently truncate on remote but not local without this knob — a
    /// fairness bug masquerading as a capability gap.
    pub max_completion_tokens: Option<u32>,
    /// (#703) Override the Docker image the internal runtime dispatches
    /// into. `None` → the darkmux runtime image built for this version (slim
    /// base, the binary baked in): a local `darkmux-runtime:latest` whose
    /// version label matches, else the version-pinned GHCR image (#2923,
    /// `runtime_image`). A `darkmux-runtime:<tag>` or GHCR ref runs that
    /// image after the same check. Set to any OTHER Linux image (e.g.
    /// `rust:slim`, the operator's own CI image) and darkmux **injects** its static runtime
    /// binary into it (bind-mount + entrypoint override) so the coder runs
    /// in that environment and can compile/test in-sandbox — the inner
    /// verify loop. No per-language darkmux images. The image needs `bash`
    /// and coreutils `timeout` (debian/ubuntu-family ship them; bare-alpine
    /// images need them added — Slice 2).
    pub image: Option<String>,
    /// The one read of `runtime.sandbox` a caller already made, when it
    /// rendered sandbox-specific text into `message` (where the sandbox sees
    /// the workspace, a mod's attachment mount): the backend, or the
    /// refusal. The dispatch then runs in that backend (or is refused with
    /// that refusal) and reads the setting no more. `None`: the dispatch
    /// reads the setting once itself.
    pub sandbox: Option<Result<darkmux_sandbox::Selection, String>>,
    /// Mock-model harness: override the container's `--base-url` — the
    /// LMStudio-compatible chat-completions host the runtime dials for a
    /// LOCAL-brain dispatch. `None` (the default) uses the configured
    /// `lmstudio_url`, translated for the container (#2904,
    /// `dispatch_internal::container_lmstudio_base_url`). Point this at a mock chat-completions
    /// server (e.g. `http://host.docker.internal:<port>/v1`) to run the
    /// real container-based dispatch machinery — real `docker run`, real
    /// agent loop, real flow records — against a scripted/deterministic
    /// fake response instead of a real model, with zero LMStudio/GPU
    /// involvement. The mock server itself is the standalone
    /// `tools/darkmux-mock-model` binary — a genuinely separate process
    /// reached over a real socket, not a function-call fake — see its
    /// crate doc and `crates/darkmux-crew/tests/mock_dispatch_proof.rs`.
    pub model_base_url_override: Option<String>,
    /// (#1483) The mission-graph STEP id this dispatch runs as, when it is
    /// one step of a Task/Step graph. When set, the live trajectory tailer
    /// stamps `step_id` into every per-turn / per-tool / per-token flow
    /// record's `payload`, so the mission-graph viewer can attribute the
    /// live turn+tool+token climb to the seat card even when the dispatch's
    /// session is not the step's own. The coder-phase `mission.coder` seat
    /// dispatches under its phase's session ([`SessionId::phase`]), so
    /// without this its live records were unattributable to the seat.
    /// `None` for a one-off `dispatch` that isn't a graph step.
    pub step_id: Option<String>,
    /// (#1698 Packet B2) Use this text as the system prompt VERBATIM instead
    /// of resolving one via the role's manifest/loader —
    /// [`dispatch_local_single_shot`]'s only caller today (the RADIO
    /// answering seat, `src/radio_answer.rs`) needs its persona text
    /// assembled per-call (a `{{humor}}` placeholder in the role's own
    /// `.md` template, substituted from `radio.humor` config at assembly
    /// time) — something the role-manifest loader has no hook for. `Some`
    /// also SKIPS the specialist preamble
    /// (`load_autonomous_dispatch_preamble`) `dispatch_local_single_shot`
    /// would otherwise prepend for a `role_family: specialist` role: an
    /// override caller is handing over the exact, complete system prompt it
    /// wants sent, and the preamble's turn-cap/agent-loop guidance is noise
    /// (or actively misleading) for a tool-less single-exchange dispatch.
    /// `None` (every existing caller) preserves today's loader-resolved
    /// behavior exactly.
    pub system_prompt_override: Option<String>,
    /// (#2914) Let model selection resolve to the machine's utility model
    /// (`internal.utility`). `false` everywhere work is dispatched: the
    /// utility model is set aside by every selection path
    /// (`select::select_model`), so a profile that still lists it never
    /// puts a task on it. `true` ONLY on the lab's providers, which is how
    /// a candidate utility model gets benchmarked through a profile that
    /// lists it before it is registered as the binding. Not a general
    /// override: no CLI flag or config key sets it.
    pub allow_utility_model: bool,
    /// (#2916) The machine that submitted this dispatch over the fleet
    /// listener, when it came from another machine; `None` for work
    /// started here. A remote-origin dispatch never mounts this machine's
    /// shared toolchain cache (`/darkmux-cache`): that cache is writable
    /// and every later LOCAL dispatch runs what it holds, so a peer that
    /// may not touch this machine's workspaces could otherwise plant code
    /// in it. The job's own container keeps its default (ephemeral) caches.
    pub remote_origin: Option<String>,
    /// (#1959 packet 2) Mount `/workspace` read-only (`-v <ws>:/workspace:ro`)
    /// instead of the default read-write bind. The crawler role reads a
    /// workspace tree it must never modify — a role holding only `read`/`exec`/
    /// `create_finding` (no `edit`/`write`) is already tool-gated against
    /// writing, but the mount itself is the second, filesystem-level layer:
    /// a `write`/`edit` grant added to the role later, or a shell escape via
    /// `exec`, still can't touch the tree when the mount itself refuses
    /// writes. `false` (the default) preserves every existing caller's
    /// read-write workspace exactly.
    ///
    /// (#3074) A `dispatch.internal` step reads this from its config key
    /// `workspace_read_only`; the crew-of-one graph writes it from
    /// `darkmux dispatch --workspace-read-only`. A resume's checkpoint gate
    /// (`dispatch_internal::dispatch`) checks the value against the
    /// checkpoint's origin in exactly one place.
    pub workspace_read_only: bool,
    /// (#3461) Mount a `--workdir` checkout's own `.git` directory
    /// read-write. By default it is mounted read-only over the writable
    /// workspace, so a run can change the work tree but not the repository's
    /// config and hooks, which git run on the host afterwards would honor.
    /// That also stops `git checkout -- <file>` / `git restore` inside the
    /// run, so it cannot undo its own edit that way. A role meant to commit
    /// in a plain checkout needs this. A worktree's
    /// `.git` pointer file (the coder phase's shape) is unaffected, as is a
    /// read-only workspace. `darkmux dispatch --workdir-git-writable`, or a
    /// `dispatch.internal` step's `workdir_git_writable`. Recorded in
    /// `dispatch.start` (`workdir_git`), and a resume may not grant it when
    /// the run that wrote the checkpoint lacked it.
    pub workdir_git_writable: bool,
    /// (#1959 flow-record vocabulary retirement) Provenance the runtime
    /// itself has no concept of — merged under `payload.context` on EVERY
    /// record this dispatch's flow-record surface emits: the `dispatch
    /// start`/`dispatch complete`/`dispatch error` bookends and every
    /// live per-event record the host tailer produces (`dispatch.tool`,
    /// `dispatch.turn`, `telemetry.*`, …). Deliberately NOT scoped to one
    /// action — the hook layer stays event-agnostic; an external tracker
    /// that wants "an accepted `create_finding` call" subscribes via a
    /// `HookMatch` payload predicate (`"payload.tool_name":
    /// "create_finding", "payload.ok": true`) against the ordinary
    /// `dispatch.tool` record instead of a bespoke finding action. The
    /// crawl launcher is the one caller that sets this today (`workspace,
    /// source, sha, rule, unit`, per unit); every other caller passes
    /// `None`, which is a complete no-op — no `context` key appears at
    /// all.
    pub record_context: Option<darkmux_flow::payload::RecordContext>,
    /// (#2265, 5.0) The spans a planned unit covers, `[{file, start, end}]`,
    /// for the host tailer to stamp onto the FINDINGS this dispatch records
    /// (the one span holding each finding becomes its `context.site`). Kept
    /// out of `record_context` on purpose: that merges into every flow record
    /// of the dispatch, and a unit's whole span list on every heartbeat and
    /// tool record is cost on the stream and the audit chain for a fact only
    /// a finding needs. `None` for every caller but the crawl launcher.
    pub finding_sites: Option<serde_json::Value>,
    /// (#2928) Whether this execution feeds the LIVE channel (sub-second
    /// model state to the local daemon's viewers; never a flow record).
    /// `false` turns off both the sampler and the sender for this dispatch,
    /// so none of the channel's cost lands on it. The lab's benchmark
    /// providers set `false`: a lab run is a measurement and stays per-run
    /// local (the lab/fleet boundary, contract 3). Every other caller sets
    /// `true`; `runtime.live_sample_ms: 0` still turns the channel off for
    /// everyone.
    pub live_channel: bool,
    /// (#2114 follow-up) A PRIOR dispatch's host out dir (the
    /// `/darkmux-out` mount, `$TMPDIR/darkmux-out-<role>-<unix_micros>`)
    /// to resume from. `Some(dir)` is the trigger `resume_checkpoint`
    /// itself never was: `dispatch_internal::dispatch` verifies
    /// `<dir>/checkpoint.json` exists and parses — since #2162 that check
    /// runs before model selection and before the workspace/host-out dirs
    /// exist, so a refused resume costs no model load, no eviction, no
    /// directory materialization and no `dispatch.start` flow record
    /// (NOT "before anything else": the remote-endpoint early return and
    /// the Docker preflight still run ahead of it) — then, once this dispatch's own fresh host out dir
    /// exists, WRITES the already-validated checkpoint bytes into it — the
    /// old dir is left untouched as evidence, this dispatch gets its own
    /// trajectory/run record — then sets
    /// `DockerRunConfig::resume_checkpoint = true` so `--resume` reaches
    /// the container. `None` (every existing caller) preserves the
    /// fresh-start behavior exactly. A remote-endpoint dispatch never
    /// reaches THIS gate at all — it forks to `dispatch_unmanaged` before
    /// this check runs — so it carries its OWN refusal instead (#2561,
    /// closed by #2580): both `dispatch()`'s remote fork and the
    /// `dispatch_local_single_shot` primitive refuse `resume_from` before
    /// the HTTP call, rather than silently starting fresh. A `darkmux
    /// dispatch --profile <p>@<peer>` invocation is submitted to that
    /// machine's fleet listener even earlier than that — before
    /// `dispatch()` (and so this gate) is ever called — and carries the
    /// analogous refusal in `darkmux-fleet`'s `dispatch_routed_via` (#2584):
    /// a `WorkJob` has no checkpoint field, so a submitted dispatch has no
    /// way to honor one on the peer either. A FOURTH route bypassed this gate
    /// the same way, and worse, at MULTIPLE entry points: every caller of
    /// `dispatch.internal` — `darkmux dispatch`'s own crew-of-one path
    /// (`dispatch_as_crew_of_one`), a `mission launch <config>` staffing a
    /// `dispatch.internal` step with a `resume_from` in its config, and the
    /// panel — reaches this `dispatch()` call only from INSIDE that step's
    /// own `run()`, which `scheduler::run_step_graph`'s
    /// `ensure_wave_loaded` calls only AFTER already loading the wave's
    /// model. A bad `--resume-from` on ANY of those paths paid the FULL
    /// residency cost first and then surfaced an error naming a model
    /// load, not the checkpoint that actually caused it (#2585 fixed only
    /// the crew-of-one path with a wrapper-local hoist; #2614's review
    /// found the other two still exposed and generalized the fix).
    /// `StepKind::resume_precheck` is the general form: `scheduler::
    /// run_step_graph` consults it for every ready step, on the main
    /// thread, strictly before `plan_waves`/`ensure_wave_loaded` — the
    /// hoist point — and it covers all three callers with one
    /// change, so the crew-of-one wrapper's own pre-mint hoist was deleted
    /// rather than kept alongside it. It calls `dispatch_internal::
    /// validate_resume_checkpoint_content` — the workdir-INDEPENDENT half
    /// of the gate (existence, schema, role match) — deliberately never
    /// the workdir-dependent workspace/mount-mode half, which stays here,
    /// inside `dispatch()`'s own later call, because a mission graph's
    /// working directory can legitimately be a path a still-earlier step
    /// in the same run materializes and a scheduler-side existence check
    /// would refuse work that is only valid once the wave actually runs.
    /// See `dispatch_internal`'s `validate_resume_checkpoint` (the full
    /// gate, called here) and `write_staged_resume_checkpoint` (the later
    /// write) for the validate-then-stage mechanics and the `resumed_from`
    /// provenance this stamps into the dispatch's flow records.
    pub resume_from: Option<PathBuf>,
    /// (#2153) Caller-named host out dir (the `/darkmux-out` mount) to use
    /// for THIS dispatch, instead of letting `dispatch_internal::dispatch`
    /// mint its own fresh tempdir. `Some(dir)` is for a caller that needs
    /// to know the out dir BEFORE the dispatch returns — the crawl
    /// launcher is the one caller that sets this today: it mints
    /// `<mission run dir>/units/<rule>/<unit-id>/out` (#2360 — rule-
    /// namespaced, since a per-rule plan numbers its own units from
    /// `u-0001` and two rules routinely grow the same unit id into one
    /// mission) and records it into a
    /// PROVISIONAL per-unit row before dispatching, so an interrupted or
    /// hard-crashed dispatch (which returns an `Err` with no
    /// `DispatchResult::out_dir` to read back) still leaves a resumable
    /// `out_dir` on record — a fresh tempdir's path is otherwise only ever
    /// learned from a SUCCESSFUL `DispatchResult`, which an interrupted
    /// dispatch never produces. `dispatch_internal::dispatch` creates the
    /// named dir with `create_dir` (never `create_dir_all` — a
    /// caller-named path's parent must already exist) and `0o700`
    /// permissions, and REFUSES with a named error if the dir already
    /// exists rather than reusing it (closes the symlink/TOCTOU race a
    /// pre-named, pre-existing path would otherwise open — #2158). `None`
    /// (every existing caller) preserves the fresh-tempdir behavior
    /// exactly.
    pub host_out: Option<PathBuf>,
    /// (#2193) A per-dispatch `max_turns` ceiling the CALLER derived on its
    /// own (e.g. the crawl launcher's per-unit ceiling, derived from the
    /// unit's own plan estimate) — NOT the same thing as an operator's
    /// explicit `runtime.max_turns` config/env setting, which always wins
    /// over this. `dispatch_internal::dispatch` applies this ONLY when
    /// `darkmux_types::config_access::max_turns_with_source()` resolves to
    /// `Source::BuiltIn` (the operator hasn't set one); when the operator
    /// HAS set one (config or env), this field is ignored and the resolved
    /// bounds block's `source` stays `"config"`/`"env"` — see
    /// `resolved_max_turns_block` in `dispatch_internal.rs`. `None` (every
    /// caller but the crawl launcher) preserves today's behavior exactly:
    /// uncapped unless the operator opted in globally.
    ///
    /// (#2480 review) **Read this together with
    /// `timeout_override_seconds` below: the two are adjacent
    /// `Option<u32>` "override" fields that resolve in OPPOSITE
    /// directions, and the difference is not visible from either name.**
    /// THIS one is a caller-derived FALLBACK — it loses to an operator's
    /// `env`/`config` setting. That one is direct operator input at the
    /// point of dispatch — it BEATS `env`/`config`. The split is
    /// deliberate (who typed the number decides who wins), but a reader
    /// who assumes one from the other will be wrong half the time.
    pub max_turns_override: Option<u32>,
    /// (#2480) `darkmux dispatch --timeout <n>`'s per-invocation override of
    /// the CONTAINER path's inactivity budget — the piece that was missing
    /// entirely before this field existed: `--timeout` was documented as
    /// "Timeout in seconds (default: 600)" but the container-agentic
    /// dispatch (`dispatch_internal::dispatch`, the default path for
    /// `darkmux dispatch <role>`) never read it at all, silently.
    ///
    /// (#2480 review) **Deliberately the OPPOSITE precedence from its
    /// neighbor `max_turns_override` above — two adjacent `Option<u32>`
    /// "override" fields that resolve in opposite directions.** That field
    /// is a caller-DERIVED fallback (the crawl launcher's
    /// own estimate) that only fills a gap the operator left open, so an
    /// explicit `env`/`config` setting always beats it. This field is
    /// direct operator input typed at the point of dispatch — more
    /// specific than a standing env var or config file, the same way a CLI
    /// flag outranks a config default everywhere else in darkmux
    /// (`--profile` over `default_profile`, etc.) — so when `Some`, it wins
    /// outright over `env(DARKMUX_INACTIVITY_TIMEOUT_SECONDS)` and
    /// `config.runtime.inactivity_timeout_seconds` for THIS dispatch only;
    /// it never mutates the standing config. See
    /// `dispatch_internal::effective_inactivity_timeout_seconds`. `None`
    /// (every caller but the CLI's `dispatch` verb) preserves the existing
    /// `env > config > 600` resolution exactly.
    pub timeout_override_seconds: Option<u32>,
    /// (#3363) Set by every lab dispatch, `None` on every other: where the
    /// role comes from when a lab run is the caller. A lab run's system
    /// prompt is built only from pinned inputs: the eval's own role files
    /// where its fixture schema puts them ([`RoleLayout`]), or darkmux's
    /// compiled-in role, and darkmux's compiled-in preamble. It never reads
    /// the home folder's `roles/`, its preamble override, `identity.md` or
    /// workspace notes. See [`LabInputs`] and `role_inputs`.
    pub lab_inputs: Option<LabInputs>,
    /// (#3831) The runtimes the lab workload declares (`workload.runtimes`),
    /// read once by `lab run` before the run starts; empty on every other
    /// dispatch. In a sandbox on the host each is that pinned build, first
    /// on PATH, or the dispatch is refused
    /// (`crate::managed_toolchain::declared`); in a container the image
    /// supplies the runtimes.
    pub declared_runtimes: crate::managed_toolchain::Declarations,
}

/// (#3363) Where a lab dispatch takes its role from. An eval owns its roles:
/// a workload bound to a fixture runs on the role files that fixture carries
/// where its schema puts them ([`RoleLayout`]); a workload bound to none, or
/// to a legacy eval that carries none, runs on darkmux's compiled-in role.
#[derive(Debug, Clone, PartialEq)]
pub enum LabInputs {
    /// The workload binds a fixture that carries its role: read ONCE from
    /// the eval ([`LabInputs::for_fixture`]) before the run starts and carried here as
    /// bytes. The dispatch, and every lab check of the role, uses these
    /// bytes; nothing reads `roles/` again, so a write into the run's
    /// sandbox (a workload's `setupContent`, a seed, a link) cannot change it.
    Eval(Box<EvalRole>),
    /// darkmux's compiled-in role and prompt: the workload binds no
    /// fixture, or a legacy eval (fixture schema below 1.2, or none) that carries
    /// no `roles/<id>.*` at its root.
    Builtin,
}

pub use crate::role_inputs::EvalRole;

pub use crate::role_inputs::RoleLayout;

impl LabInputs {
    /// THE role a workload bound to a fixture runs, read once from the
    /// fixture checkout at `fixture_dir`, where `layout` (the eval's fixture
    /// schema) says it lives. See [`RoleLayout`].
    pub fn for_fixture(fixture_dir: &std::path::Path, layout: &RoleLayout, role_id: &str) -> Result<Self> {
        crate::role_inputs::read_fixture_role(fixture_dir, layout, role_id)
    }

    /// Where these inputs' role comes from, as `dispatch.start` records it.
    pub fn source(&self) -> darkmux_flow::payload::RoleInputSource {
        match self {
            LabInputs::Eval(eval) => eval.source(),
            LabInputs::Builtin => darkmux_flow::payload::RoleInputSource::Builtin,
        }
    }
}

/// (#3363) Refuse a lab run whose role cannot be loaded from `inputs`: a
/// role the inputs were not read for, or (bound to no fixture) a role
/// darkmux does not compile in. The same refusal the dispatch would give,
/// for the lab's preflight to give before any model loads.
pub fn check_lab_role(inputs: &LabInputs, role_id: &str) -> Result<()> {
    crate::role_inputs::check_lab_role(inputs, role_id)
}

/// (#3363) The role manifest a lab dispatch with `inputs` runs, loaded and
/// refused exactly as its dispatch would: for a lab check that must judge the
/// same role the dispatch uses rather than the home folder's.
pub fn lab_role(inputs: &LabInputs, role_id: &str) -> Result<crate::types::Role> {
    crate::role_inputs::lab_role(inputs, role_id)
}

/// Host-side compaction config passthrough to the internal runtime
/// (#368). Each field maps 1:1 to a runtime CLI flag. The host
/// constructs from a `Profile`; `crew::dispatch_internal::dispatch`
/// translates to `--compact-threshold-tokens N`, `--compactor-model
/// id`, `--compact-threshold-ratio f`, `--context-window N`,
/// `--compact-strategy <kebab>`, `--bail-after-compactions N`, and
/// `--compactor-custom-instructions <text>` flags. Flag names must match
/// the runtime's parser verbatim — an unknown flag exits the container 2.
///
/// All optional: `None` ⇒ don't pass the flag ⇒ runtime uses its
/// hardcoded default for that knob — EXCEPT `compactor_model` (#2571):
/// omitting `--compactor-model` no longer falls back to a runtime default.
/// It disables compaction outright for this dispatch. See that field's own
/// doc.
///
/// (Third review round) Not every constructor reads the profile. The bare
/// `darkmux dispatch` CLI path (`src/main.rs`) and a few other callers
/// (`lab`'s `prompt` provider, `crawl/unit_step.rs`)
/// build a `default()` — every field `None`, including `threshold_tokens` —
/// and `dispatch()` patches in only `context_window`: the SELECTED model's
/// `n_ctx` (`dispatch_internal::ensure_context_window`; #2902 — every
/// constructor, [`Self::from_profile`] included, leaves it unset). Only
/// [`Self::from_profile`] reads `threshold_tokens`, so a claim that the
/// threshold-only trigger is "reachable whenever the primary is
/// endpoint-bearing" is true on the `from_profile` paths (the lab providers
/// that call it directly, e.g. `coding_task`/`tool_bench`, and the loop
/// override in `lab/loop_report.rs`) and false on the `default()` paths,
/// where `threshold_tokens` never becomes `Some` regardless of what the
/// profile declares.
#[derive(Debug, Clone, Default)]
pub struct CompactionDispatchArgs {
    /// Absolute trigger. Set from `profile.runtime.compaction.threshold_tokens`
    /// (typed v0.1 field, #357).
    pub threshold_tokens: Option<u32>,
    /// Compactor model override. `None` by default, overlaid from the
    /// machine's bound `internal.utility` model via `apply_utility_model`
    /// below. **Still `None` after that overlay ⇒ no compactor at all for
    /// this dispatch (#2571)** — the runtime no longer has a hardcoded
    /// fallback to fall back to; omitting `--compactor-model` disables
    /// compaction outright rather than addressing an identifier nothing
    /// loaded. See [`Self::unset_compactor_warning`].
    pub compactor_model: Option<String>,
    /// (#2808) The window the COMPACTOR itself loads at — its own declared
    /// `n_ctx` from the active profile, or the primary's as a named fallback,
    /// whichever `resolve_compactor_load_window` picked. Distinct from
    /// `context_window`, which is the PRIMARY's.
    ///
    /// Without it the runtime builds a compaction excerpt against the
    /// primary's budget and posts it to a model that may be a quarter the
    /// size, which LMStudio answers with HTTP 400 every time. Measured on the
    /// dogfood profile (32,000 primary, 16,000 compactor): 69 consecutive
    /// refusals, zero successful compactions, thread running away to 49,000.
    pub compactor_context_window: Option<u32>,
    /// Adaptive-trigger fraction (0.1-0.9). Set from typed
    /// `profile.runtime.compaction.threshold_ratio` (#368 T2-A).
    pub threshold_ratio: Option<f32>,
    /// Primary model's loaded context window. Set from
    /// `profile.models[primary].n_ctx`. Required for the formula
    /// trigger to compute; absent ⇒ formula trigger is disabled
    /// even when `threshold_ratio` is set.
    pub context_window: Option<u32>,
    /// Compaction strategy. Set from typed
    /// `profile.runtime.compaction.strategy` (#372 T2-A). When
    /// `None`, runtime uses default Narrative. Setting
    /// `Some(StructuredSlot)` opts the dispatch into tier-2.
    pub strategy: Option<darkmux_types::CompactionStrategy>,
    /// (#377) Escalation bound — after this many compactions, the
    /// runtime emits `TerminalReason::EscalationTriggered` and exits
    /// instead of continuing the agent loop. Set from
    /// `profile.runtime.compaction.reserve.bail_after_compactions`
    /// (typed field that landed in #357). The KISS-doubled answer
    /// from Beat 44 closure: *bound the cost and escalate past the
    /// bound*. `None` disables (back-compat / unbounded).
    pub bail_after_compactions: Option<u32>,
    /// (#383) Operator-tunable text appended to the compactor's
    /// system prompt at compaction time. Set from typed
    /// `profile.runtime.compaction.custom_instructions`. Schema
    /// isolation: reads ONLY the typed field.
    pub custom_instructions: Option<String>,
    /// (#3207) The compactor's chat-completions URL when the utility model is
    /// on an UNMANAGED endpoint (`--compactor-chat-url`), as the container
    /// reaches it. `None`: the compactor talks to the LM Studio at
    /// `--base-url`, as before. Set only by the dispatch path
    /// (`dispatch_internal::apply_unmanaged_compactor`).
    pub compactor_chat_url: Option<String>,
    /// (#3207) That endpoint's request dialect (`--compactor-dialect`), set
    /// with `compactor_chat_url` and only then.
    pub compactor_dialect: Option<darkmux_types::Dialect>,
}

/// (#590/#1282) A profile's DEFAULT model's declared `n_ctx`: the window a
/// caller with no role (so no selection) sizes against. `None` when the
/// default model declares none. A dispatch never uses this for its own
/// compaction; it uses the selected model's window (#2902).
pub fn profile_default_window(profile: &darkmux_types::Profile) -> Option<u32> {
    profile
        .default_model_id()
        .and_then(|id| profile.models.iter().find(|m| m.id == id))
        .and_then(|m| m.n_ctx)
}

impl CompactionDispatchArgs {
    /// Derive from a profile (operator's tuning source-of-truth).
    /// Reads the typed fields under `profile.runtime.compaction.*`.
    /// Leaves `context_window` unset (#2902): `dispatch()` fills it with the
    /// SELECTED model's window.
    pub fn from_profile(profile: &darkmux_types::Profile) -> Self {
        let comp = profile.runtime.as_ref().and_then(|r| r.compaction.as_ref());
        let threshold_tokens = comp
            .and_then(|c| c.threshold_tokens)
            .and_then(|v| u32::try_from(v).ok());
        // (#368 clean break) Compactor model is a typed field only —
        // no legacy-shape `extras["model"]` fallback. There is no
        // `compaction.compactor_model` field on the profile schema, so
        // this always starts `None` here; `apply_utility_model` (called
        // by dispatchers that have the machine registry) overlays the
        // bound `internal.utility` model afterward. If THAT is also
        // unset, `compactor_model` stays `None` all the way through —
        // and since #2571 that means no compactor for this dispatch,
        // not a silent fallback to the runtime's old hardcoded default.
        let compactor_model: Option<String> = None;
        // (#368 clean break) Read from the typed schema field.
        // Operators wanting the adaptive trigger set
        // `profile.runtime.compaction.threshold_ratio` directly.
        let threshold_ratio = comp.and_then(|c| c.threshold_ratio).map(|f| f as f32);
        // (#2902 review M2) The window is NOT taken from the profile here.
        // It belongs to the model the dispatch SELECTS, which a profile alone
        // cannot name (selection needs the role): `dispatch()` fills it from
        // the one resolver (`resolve_dispatch_compaction`). Prefilling the
        // DEFAULT model's `n_ctx` here made every caller that builds args
        // from a profile (the lab providers) compact a non-default selection
        // at the wrong window, because a set window is never overwritten. An
        // explicit window (the loop lab's override) is still set by its caller
        // and still wins. The profile's default-model window, for the one
        // role-less caller that needs it, is [`profile_default_window`].
        let context_window = None;
        // (#372 T2-A/T2-C) Strategy is a typed field on the schema;
        // read directly. When operator hasn't set it, runtime falls
        // back to Narrative default.
        let strategy = comp.and_then(|c| c.strategy);
        // (#377) Escalation bound — read from typed
        // `compaction.reserve.bail_after_compactions` field that
        // landed in #357. The profile-level value here is the
        // FALLBACK; `apply_role_override` (called by dispatchers
        // that know the role) overlays the per-role pin from the
        // role manifest's `bail_after_compactions` field.
        let bail_after_compactions = comp
            .and_then(|c| c.reserve.as_ref())
            .and_then(|r| r.bail_after_compactions);
        // (#383) Custom instructions — read from typed field only.
        let custom_instructions = comp.and_then(|c| c.custom_instructions.clone());
        Self {
            threshold_tokens,
            compactor_model,
            // (#2808) Resolved at dispatch time, not from the profile blob:
            // it depends on which model `internal.utility` actually bound,
            // which `from_profile` does not know. `apply_compactor_residency`
            // fills it in beside the identifier it loads.
            compactor_context_window: None,
            threshold_ratio,
            context_window,
            strategy,
            bail_after_compactions,
            custom_instructions,
            compactor_chat_url: None,
            compactor_dialect: None,
        }
    }

    /// (#377) Apply per-role overrides on top of profile defaults.
    /// Lookup chain: role override > profile default > None
    /// (runtime default ⇒ unbounded). Call after `from_profile` from
    /// any dispatcher that knows which role is about to run; sites
    /// that don't have a role (phase_review adhoc) can skip the call
    /// and the profile-level fallback applies.
    pub fn apply_role_override(&mut self, role: &crate::types::Role) {
        if let Some(role_bail) = role.bail_after_compactions {
            self.bail_after_compactions = Some(role_bail);
        }
    }

    /// (#590) Overlay the machine-level utility model (`internal.utility`) as
    /// the compactor, UNLESS the caller already pinned one. Call after
    /// `from_profile` / `apply_role_override` from any dispatcher that has the
    /// registry. The utility model is the machine's standing support model —
    /// one global model for compaction (and future estimation / mission-
    /// compile), decoupled from the profile. `None` (no binding) ⇒ left
    /// untouched, which since #2571 means `compactor_model` stays `None` —
    /// no compactor for this dispatch, not a fallback to a runtime default
    /// (the runtime no longer has one). See [`Self::unset_compactor_warning`]
    /// for the operator-facing disclosure this leaves for the caller to
    /// surface.
    pub fn apply_utility_model(&mut self, utility_model_id: Option<&str>) {
        if self.compactor_model.is_none() {
            self.compactor_model = utility_model_id.map(str::to_string);
        }
    }

    /// (MUST FIX 1, #2571 follow-up) The host-side twin of the runtime's
    /// own `compactor_disclosure_message`: fires under the identical
    /// condition (`compactor_model` still `None` after every overlay, but a
    /// real compaction trigger IS configured, so compaction would otherwise
    /// have fired) at the point the host is about to apply — or, in this
    /// case, skip applying — the compaction flags to the dispatch.
    ///
    /// (Second review round) The original version gated on `context_window`
    /// alone, which left the absolute-threshold-only mode silent — the
    /// compaction trigger also fires on `threshold_tokens` with no window
    /// at all, and `CompactionDispatchArgs::from_profile` reads that field
    /// independently of `context_window`. (Third review round: NOT
    /// reachable on the bare `darkmux dispatch` path — that path builds a
    /// `default()` args struct, never `from_profile`, so `threshold_tokens`
    /// stays `None` there regardless of the profile; only `context_window`
    /// gets a profile-derived fallback, via `ensure_context_window`. The
    /// threshold-only arm is reachable through the paths that DO call
    /// `from_profile` — the lab providers that derive compaction from a
    /// profile up front, e.g. `coding_task`/`tool_bench`, and the loop
    /// override in `lab/loop_report.rs`, which applies its overrides on top
    /// of an already-`from_profile`-derived config.) A dispatch configured
    /// threshold-only with no compactor, on any of those paths, is exactly
    /// the long dispatch that would have compacted and now silently
    /// doesn't. Fires on EITHER trigger now;
    /// `None` only when a compactor is configured, or when neither trigger
    /// is set (nothing was ever going to compact either way).
    pub fn unset_compactor_warning(&self) -> Option<String> {
        if self.compactor_model.is_some() {
            return None;
        }
        match (self.context_window, self.threshold_tokens) {
            (None, None) => None,
            (Some(window), _) => Some(format!(
                "darkmux dispatch: no compactor is bound for this dispatch (`internal.utility` \
                 is unset, and no `profile.runtime.compaction` compactor was pinned) — \
                 compaction is OFF. The primary model's context window is {window} tokens; a \
                 long-running dispatch will grow its transcript against that window with only \
                 the runtime's built-in trim between it and overflow. (#2571)"
            )),
            (None, Some(threshold)) => Some(format!(
                "darkmux dispatch: no compactor is bound for this dispatch (`internal.utility` \
                 is unset, and no `profile.runtime.compaction` compactor was pinned) — \
                 compaction is OFF. This dispatch has an absolute compaction threshold of \
                 {threshold} tokens configured (no context window is known); a long-running \
                 dispatch will grow its transcript toward that count with only the runtime's \
                 built-in trim between it and overflow. (#2571)"
            )),
        }
    }
}

#[derive(Debug)]
pub struct DispatchResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// The session this dispatch ran under (`opts.session`).
    pub session_id: SessionId,
    /// The role execution this dispatch was: the id every one of its
    /// records names, and the address of the findings it recorded. `None`
    /// only for a result no local execution produced (a dispatch routed to
    /// a peer machine, whose records carry the peer's own ids).
    pub execution: Option<ExecutionId>,
    /// Host path where the internal runtime's `.darkmux-runtime/`
    /// bookkeeping landed (the dir mounted into the container at
    /// `/darkmux-out`). `None` when the dispatch path doesn't produce
    /// out-of-band bookkeeping (e.g. the unmanaged-endpoint single-shot path).
    pub out_dir: Option<PathBuf>,
    /// This dispatch's trajectory, as the live tailer folded it while the
    /// container ran: the dispatch's one reading of its trajectory. Callers
    /// take their counts from here and never re-read the trajectory from
    /// `out_dir`, which the model can write to. `None` when the dispatch path
    /// produces no trajectory (the single-shot and remote paths), or when the
    /// result was rebuilt from a crew-of-one step's packed output, which
    /// carries the envelope and not the fold.
    pub trajectory: Option<darkmux_trajectory::TrajectoryFold>,
}

/// Process-local monotonic counter — guarantees uniqueness for rapid
/// successive [`fresh_nonce`] calls in the same process even when the
/// wall-clock micros component collides (loops faster than the system clock).
static NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh nonce for an ad-hoc dispatch's session
/// ([`SessionId::adhoc`]): `<unix_micros>-<process_counter>`. The micros
/// distinguish calls across processes, the counter calls within one, so no
/// two calls return the same string (#88: a reused session pollutes one
/// task with another's context).
pub fn fresh_nonce() -> String {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{micros}-{counter}")
}

/// Resolve the path to the optional operator-identity file (#147).
/// Defaults to `<darkmux root>/identity.md`. The `DARKMUX_IDENTITY_PATH`
/// env var overrides — used by tests, also available for operators
/// with multi-user / multi-identity setups.
///
/// (#2450) The fallback routes through `paths::resolve` rather than straight
/// at `dirs::home_dir()`. This one is a READ, not a write, which makes it the
/// most privacy-bearing member of the class rather than the least: the file's
/// CONTENT is injected into the dispatch's system prompt, so before this fix a
/// `DARKMUX_HOME`-scoped install (a sandbox, a CI run, a second persona) read
/// the operator's REAL `~/.darkmux/identity.md` and sent it to the model.
/// Probed and confirmed broken before this fix.
///
/// `ForceUser`, deliberately — the operator's identity is user-global, and
/// `Auto` would silently switch personas based on which directory the process
/// happened to be standing in. `ForceUser` still honors `DARKMUX_HOME` (that
/// branch short-circuits ahead of the scope match), which is the bug fixed.
fn identity_path() -> Option<PathBuf> {
    // env(DARKMUX_IDENTITY_PATH) > config.dirs.identity > <darkmux root>/identity.md
    // (#661 Slice 3). Always `Some` since #2450 — `paths::resolve` has its own
    // no-HOME fallback, so the old "no HOME and no override" None arm is gone.
    // The Option is kept because callers already treat a missing path and a
    // missing FILE identically (the identity file is optional by design).
    darkmux_types::config_access::identity_path_override().or_else(|| {
        Some(
            darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser)
                .root
                .join("identity.md"),
        )
    })
}

/// Load the operator-identity content from `~/.darkmux/identity.md` if
/// present. Returns `Some(content)` when the file exists and is
/// non-empty, `None` otherwise. The file is optional — when absent, the
/// bootstrap-chatter pain class observed in the experiment surfaces
/// naturally and the operator can decide whether to author the file.
///
/// **Bounded scope** (#147): the identity file is intended for stable
/// operator-identity primitives — name, pronouns, timezone, work-mode
/// preference, language preference. Explicit non-goals: engagement
/// context (lives in dispatch messages per the engagement-not-CLI
/// doctrine), project-specific knowledge (lives in CLAUDE.md per
/// project), vision-bearing content (lives in the frontier orchestrator,
/// not in static files).
fn load_operator_identity() -> Option<String> {
    let path = identity_path()?;
    let content = fs::read_to_string(&path).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(content)
    }
}

/// Compute the "effective" system prompt for a role — the role's
/// authored .md prompt, optionally augmented with operator-identity
/// content from `~/.darkmux/identity.md` (#147).
///
/// When the identity file is absent or empty: returns the role prompt
/// unchanged. The bootstrap chatter the operator sees is the agent's
/// honest surfacing of the missing context.
///
/// When the identity file is present: appends an `## About the operator`
/// section to the role prompt. Called from `dispatch_internal::dispatch`
/// before the system prompt is sent to the runtime.
pub(crate) fn augment_prompt_with_identity(role_prompt: &str) -> String {
    match load_operator_identity() {
        Some(identity) => format!(
            "{role_prompt}\n\n---\n\n## About the operator\n\n{}\n",
            identity.trim_end()
        ),
        None => role_prompt.to_string(),
    }
}

/// Max chars of stderr carried in the dispatch-error flow record (#1042).
/// `pub(crate)` so the internal-runtime path reuses the same bound.
pub(crate) const STDERR_EXCERPT_MAX: usize = 4000;

/// TAIL excerpt of `content` to `max` chars (char-safe, never mid-UTF-8), with a
/// leading marker when truncated. Unlike [`cap_parent_output`] (a head), this
/// keeps the END — a failing process's actual error almost always lands at the
/// tail of stderr. `max == 0` means "no cap". Pure, for testability. (#1042)
/// `pub(crate)` so the internal-runtime path emits the same bounded excerpt.
pub(crate) fn tail_excerpt(content: &str, max: usize) -> String {
    let trimmed = content.trim_end();
    let n = trimmed.chars().count();
    if max == 0 || n <= max {
        return trimmed.to_string();
    }
    let tail: String = trimmed.chars().skip(n - max).collect();
    format!("[… stderr truncated, showing last {max} of {n} chars]\n{tail}")
}

/// Run a single dispatch end-to-end.
///
/// Local dispatch entry point. Runs the role through the in-house
/// container-bounded runtime on THIS machine. Never routes across the
/// fleet — the local-vs-remote routing decision lives in
/// `fleet::dispatch_routed` (#463 cycle-break: moved up so `crew` doesn't
/// depend on `fleet`). User-facing callers go through
/// `fleet::dispatch_routed`; the fleet runner (already on the chosen
/// machine) calls this directly.
pub fn dispatch(opts: DispatchOpts) -> Result<DispatchResult> {
    crate::dispatch_internal::dispatch(opts)
}

/// (#1698 Packet B) Container-free single-shot dispatch entry point — see
/// `dispatch_internal::dispatch_local_single_shot`'s own doc for the full
/// contract. A caller-injectable `local_dispatch` primitive for
/// `fleet::dispatch_routed_via` (the same substitution seam #1509 built
/// for `dispatch_as_crew_of_one`), never routed across the fleet itself.
pub fn dispatch_local_single_shot(opts: DispatchOpts) -> Result<DispatchResult> {
    crate::dispatch_internal::dispatch_local_single_shot(opts)
}

/// What a one-call dispatch with these options would send around the
/// message: the resolved model's declared context window and the system
/// prompt's length in UTF-8 bytes. `None` when the dispatch would not be one
/// call (the container path, a role that grants tools, a forced container),
/// where no completion cap is sent. See
/// `dispatch_internal::one_call_context`.
pub fn one_call_context(opts: &DispatchOpts) -> Result<Option<OneCallContext>> {
    crate::dispatch_internal::one_call_context(opts)
}

/// The window and prompt size of a one-call dispatch ([`one_call_context`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneCallContext {
    /// The selected model's id.
    pub model: String,
    /// The window the profile declares for that model, when it declares one.
    pub n_ctx: Option<u32>,
    /// The most output tokens the profile says that model may return in one
    /// reply, when it says.
    pub max_output_tokens: Option<u32>,
    /// The system prompt the call would send, in UTF-8 bytes.
    pub system_prompt_bytes: usize,
    /// The same system prompt, in characters.
    pub system_prompt_chars: usize,
}

/// (#1698 Packet B2 gate) True when a dispatch with this (role, profile)
/// would send the conversation off this machine (an unmanaged endpoint, other
/// than the default engine on loopback, #316) — the data-boundary question a caller
/// that COMPOSES its own payload must answer before assembling it. Fails
/// closed (unresolvable ⇒ `true`). See
/// `dispatch_internal::dispatch_leaves_this_machine`'s own doc.
pub fn dispatch_leaves_this_machine(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
) -> bool {
    crate::dispatch_internal::dispatch_leaves_this_machine(role_id, profile_name, config_path)
}

/// (#2917) The local LM Studio instance a dispatch would send to — see
/// `dispatch_internal::LocalTarget`.
pub use crate::dispatch_internal::LocalTarget;

/// (#2917) The local instance a dispatch with this (role, profile) would
/// send to, `None` when it targets no local instance (remote endpoint,
/// unresolvable). See `dispatch_internal::dispatch_local_target`'s own doc.
pub fn dispatch_local_target(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
) -> Option<LocalTarget> {
    crate::dispatch_internal::dispatch_local_target(role_id, profile_name, config_path)
}

/// (#2917) The machine utility model's instance, as a utility job addresses
/// it. See `dispatch_internal::utility_local_target`'s own doc.
pub fn utility_local_target(config_path: Option<&str>) -> Option<LocalTarget> {
    crate::dispatch_internal::utility_local_target(config_path)
}

/// (#3207) The machine utility binding with its endpoint. See
/// `dispatch_internal::resolve_utility_target_internal`'s own doc.
pub fn utility_target(config_path: Option<&str>) -> anyhow::Result<Option<crate::target::UtilityTarget>> {
    crate::dispatch_internal::resolve_utility_target_internal(config_path)
}

/// Outcome of the `dispatch()` routing-decision branch. Extracted as a
/// pure shape so the (Some(machine), local_machine_id) matrix is
/// unit-testable without filesystem / env-var setup. (Wave-E.7 #255)
#[derive(Debug, PartialEq)]
pub enum RoutingDecision {
    /// Run locally. `matches_was_explicit=true` when the operator
    /// passed `--machine` matching the local id (vs. the no-`--machine`
    /// case where local is the implicit default).
    Local { matches_was_explicit: bool },
    /// Route via the work queue to `target`. `local_unknown=true`
    /// signals the publisher couldn't resolve its own machine_id —
    /// caller should emit an operator-visible warning before routing.
    Remote { target: String, local_unknown: bool },
}

/// Emit a `dispatch route` flow record at the moment the routing decision
/// is made, under the dispatch's own session, so the topology UI pairs it with
/// the dispatch's later records.
///
/// After #590 the only routed path is explicit `--machine`
/// (`target_machine: Some(id)`, `decision: pinned`); the tier
/// auto-route arm was retired, so `decision: auto` no longer occurs.
pub fn emit_route_record(opts: &DispatchOpts, target_machine: Option<&str>) {
    let payload = build_route_payload(target_machine, opts.profile_name.as_deref());
    let _ = darkmux_flow::record(build_session_record(
        darkmux_flow::Level::Info,
        &opts.role_id,
        &opts.session,
        opts.phase_id.as_deref(),
        darkmux_flow::Payload::DispatchRoute(payload),
    ));
}

/// Construct the payload for a `dispatch route` flow record (#247
/// PR-C). Pure; testable in isolation. After #590 the payload carries
/// the advisory `target_machine` hint + the `decision` verdict only —
/// the former `role_tier` / `local_tier` fields are gone with tier
/// routing. `target_machine: Some(id)` signals an operator-pinned
/// explicit-machine dispatch; `None` is the local-fallthrough case (so
/// `decision` reduces to {`pinned`, `local`}). The #556 topology UI
/// previously colored edges by `role_tier`/`local_tier`; keeping
/// `target_machine` + `decision` is the agreed minimum the route record
/// must still carry.
///
/// (#2916 stage 2) A routed dispatch also carries `profile_address`, the
/// `profile@machine` it was sent as, so the sender's own record says what
/// it asked for. Token counts are never on the sender's records: the
/// machine that runs the model counts them (decision 6).
fn build_route_payload(target_machine: Option<&str>, profile: Option<&str>) -> darkmux_flow::payload::DispatchRoutePayload {
    darkmux_flow::payload::DispatchRoutePayload {
        target_machine: target_machine.map(str::to_string),
        decision: if target_machine.is_some() {
            darkmux_flow::payload::RouteDecision::Pinned
        } else {
            darkmux_flow::payload::RouteDecision::Local
        },
        profile_address: match (target_machine, profile) {
            (Some(t), Some(p)) => Some(format!("{p}@{t}")),
            _ => None,
        },
        step_id: None,
    }
}

/// Pure-function routing decision. `machine` is the operator's
/// `--machine` flag (None when omitted); `local_machine_id` is what
/// `flow::resolve_machine_id()` returned for the current process.
///
/// Decision matrix:
/// - `(None, _)` → Local (no override; existing local-path behavior)
/// - `(Some(t), Some(l))` where `t == l` → Local (matches_was_explicit=true)
/// - `(Some(t), Some(l))` where `t != l` → Remote (normal cross-machine)
/// - `(Some(t), None)` → Remote with `local_unknown=true` (operator-
///   visible warning; PR-C.3 review MEDIUM)
pub fn routing_decision(machine: Option<&str>, local_machine_id: Option<&str>) -> RoutingDecision {
    match (machine, local_machine_id) {
        (None, _) => RoutingDecision::Local {
            matches_was_explicit: false,
        },
        // (#2916) Machine names are ASCII case-insensitive: `--machine
        // MacBook-Pro` on the machine named `macbook-pro` runs here.
        (Some(t), Some(l)) if t.eq_ignore_ascii_case(l) => RoutingDecision::Local {
            matches_was_explicit: true,
        },
        (Some(t), Some(_)) => RoutingDecision::Remote {
            target: t.to_string(),
            local_unknown: false,
        },
        (Some(t), None) => RoutingDecision::Remote {
            target: t.to_string(),
            local_unknown: true,
        },
    }
}

/// (#1127) Max prompt-text length stamped on a `dispatch.start` record. The
/// full prompt is operator-useful run context (the viewer renders it as a
/// collapsed block), but an unbounded paste would bloat the per-day JSONL +
/// the Redis stream — so cap the EMITTED text. The cost is one capped string
/// per dispatch (start is one record per dispatch, not per turn). `prompt_chars`
/// always carries the FULL length, so the viewer detects truncation by
/// comparing it against the stored text's length.
pub(crate) const MAX_PROMPT_PAYLOAD_CHARS: usize = 16_000;

/// Char-safe truncation of a prompt for the `dispatch.start` payload.
pub(crate) fn capped_prompt(s: &str) -> String {
    s.chars().take(MAX_PROMPT_PAYLOAD_CHARS).collect()
}

/// The fields every crew-built record shares, laid over a record already
/// built for its session (or execution): the phase, the model, and the
/// payload with its step attributed. A payload that already names its step
/// keeps it, and one whose type has no `step_id` (or a session that is not a
/// step's) is unchanged.
fn crew_fields(
    base: darkmux_flow::FlowRecord,
    session: &SessionId,
    source: darkmux_flow::FlowSource,
    model: Option<&str>,
    phase_id: Option<&str>,
) -> darkmux_flow::FlowRecord {
    let mut record = darkmux_flow::FlowRecord {
        phase_id: phase_id.map(String::from),
        source: Some(source),
        model: model.map(String::from),
        ..base
    };
    if let (Some(step), Some(payload)) = (session.step_id(), record.payload.as_mut()) {
        payload.attribute_step(step);
    }
    record
}

/// Build a dispatch-stage flow record OF `execution` carrying `payload`, whose
/// action is the payload's (#204). The one builder of an execution's own
/// records: it stamps the execution the way
/// [`darkmux_flow::FlowRecord::for_execution`] does.
pub fn build_dispatch_record(
    level: darkmux_flow::Level,
    role_id: &str,
    session: &SessionId,
    execution: &ExecutionId,
    model: Option<&str>,
    phase_id: Option<&str>,
    payload: darkmux_flow::Payload,
) -> darkmux_flow::FlowRecord {
    let base = darkmux_flow::FlowRecord::for_execution_with(
        session,
        execution,
        level,
        darkmux_flow::Category::Work,
        darkmux_flow::Stage::Dispatch,
        payload,
        role_id,
    );
    crew_fields(base, session, darkmux_flow::FlowSource::CrewDispatch, model, phase_id)
}

/// Build a dispatch-stage flow record that is NOT of an execution: a route
/// decision, a radio route, a coder-phase lifecycle or step result. Its
/// action is not execution-grain, so it carries no execution id.
pub fn build_session_record(
    level: darkmux_flow::Level,
    handle: &str,
    session: &SessionId,
    phase_id: Option<&str>,
    payload: darkmux_flow::Payload,
) -> darkmux_flow::FlowRecord {
    let base = darkmux_flow::FlowRecord::for_session_with(
        session,
        level,
        darkmux_flow::Category::Work,
        darkmux_flow::Stage::Dispatch,
        payload,
        handle,
    );
    crew_fields(base, session, darkmux_flow::FlowSource::CrewDispatch, None, phase_id)
}

/// Build a telemetry flow record OF `execution` (#557 slice 2). Same shape
/// as `build_dispatch_record` but `category = Telemetry` and
/// the `source` is caller-supplied (`Detector`, `Runtime`, …) so the
/// observability viewer can discriminate telemetry sub-streams. The
/// payload carries the instrument-specific fields.
#[allow(clippy::too_many_arguments)]
pub fn build_telemetry_record(
    level: darkmux_flow::Level,
    source: darkmux_flow::FlowSource,
    role_id: &str,
    session: &SessionId,
    execution: &ExecutionId,
    model: Option<&str>,
    phase_id: Option<&str>,
    payload: darkmux_flow::Payload,
) -> darkmux_flow::FlowRecord {
    let base = darkmux_flow::FlowRecord::for_execution_with(
        session,
        execution,
        level,
        darkmux_flow::Category::Telemetry,
        darkmux_flow::Stage::Dispatch,
        payload,
        role_id,
    );
    crew_fields(base, session, source, model, phase_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_flow::payload::{
        DetectorKind, DetectorSeverity, DispatchEndPayload, DispatchStartPayload, TelemetryDetectorPayload,
        TelemetryRuntimePayload,
    };

    /// A cycle finding carrying `detail`, with nothing else set.
    fn cycle_finding(detail: &str) -> TelemetryDetectorPayload {
        TelemetryDetectorPayload::new(DetectorKind::Cycle, DetectorSeverity::Warn, detail.to_string())
    }

    /// An empty `dispatch.start` payload.
    fn start() -> darkmux_flow::Payload {
        darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default())
    }
    use tempfile::TempDir;

    // ─── #1042 stderr tail excerpt for the dispatch-error record ───────
    #[test]
    fn tail_excerpt_keeps_the_tail_with_marker_when_truncated() {
        let s: String = ('a'..='z').cycle().take(100).collect(); // 100 ASCII chars
        let out = tail_excerpt(&s, 10);
        assert!(
            out.starts_with("[… stderr truncated, showing last 10 of 100 chars]\n"),
            "expected truncation marker, got: {out}"
        );
        assert!(out.ends_with(&s[s.len() - 10..]), "expected the last 10 chars");
    }

    #[test]
    fn tail_excerpt_returns_full_trimmed_when_under_cap() {
        // trailing whitespace trimmed; no marker when within the cap.
        assert_eq!(tail_excerpt("boom: exit 2\n\n", 4000), "boom: exit 2");
    }

    #[test]
    fn tail_excerpt_zero_means_no_cap() {
        assert_eq!(tail_excerpt("x\n", 0), "x");
    }

    #[test]
    fn tail_excerpt_is_char_safe_on_multibyte() {
        // The tail must fall on a char boundary — never panic / split a UTF-8
        // scalar. "héllo wörld 日本語" is 15 chars; last 3 = 日本語.
        let out = tail_excerpt("héllo wörld 日本語", 3);
        assert!(out.starts_with("[… stderr truncated, showing last 3 of 15 chars]\n"));
        assert!(out.ends_with("日本語"));
    }

    #[test]
    fn tail_excerpt_no_marker_at_exact_cap() {
        assert_eq!(tail_excerpt("abcde", 5), "abcde"); // n == max → no truncation
    }

    // ─── #590 apply_utility_model overlay ─────────────────────────────

    #[test]
    fn apply_utility_model_sets_compactor_when_unset() {
        let mut c = CompactionDispatchArgs::default();
        assert!(c.compactor_model.is_none());
        c.apply_utility_model(Some("darkmux:util-4b"));
        assert_eq!(c.compactor_model.as_deref(), Some("darkmux:util-4b"));
    }

    #[test]
    fn apply_utility_model_does_not_override_a_pinned_compactor() {
        let mut c = CompactionDispatchArgs {
            compactor_model: Some("operator-pinned".into()),
            ..Default::default()
        };
        c.apply_utility_model(Some("darkmux:util-4b"));
        assert_eq!(c.compactor_model.as_deref(), Some("operator-pinned"));
    }

    #[test]
    fn apply_utility_model_none_leaves_compactor_unset() {
        let mut c = CompactionDispatchArgs::default();
        c.apply_utility_model(None);
        assert!(c.compactor_model.is_none());
    }

    // ─── MUST FIX 1 (#2571 follow-up): host-side unset-compactor warning ──

    #[test]
    fn unset_compactor_warning_fires_when_no_compactor_and_a_window_is_set() {
        let c = CompactionDispatchArgs {
            context_window: Some(101_000),
            ..Default::default()
        };
        let msg = c
            .unset_compactor_warning()
            .expect("no compactor + a real context window must warn");
        assert!(msg.contains("101000"), "warning must name the window: {msg}");
        assert!(
            msg.to_ascii_lowercase().contains("compaction is off"),
            "warning must say plainly that compaction is off: {msg}"
        );
    }

    #[test]
    fn unset_compactor_warning_silent_when_a_compactor_is_bound() {
        let mut c = CompactionDispatchArgs {
            context_window: Some(101_000),
            ..Default::default()
        };
        c.apply_utility_model(Some("darkmux:util-4b"));
        assert_eq!(c.unset_compactor_warning(), None);
    }

    #[test]
    fn unset_compactor_warning_silent_when_no_context_window() {
        let c = CompactionDispatchArgs::default();
        assert_eq!(c.unset_compactor_warning(), None);
    }

    /// (Second review round) The threshold-only reachable case: on a
    /// `from_profile`-derived config, an endpoint-bearing primary (or any
    /// profile with no declared `n_ctx`) leaves `context_window` `None`,
    /// but `threshold_tokens` is read independently from
    /// `profile.runtime.compaction.threshold_tokens` — a real, reachable
    /// compaction trigger on the paths that call `from_profile` (the lab
    /// providers that derive compaction from a profile up front, and the
    /// loop override in `lab/loop_report.rs`; the bare `darkmux dispatch`
    /// path never reads `threshold_tokens` from the profile at all — see
    /// this struct's doc) — one the pre-fix version of this function stayed
    /// silent about.
    #[test]
    fn unset_compactor_warning_fires_when_no_compactor_and_only_a_threshold_is_set() {
        let c = CompactionDispatchArgs {
            threshold_tokens: Some(30_000),
            ..Default::default()
        };
        let msg = c
            .unset_compactor_warning()
            .expect("no compactor + an absolute threshold must warn, even with no window");
        assert!(msg.contains("30000"), "warning must name the threshold: {msg}");
        assert!(
            msg.to_ascii_lowercase().contains("compaction is off"),
            "warning must say plainly that compaction is off: {msg}"
        );
    }

    // ─── #557 slice 2 build_telemetry_record ──────────────────────────

    /// `build_telemetry_record` differs from the work-category dispatch
    /// builder in exactly two fields: `category = Telemetry` and a
    /// caller-supplied `source`. Everything else (tier=Local,
    /// stage=Dispatch, handle=role_id, session_id, model, payload) is
    /// copied verbatim. This asserts the discriminating fields plus the
    /// payload round-trip.
    #[test]
    fn build_telemetry_record_has_telemetry_category_and_caller_source() {
        let payload = cycle_finding("`read` called 3× in the last 10 tool calls");
        let rec = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            None,
            darkmux_flow::Payload::TelemetryDetector(payload.clone()),
        );

        assert!(matches!(rec.category, darkmux_flow::Category::Telemetry));
        assert_eq!(rec.source, Some(darkmux_flow::FlowSource::Detector));
        assert!(matches!(rec.tier, darkmux_flow::Tier::Darkmux));
        assert!(matches!(rec.stage, darkmux_flow::Stage::Dispatch));
        assert_eq!(rec.handle, "coder");
        assert_eq!(rec.session_id, Some(crate::test_session("sess-1").wire()));
        assert_eq!(rec.model.as_deref(), Some("darkmux:qwen3.6"));
        assert_eq!(rec.payload_json(), serde_json::to_value(&payload).unwrap());
    }

    /// The observability viewer discriminates telemetry sub-streams on
    /// the *serialized* `category` + `source` strings. Confirm a
    /// telemetry record serializes to `"category":"telemetry"` and
    /// `"source":"detector"` (the wire-level contract the demo viewer
    /// keys on; it then aliases `payload` → `fields` client-side).
    #[test]
    fn telemetry_record_serializes_with_telemetry_category_and_detector_source() {
        let rec = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            darkmux_flow::Payload::TelemetryDetector(cycle_finding("x")),
        );
        let v = serde_json::to_value(&rec).unwrap();
        assert_eq!(v["category"], "telemetry");
        assert_eq!(v["source"], "detector");
        // payload (aliased to `fields` viewer-side) round-trips on the wire.
        assert_eq!(v["payload"]["kind"], "cycle");
    }

    // ─── #247 PR-C build_route_payload (post-#590 single-stream shape) ─

    /// Local-fallthrough payload — no target_machine; decision="local".
    /// After #590 the tier auto-route arm is gone, so the no-target case
    /// is the local-dispatch verdict (not "auto-route"). The payload no
    /// longer carries role_tier / local_tier.
    #[test]
    fn build_route_payload_no_target_has_local_decision() {
        let p = serde_json::to_value(build_route_payload(None, None)).unwrap();
        assert_eq!(p["target_machine"], serde_json::Value::Null);
        assert_eq!(p["decision"], "local");
        assert!(
            p.get("role_tier").is_none(),
            "role_tier dropped with tier routing (#590)"
        );
        assert!(
            p.get("local_tier").is_none(),
            "local_tier dropped with tier routing (#590)"
        );
    }

    /// Pinned payload — operator-supplied advisory target_machine;
    /// decision="pinned". The explicit-machine path still emits a
    /// dispatch route record so the audit trail (and the #556 topology
    /// UI) capture that the operator made the decision (not the
    /// substrate).
    #[test]
    fn build_route_payload_pinned_has_target_and_pinned_decision() {
        let p = serde_json::to_value(build_route_payload(Some("laptop"), None)).unwrap();
        assert_eq!(p["target_machine"], "laptop");
        assert_eq!(p["decision"], "pinned");
    }

    /// Minimum #556-coordination shape: every route record carries
    /// exactly `target_machine` + `decision` and nothing tier-shaped.
    #[test]
    fn build_route_payload_minimum_shape_is_target_and_decision() {
        let p = serde_json::to_value(build_route_payload(Some("studio"), None)).unwrap();
        let obj = p.as_object().expect("route payload is a JSON object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["decision", "target_machine"]);
    }

    /// (#2916 stage 2) A dispatch sent as `profile@machine` records the
    /// address it asked for (additive; a local dispatch carries none), and
    /// never a token count: the machine that runs the model counts tokens.
    #[test]
    fn build_route_payload_records_the_profile_address_of_a_routed_dispatch() {
        let p = serde_json::to_value(build_route_payload(Some("studio"), Some("host"))).unwrap();
        assert_eq!(p["profile_address"], "host@studio");
        let mut keys: Vec<&str> = p.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["decision", "profile_address", "target_machine"], "no token fields on the sender's record");
        assert!(build_route_payload(None, Some("host")).profile_address.is_none(), "a local dispatch has no address");
    }

    // ─── routing_decision (Wave-E.7 #255) ─────────────────────────────

    #[test]
    fn routing_decision_compares_machine_names_case_insensitively() {
        assert_eq!(
            routing_decision(Some("MacBook-Pro"), Some("macbook-pro")),
            RoutingDecision::Local { matches_was_explicit: true }
        );
    }

    #[test]
    fn routing_decision_no_machine_is_local() {
        assert_eq!(
            routing_decision(None, Some("laptop")),
            RoutingDecision::Local {
                matches_was_explicit: false
            }
        );
        assert_eq!(
            routing_decision(None, None),
            RoutingDecision::Local {
                matches_was_explicit: false
            }
        );
    }

    #[test]
    fn routing_decision_machine_matches_local_is_local_explicit() {
        assert_eq!(
            routing_decision(Some("laptop"), Some("laptop")),
            RoutingDecision::Local {
                matches_was_explicit: true
            }
        );
    }

    #[test]
    fn routing_decision_machine_differs_is_remote_known_local() {
        assert_eq!(
            routing_decision(Some("studio"), Some("laptop")),
            RoutingDecision::Remote {
                target: "studio".to_string(),
                local_unknown: false,
            }
        );
    }

    #[test]
    fn routing_decision_machine_set_but_local_unknown_warns() {
        // The case PR-C.3 review M flagged: DARKMUX_MACHINE_ID unset +
        // hostname failure means we can't tell if --machine matches
        // local. Route via queue + signal the warning condition.
        assert_eq!(
            routing_decision(Some("studio"), None),
            RoutingDecision::Remote {
                target: "studio".to_string(),
                local_unknown: true,
            }
        );
    }

    #[test]
    #[serial_test::serial]
    fn augment_prompt_with_identity_passes_through_when_file_absent() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        // Point at a non-existent file so the lookup misses cleanly.
        unsafe {
            std::env::set_var(
                "DARKMUX_IDENTITY_PATH",
                tmp.path().join("does-not-exist.md"),
            );
        }

        let augmented = augment_prompt_with_identity("# Role\n\nyou are X");
        assert_eq!(augmented, "# Role\n\nyou are X");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn augment_prompt_with_identity_appends_section_when_file_present() {
        let tmp = TempDir::new().unwrap();
        let identity_path = tmp.path().join("identity.md");
        fs::write(
            &identity_path,
            "Name: Kain.\nPronouns: He/Him.\nTimezone: Asia/Kuala_Lumpur.\n",
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        unsafe {
            std::env::set_var("DARKMUX_IDENTITY_PATH", &identity_path);
        }

        let augmented = augment_prompt_with_identity("# Role\n\nyou are X");
        // Role prompt preserved verbatim at the start.
        assert!(
            augmented.starts_with("# Role\n\nyou are X"),
            "got: {augmented}"
        );
        // About-the-operator section appended.
        assert!(
            augmented.contains("## About the operator"),
            "got: {augmented}"
        );
        // Identity content present.
        assert!(augmented.contains("Name: Kain"), "got: {augmented}");
        assert!(augmented.contains("Asia/Kuala_Lumpur"), "got: {augmented}");
        // Separator between role prompt and identity.
        assert!(augmented.contains("\n\n---\n\n"), "got: {augmented}");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn augment_prompt_with_identity_treats_empty_file_as_absent() {
        let tmp = TempDir::new().unwrap();
        let identity_path = tmp.path().join("identity.md");
        fs::write(&identity_path, "   \n  \n").unwrap();
        let prev = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        unsafe {
            std::env::set_var("DARKMUX_IDENTITY_PATH", &identity_path);
        }

        let augmented = augment_prompt_with_identity("# Role\n\nyou are X");
        // Empty/whitespace identity file = no augmentation. Operator
        // hasn't actually authored content, so we don't fabricate a section.
        assert_eq!(augmented, "# Role\n\nyou are X");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
    }

    /// (#2450) `identity_path()`'s built-in default must scope under
    /// `DARKMUX_HOME`. Probed before the fix and confirmed broken: with
    /// `DARKMUX_HOME` pointed at a throwaway root and no
    /// `DARKMUX_IDENTITY_PATH` override, it still resolved to the operator's
    /// REAL `~/.darkmux/identity.md` — whose CONTENT this module injects into
    /// the dispatch system prompt, so the leak was of the operator's own
    /// identity text into a scoped install's model calls.
    #[test]
    #[serial_test::serial]
    fn identity_path_honors_darkmux_home() {
        let tmp = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_id = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        unsafe {
            std::env::remove_var("DARKMUX_IDENTITY_PATH");
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let got = identity_path();
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_id {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
        assert_eq!(
            got,
            Some(tmp.path().join("identity.md")),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    /// A record under a step session names its step as `payload.step_id`,
    /// so a reader never parses the session to find it; any other session
    /// adds nothing, and a payload that already names a step keeps it.
    #[test]
    fn a_step_sessions_records_name_their_step() {
        let step = SessionId::step(crate::test_run(), "s1");
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &step, &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            start(),
        );
        assert_eq!(rec.payload_json()["step_id"], "s1");
        let usage = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Tokens,
            "coder",
            &step, &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            darkmux_flow::Payload::TelemetryTokens(darkmux_flow::payload::UsagePayload {
                step_id: Some("named".to_string()),
                ..Default::default()
            }),
        );
        assert_eq!(usage.payload_json()["step_id"], "named", "an explicit step is kept");
        let task = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &SessionId::task(crate::test_run(), "t1"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            start(),
        );
        assert!(task.payload_json().get("step_id").is_none(), "a task session names no step");
    }

    // ─── #88: a fresh nonce per ad-hoc dispatch ────────────────────────────

    #[test]
    fn fresh_nonce_is_micros_and_counter() {
        let nonce = fresh_nonce();
        let parts: Vec<&str> = nonce.split('-').collect();
        assert_eq!(parts.len(), 2, "expected <micros>-<counter>, got {nonce:?}");
        let micros: u128 = parts[0].parse().expect("micros should parse as u128");
        let _counter: u64 = parts[1].parse().expect("counter should parse as u64");
        // Plausibly-recent timestamp (post-2020-01-01 in micros).
        assert!(micros > 1_577_836_800_000_000, "after 2020-01-01 (micros), got {micros}");
    }

    #[test]
    fn fresh_nonce_never_repeats_under_rapid_calls() {
        // Microsecond resolution alone collides in a tight loop; the
        // counter is what keeps 50 back-to-back calls distinct (#88).
        let nonces: std::collections::HashSet<String> = (0..50).map(|_| fresh_nonce()).collect();
        assert_eq!(nonces.len(), 50, "50 rapid calls must produce 50 distinct nonces");
    }

    // ─── build_dispatch_record (Phase 2 of #104) ──────────────────────────

    #[test]
    fn dispatch_record_carries_role_id_session_and_local_tier() {
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("crew-dispatch-coder-12345-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6-35b-a3b"),
            None,
            start(),
        );
        assert_eq!(rec.action, darkmux_flow::FlowAction::DispatchStart);
        assert_eq!(rec.handle, "coder");
        assert_eq!(
            rec.session_id,
            Some(crate::test_session("crew-dispatch-coder-12345-1").wire())
        );
        assert_eq!(rec.source, Some(darkmux_flow::FlowSource::CrewDispatch));
        assert_eq!(rec.model.as_deref(), Some("darkmux:qwen3.6-35b-a3b"));
        assert!(matches!(rec.tier, darkmux_flow::Tier::Darkmux));
        assert!(matches!(rec.stage, darkmux_flow::Stage::Dispatch));
        assert!(matches!(rec.category, darkmux_flow::Category::Work));
        // No phase passed, none stamped. A real phase-bound dispatch passes
        // the resolved mission/phase (#714).
        assert!(rec.phase_id.is_none());
        // ts is set to a non-empty UTC datetime string.
        assert!(!rec.ts.is_empty());
        assert!(rec.ts.ends_with('Z'), "ts should be UTC: {}", rec.ts);
    }

    /// The one builder of an execution's records stamps the execution; the
    /// builder of a record that is not of one stamps none.
    #[test]
    fn the_execution_builders_stamp_the_execution_and_the_session_builder_stamps_none() {
        let session = crate::test_session("s-exec");
        let execution = ExecutionId::mint();
        let dispatch = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &session,
            &execution,
            None,
            None,
            start(),
        );
        let telemetry = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Tokens,
            "coder",
            &session,
            &execution,
            None,
            None,
            darkmux_flow::Payload::TelemetryTokens(Default::default()),
        );
        assert_eq!(dispatch.execution_id.as_ref(), Some(&execution));
        assert_eq!(telemetry.execution_id.as_ref(), Some(&execution));
        let route = build_session_record(
            darkmux_flow::Level::Info,
            "coder",
            &session,
            None,
            darkmux_flow::Payload::DispatchRoute(build_route_payload(None, None)),
        );
        assert!(route.execution_id.is_none(), "a route decision is not a record of an execution");
    }

    #[test]
    fn dispatch_record_omits_model_when_none() {
        // None model => field is absent from serialized JSON entirely
        // (per `skip_serializing_if = "Option::is_none"`). Old viewers
        // tolerate the absent field; new viewers render "model: unknown"
        // or similar.
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("session-no-model"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            start(),
        );
        assert!(rec.model.is_none());
        let json = serde_json::to_string(&rec).unwrap();
        assert!(
            !json.contains("\"model\""),
            "absent field should serialize away: {json}"
        );
    }

    #[test]
    fn dispatch_record_with_payload_stamps_mission_and_phase() {
        // (#714) A phase-bound dispatch threads its mission/phase onto
        // every flow record so the observability view groups the dispatch
        // under its mission. The viewer keys the mission crumb/panel on
        // `mission_id`; without this the records were ungrouped.
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::mission_test_session("pre-1.0-compat-sweep", "crew-dispatch-coder-99-internal"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            Some("s694-profiles-schema"),
            start(),
        );
        assert_eq!(rec.mission_id.as_deref(), Some("pre-1.0-compat-sweep"));
        assert_eq!(rec.phase_id.as_deref(), Some("s694-profiles-schema"));
    }

    #[test]
    fn dispatch_record_with_payload_omits_mission_when_not_phase_bound() {
        // A one-off dispatch (no phase) carries neither field — they
        // serialize away (skip_serializing_if), so old viewers and the
        // ungrouped-session rendering are untouched.
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("crew-dispatch-coder-99-internal"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            None,
            start(),
        );
        assert!(rec.mission_id.is_none());
        assert!(rec.phase_id.is_none());
        let json = serde_json::to_string(&rec).unwrap();
        assert!(
            !json.contains("mission_id") && !json.contains("phase_id"),
            "absent mission/phase should serialize away: {json}"
        );
    }

    #[test]
    fn telemetry_record_with_payload_stamps_mission_and_phase() {
        // Telemetry siblings (runtime turns, CPU samples, detector events)
        // group under the mission too — same wire as the work records.
        let rec = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Runtime,
            "coder",
            &crate::mission_test_session("pre-1.0-compat-sweep", "sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            Some("s694-profiles-schema"),
            darkmux_flow::Payload::TelemetryRuntime(TelemetryRuntimePayload { turns: 9, step_id: None, context: None }),
        );
        assert_eq!(rec.mission_id.as_deref(), Some("pre-1.0-compat-sweep"));
        assert_eq!(rec.phase_id.as_deref(), Some("s694-profiles-schema"));
    }

    #[test]
    fn dispatch_record_error_level_serializes_distinctly() {
        // Error-level records render differently in the viewer (red tag,
        // not green). Lock the error level on dispatch_error so the
        // failure path is visually distinct from completion.
        let ok = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("session-abc"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:foo"),
            None,
            darkmux_flow::Payload::DispatchComplete(DispatchEndPayload::new(0)),
        );
        let err = build_dispatch_record(
            darkmux_flow::Level::Error,
            "coder",
            &crate::test_session("session-abc"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:foo"),
            None,
            darkmux_flow::Payload::DispatchError(DispatchEndPayload::new(0)),
        );
        assert!(matches!(ok.level, darkmux_flow::Level::Info));
        assert!(matches!(err.level, darkmux_flow::Level::Error));
        // Same session_id so the viewer pairs them — this is the contract
        // that makes computeDispatchDurations() work for the failure path
        // too (an erroring dispatch still has a wall-clock arc).
        assert_eq!(ok.session_id, err.session_id);
    }
}

#[cfg(test)]
mod action_vocabulary_conformance {
    //! (#1852) The dispatch bookends a record this crate emits carry the ONE
    //! wire spelling, read back through the same reader every consumer uses.
    use super::*;

    #[test]
    fn a_dispatch_bookend_serializes_dotted_and_reads_back_as_itself() {
        use darkmux_flow::payload::{DispatchEndPayload, DispatchStartPayload};
        for (payload, wire) in [
            (darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()), "dispatch.start"),
            (darkmux_flow::Payload::DispatchComplete(DispatchEndPayload::new(0)), "dispatch.complete"),
            (darkmux_flow::Payload::DispatchError(DispatchEndPayload::new(0)), "dispatch.error"),
        ] {
            let action = payload.action();
            let rec = build_dispatch_record(
                darkmux_flow::Level::Info, "coder", &crate::test_session("sess-1"), &darkmux_types::execution_id::ExecutionId::mint(), Some("m"), None, payload,
            );
            let line = serde_json::to_string(&rec).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["action"], wire);
            assert_eq!(darkmux_flow::reader::parse_record(&line).unwrap().action, action);
        }
    }
}
