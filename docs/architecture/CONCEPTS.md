# darkmux concepts: the source of truth

**Status:** living reference · **Last verified against code:** 2026-06-01 (`main`)

This is the canonical model of *what darkmux is made of*: role families, the
mission/phase lifecycle, the internal runtime, telemetry, and the flow stream.
Guides, the README, and agent doctrine should defer to this doc when they
describe a concept; if another doc contradicts it, this doc (and the code it
cites) wins, and the other doc is the bug.

### How to read this doc

Every concrete claim cites the code it comes from (`path:line`), so the doc is
self-verifying. If a citation no longer matches, the doc has drifted, and that's
a bug to fix, not a footnote. The one discipline that matters most here:

> **Shipped vs. planned is load-bearing.** A capability described in the present
> tense is in the current binary. Anything not yet built lives in
> [§8 Planned](#8-planned-not-yet-shipped), clearly fenced and issue-linked.
> This doc never describes unbuilt work as if it ships today. That's the
> failure mode it exists to prevent.

When in doubt, the code is the source of truth (per `CLAUDE.md`). This doc is the
*map*; the crates are the *territory*.

---

## 1. What darkmux is

darkmux is a Rust CLI for operators running local LLMs on Apple Silicon.
It does three things:

1. **Mission orchestrator.** Config-defined missions launched with
   `darkmux mission launch <config>` run as a live task graph: *utility* and
   *specialist* agents work the phases, each seat local or cloud, every
   dispatch gated on operator sign-off, every dispatch recorded to an
   auditable flow stream. `darkmux dispatch <role>` is the task-grain entry
   point. The 2.0 headline.
2. **Lab harness.** `darkmux lab run <workload>` dispatches a workload and
   records timing + trajectory + verify outcome, so empirical claims are
   reproducible.
3. **Model residency (internal).** A dispatch loads the model stack a named
   profile declares (model + context length + compaction settings), under the
   resident budget. This is the founding profile multiplexer, now internal to
   gestalt: the operator declares profiles; the `swap` verb that drove it by
   hand retired in 2.0 (#1426).

The strategic reasoning loop lives in your **frontier orchestrator** (Claude
Code today). darkmux operates the local tier as a self-contained capability the
frontier dispatches to. The rest of this doc is the vocabulary that makes that
division of labor concrete.

---

## 2. Role families: specialist vs utility

darkmux defines exactly **two** crew role families. The defining axis is
**scope**: a *specialist* works the **mission/phases** (the deliverable); a
*utility* role supports the **runtime**, outside mission scope (compaction,
radio routing). The family also governs **how a role is
dispatched** (the table below). Bias toward utility for as much outside-mission
work as possible, so the runtime isn't loading extra models for support
tasks.

| Family | What it is | Dispatch shape |
|---|---|---|
| **specialist** | Works the mission/phases; judgment-dependent, multi-turn agent-loop roles (coder, code-reviewer, analyst). Free-form output. | Runs the full agent loop; the autonomous-dispatch preamble (`templates/builtin/AUTONOMOUS_DISPATCH_PREAMBLE.md`) is prepended to the system prompt. |
| **utility** | Supports the runtime, outside mission scope: `radio-router` today, plus compaction (a runtime function, #590). Bounded I/O, structured output, no agent loop. | A single bounded transform; no preamble. |

- The family is carried by the optional `role_family` field on a role manifest
  (`crates/darkmux-crew/src/types.rs:116-129`).
- `is_specialist()` returns `true` for any role whose `role_family` is **not**
  explicitly `"utility"`; an absent field defaults to specialist
  (`crates/darkmux-crew/src/types.rs:168-170`).
- **radio-router is the single built-in utility role today** (the
  `mission-compiler` and `scribe` roles were removed in 5.0, #2912/#2913). It
  is the only built-in with `role_family: "utility"`; every other built-in
  declares `role_family: "specialist"` explicitly (the absent-field default
  only matters for operator-authored roles)
  (`templates/builtin/roles/radio-router.json`; `crates/darkmux-crew/src/loader.rs`).

### "utility" is a role *family*, not "the compaction role"

A utility role is defined by its **scope** (supporting the runtime outside
mission work) and typically carries a bounded work shape (structured I/O, low
per-call failure cost). The radio router maps one message onto a closed
command catalog; the same family is home to (in transition, #590) compaction. The util tier is a baked-in
runtime **affordance**: the runtime can always summon a util model for these
built-in tasks. Which model is config; whether it's resident is
resource-dependent. Compaction is one of N such tasks, not the definition of
"utility."

### The compactor: runtime function today, utility role in transition (#590)

Compaction runs *inside* the agent loop (§5), and **today** there is no
`compactor` crew role. The built-in roles (`coder`, `code-reviewer`, `analyst`,
`crawler`, `reviewer`, `pr-reviewer`, `design-reviewer`, `test-designer`, and
the radio and tool-bench seats)
include none named `compactor` (`crates/darkmux-crew/src/loader.rs`); the compactor model is
selected via the `ModelRole::Compactor` slot in the profile
(`crates/darkmux-types/src/lib.rs`).

> **Direction (#590):** that coupling is being undone. The compactor becomes a
> standalone **utility role** (alongside `radio-router`); its model
> is registered via the `[internal] utility` binding (#450) instead of a
> `ModelRole::Compactor` profile slot; and `ModelRole` is removed, so a
> **profile becomes a wrapper for its models' capabilities**, not a
> `Primary`+`Compactor` stack. The runtime keeps a built-in *affordance* to
> summon the util model for compaction (and estimation, planning, …).

### Legacy `admin` is rejected, with no compat alias

The role family was renamed from `admin` to `utility`. The loader **rejects**
`role_family: "admin"` at load time via `validate_role_family()`, with distinct
operator-actionable error messages for user-authored vs. built-in manifests
(`crates/darkmux-crew/src/loader.rs:379-398`). There is no compatibility alias:
the rename shipped before 1.0.0 under the pre-1.0 ship-cleanly posture, and the
loader keeps rejecting the retired name for forward-compat.

---

## 3. Mission → Crew → Phase

The structured-work model. **Note the actual field shapes**: this is where
informal summaries tend to drift.

### Mission

A mission groups a body of work. Its fields
(`crates/darkmux-crew/src/types.rs:267-318`):

- `id`, `description`
- `status`: `Active` / `Finalized` / `Aborted` (default `Active`; `Finalized`
  was `Closed` before 5.0, named for the `mission finalize` verb)
- `phase_ids: Vec<String>`
- timestamps: `created_ts`, `started_ts`, `finalized_ts`

There is **no `scope` field and no `goal` field**: a mission carries a
`description`, not a separate goal/scope pair. "Scope" appears in the codebase
only in comments, referring to the filesystem working directory (`--workdir`),
never as a mission attribute. This is
deliberate: per `CLAUDE.md`, engagement context (the *why*, local-vs-fleet
framing, nuance) lives in the frontier orchestrator and the input prose. It is
**by design not a CLI field**. The mission carries structure the local tier can
act on; the engagement-level intent stays with the frontier.

### Crew

A crew is a **static manifest**: `id`, `description`, and
`members: Vec<CrewMember>` where each member is `{ role_id, position }`
(`Lead`/`Support`) (`crates/darkmux-crew/src/types.rs:284-290`). Crews are
indexed and queryable.

**Crews are not dynamically composed per mission today.** A mission has no
`crew_id` field; `darkmux dispatch <role> "<message>" --profile <p>@<machine>`
takes an explicit role and submits that one role execution to the named
machine, which runs it if its allow-list trusts the sender (#2916). The
operator names the role per dispatch; dynamic per-mission crew assembly is
[planned](#8-planned-not-yet-shipped), not shipped.

### Phase

A phase is one unit of work within a mission. Its fields
(`crates/darkmux-crew/src/types.rs:339-366`):

- `id`, `mission_id`, `description`
- `status`: `Planned` / `Running` / `Complete` / `Abandoned` (default `Planned`)
- timestamps: `created_ts`, `started_ts`, `completed_ts`, `abandoned_ts`

A phase has no `depends_on`: phases run in list order, and a task can depend on
a task in an earlier phase.

There is **no `estimate`, `assignee`, or `burn-down` field** on a phase.
Burn-down/remaining-work tracking is [planned](#8-planned-not-yet-shipped).

### Lifecycle state machines

- **Mission:** `Active → Finalized | Aborted` (terminal). `mission launch`
  creates and starts it; the operator's verbs are the two terminals,
  `finalize` (success: drive non-terminal phases → Complete, tear down
  worktrees, mission → Finalized) and `abort` (kill: phases → Abandoned, the
  same teardown, and the unsaved work of phases that were open goes too). Each persisted with operator reasoning.
  Ctrl-C (or a kill signal) on the launch records the same `Aborted` and `Abandoned`, and tears nothing down. (The hand-built
  `start`, `pause` and `resume` verbs were removed in 5.0, #2954.)
- **Phase:** `Planned → Running → Complete | Abandoned`. Phase status is
  **derived by the mission graph** and reconciled by `mission finalize` /
  `mission abort` (#1463 retired the manual `phase start/complete/abandon`
  verbs; the graph, not the operator, drives per-phase transitions now).

A mission's phases come only from its mission config: `mission add-phase` was
removed in 5.0 (#2954), so write or edit the config and `mission launch` it.

---

## 4. Dispatch verbs

The AI-built-in verbs compose CLI primitives with utility/specialist dispatches.
All of the following are **shipped**:

| Verb | What it does | Where |
|---|---|---|
| `darkmux mission launch <config>` | Mints a running mission instance from a mission CONFIG (built-in, or one written at `~/.darkmux/mission-configs/<id>.json`) and drives it as a task graph, every dispatch gated on operator sign-off (#1284 Packet 4a). The `mission propose` verb that used to draft a config from unstructured intent was removed in 5.0 (#2912); the frontier orchestrator writes the config. | `src/mission_launch.rs` |
| `darkmux mission launch review` | The code-review mission (#2310 P4d): one diff-scoped `plan.sites` task per rule, one reviewer dispatch per planned unit, an optional gated mod, then a rendered GitHub review payload. A config on the crawl's shared blocks — no launcher of its own (the bespoke funnel and its ten `review.*` step kinds were deleted). The coder-phase pipeline still runs its own in-gate `code-reviewer` QA pass (`src/coder_phase.rs`). | `templates/builtin/mission-configs/review.json`; `crates/darkmux-lab/src/crawl/` |
| `darkmux dispatch <role>` | Single-turn dispatch to a named role through the internal runtime. With `--profile <p>@<machine>` it is submitted to that machine's fleet listener (#2916), which runs it if its allow-list trusts the sender; `--no-wait` returns once it is accepted. (`mission dispatch` was removed in 5.0, #2954.) | see `CLAUDE.md` → operator-facing commands |

The **operator sign-off on every `mission launch` dispatch** is the sovereignty
contract in action: darkmux proposes the next step; the operator approves before
anything runs.

---

## 5. The internal runtime + compaction

`darkmux dispatch` and `darkmux lab run` use the **internal runtime**:
an in-house Rust agent loop (`runtime/src/loop_runner.rs`) in the sandbox
`runtime.sandbox` names (by default Seatbelt on a Mac, Landlock on a Linux whose
kernel can run it, a per-dispatch `darkmux-runtime` Docker container elsewhere).

### Compaction is a runtime primitive, not a crew role

Compaction runs *inside* the agent loop, invoked synchronously after each
tool-call turn (`runtime/src/loop_runner.rs:826-849`). It is not a separately
dispatched role. Two strategies (`runtime/src/compaction.rs:396, 498`):

- **Narrative.** A prose summary from a companion compactor model, inserted as a
  synthetic user message.
- **StructuredSlot.** A JSON-mode typed fact schema rendered to labeled markdown
  as a synthetic system message; the raw JSON is persisted to disk for replay and
  methodology research.

Both **replace the middle conversation slice** (`compactable_middle` in
`runtime/src/compaction.rs`). They keep the first two messages (`PRESERVE_HEAD`)
and the end of the thread:

- **The turn the model has not answered is kept whole:** its last message and
  every tool result after it, however many. The model is always sent a result
  before a later compaction can summarize it.
- **About four trailing messages are kept** (`PRESERVE_TAIL`) when that turn is
  shorter. The boundary never splits a tool call from its results, so the kept
  tail can start later than four from the end, but never inside the unanswered
  turn.

When nothing is left between the two, or too little for a summary to shrink, the
runtime skips the compaction without calling the compactor. An unanswered turn
that is itself over the trigger stays as it is. If the next request would not fit
the context window, the pre-send bound cuts the newest tool results and says so
in their text.

`escalation_compaction_unproductive` ends a run after five compactions in a row
that did not help. A compaction that leaves the thread at or above the trigger
counts when the part before the unanswered turn is over the trigger by itself, or
when the unanswered turn only repeats calls the model already made during this run
of compactions. Any other compaction restarts the count, so a run whose large
turns keep making new calls goes on. The size is the larger of the runtime's
estimate and the prompt tokens the endpoint counts for the next request, tool
schemas included: the trigger reads that same count. The part before the
unanswered turn is sized low, from the tool schemas and the smallest request the
endpoint counted, and a count that stays the same while the request changes size
is ignored, so a run ends only when its compactions surely free too little.

A narrative summary that reaches the compactor's token limit is asked for once
more, shorter. If no whole summary comes back within three quarters of the
inactivity budget, the longer cut-off one is installed with a line saying its end
is missing, so the thread still shrinks.

Supporting mechanisms, all shipped:

- **Companion compactor model.** A 4B-class utility model by default, selected
  via `ModelRole::Compactor` in the profile. Compaction config is passed as
  explicit CLI args (`--compact-threshold-tokens`, `--compact-strategy`,
  `--compactor-model`, `--compactor-custom-instructions`) sourced from
  `profile.runtime.compaction.*`, **not** env vars
  (`runtime/src/compaction.rs:28-30, 165-269`).
  *Direction (#590): the compactor model moves out of the `ModelRole::Compactor`
  profile slot into the `[internal] utility` binding (#450); compaction becomes
  one of several built-in runtime util affordances that summon the
  config-registered util model.*
- **Two trigger modes** (whichever fires first): an absolute token threshold, and
  a ratio trigger (`latest_prompt_tokens >= context_window * threshold_ratio`)
  (`runtime/src/compaction.rs:367-381`).
- **JSON repair (#401)** for truncated compactor output, in two layers: a
  balance-only lexical layer that closes unterminated strings and balances
  brackets (`runtime/src/json_repair.rs`), then a schema-level patch that inserts
  safe defaults for missing required fields (`patch_missing_required_fields` at
  `runtime/src/compaction.rs:850`, applied in `call_and_parse` around `789-820`).
- **Escalation bound.** When the compaction count reaches the operator-configured
  `bail_after_compactions`, the loop returns
  `EscalationTriggered(CompactionLimitReached)` rather than continuing
  (`runtime/src/loop_runner.rs:930-948`).

---

## 6. Telemetry + behavioral detectors

### What is measured per dispatch

The runtime records every event of a dispatch, including each call's token
`usage`, in `trajectory.jsonl` (`runtime/src/trajectory.rs`). There is no
separate summary file: every count is a fold of that log
(`darkmux_trajectory::TrajectoryFold`, `crates/darkmux-trajectory/src/fold.rs`),
the one reading the host tailer, `run stats` and `run inspect` share:

- **turns** (distinct model-call `seq`s; a checkpoint continuation is the same turn)
- **prompt, completion and total tokens**: **absolute token counts**, not a
  percentage of the context window. A call's total is the provider's own
  total when it sent one, else prompt + completion (`UsageCounts::total_tokens`)
- **compaction count**

> Context-usage *as a percentage of the loaded model's window* is **not** a
> stored metric; only absolute counts are recorded. A "% of window" view is
> something a viewer derives from absolute tokens + the loaded model's `n_ctx`;
> treat any such chart as a derived visualization, not a captured signal.

There is **no operator-facing "token budget."** The one cumulative-token control
is an opt-in **internal safety boundary** (`#423`): set
`DARKMUX_RUNTIME_MAX_TOKENS`, and a dispatch that exceeds it **escalates to the
frontier tier** (`EscalationTriggered(CumulativeTokensExceeded)`) rather than
continuing. Default is `None` (unlimited); it is never surfaced to the model as a
budget metric (`runtime/src/loop_runner.rs:80-88, 414-423`). (The pre-`#457`
hardcoded `250_000` constant was removed in favor of this opt-in.)

### Behavioral detectors (observability-only)

Three struggle detectors run during a dispatch. **All three are
observability-only in the current MVP.** They emit trajectory events and queue
model-facing feedback nudges, but do **not** bail, escalate, or otherwise change
dispatch behavior on their own (`runtime/src/loop_runner.rs:245-259`):

| Detector | Fires when | Default threshold | Where |
|---|---|---|---|
| **Cycle (#418)** | the same `tool + canonical_args` hash recurs | K=3 within a window of N=10 recent tool calls | `runtime/src/cycle_detector.rs:37-130` |
| **Tool-failure cascade (#419)** | one tool + signature fails consecutively | N=3 in a row | `runtime/src/failure_rate.rs:38-136` |
| **Reasoning-loop (#461)** | normalized (lowercased, whitespace-collapsed) reasoning content hashes identically | N=3 within a window of 10 turns | `runtime/src/reasoning_loop.rs:66-206` |

Separately, a host-side **inactivity watchdog** kills a container that emits
no proof-of-work signal within `DARKMUX_INACTIVITY_TIMEOUT_SECONDS` (default 600),
with a soft model-facing warning at 75% (see `CLAUDE.md` → environment variables).

---

## 7. Flow records + the serve daemon

### Machine (≡ node)

A **machine** is one operator-named host in your fleet (e.g. `studio`, `laptop`):
a single unified compute pool, reached at one Tailnet address, serving one local
LMStudio endpoint. On Apple Silicon that mapping is exact: one machine = one
integrated GPU + one shared-memory RAM budget + one inference endpoint
(`crates/darkmux-hardware/src/lib.rs` models one `total_ram_gb` +
`has_unified_memory`, no per-GPU fields). Scaling means adding machines, not
splitting GPUs within one.

**"node" is a synonym for "machine."** darkmux has no separate node concept; the
only fleet unit is `MachineEntry` (a logical `id` + a Tailnet `address`; the
machine-capacity tier field was dropped in #590). If "node" shows up in
discussion, read it as "machine." The distinction
that *would* earn its own word is a single machine hosting **more than one
inference endpoint** (a CUDA eGPU tier, or several LMStudio instances on
different ports). That's out of scope today; darkmux models a machine as one endpoint,
the LMStudio default. That multi-endpoint case is tracked in #597, where the
right noun is **`endpoint`** (not `node`): #590's capability layer already
handles the routing (a model offers `vision`, a role requests it), so only
per-model endpoint addressing is deferred.

### The flow stream

Every dispatch, decision, and review is recorded as a `FlowRecord`, the audit
and coordination substrate. The schema version is **`2.0.0`**
(`FLOW_SCHEMA_VERSION` in `crates/darkmux-flow/src/schema.rs`). The fields group as:

- **Core (always present):** `ts`, `level`, `category`, `tier`, `stage`,
  `action`, `handle`.
- **Correlation:** `phase_id`, `session_id`, `execution_id`, `mission_id`, `source` (one
  of a closed set of `snake_case` spellings).
- **Provenance (env-stamped at write time):** `model`, `machine_id` (from
  `DARKMUX_MACHINE_ID`). *(The `machine_tier` provenance field was removed in
  schema 1.9.0, #587: the {inference/hub/client} machine-capacity tier is
  retired; see #590. The `orchestrator` provenance field was removed in
  schema 1.19.0, #1758: it was machine-scoped config describing an
  invocation-scoped fact, and nothing ever read it.)*
- **Audit chain (`AuditFileSink` only):** `prev_hash` and `hash`, a BLAKE3 hash
  chain whose post-hoc edits are detectable via `darkmux flow integrity-check`
  (#163). Deliberately *not* "chain-of-custody": that claim needs external
  timestamping and custodial controls darkmux does not provide, as
  `skills/darkmux-enable-audit` already states plainly.
- **Retired:** `work_id` and `attempt` (schema 1.8, the work queue) were removed in
  schema 2.0.0; an archive that carries them still reads.
- **Extension point:** **`payload`**: an optional `serde_json::Value` map (added
  in schema 1.6.0, #204) that gives new event types
  (`dispatch.turn`/`dispatch.tool`/`dispatch.compaction`/`dispatch.reasoning`/
  `mission.compile.*`) a place to carry event-specific fields without growing the
  struct. Older readers ignore it (`crates/darkmux-flow/src/schema.rs:157-175`).

> The extension field is named **`payload`** in the struct. Prose that calls it a
> "`fields` map" is describing the same mechanism by its 1.6.0 changelog wording.
> The actual member is `payload`.

Schema changes follow semver on the **data shape**: additive event types and
optional fields are minor bumps that older viewers safely ignore (the
[versioning rules](../../CLAUDE.md) live in `CLAUDE.md`).

### The serve daemon

`darkmux serve` serves the viewer at `GET /` and a JSON HTTP API beside it. The
API is a **semver contract**: every route and response shape changes only on
purpose.

- **One definition per response.** Each JSON body is a Rust type in
  `crates/darkmux-serve/src/wire.rs` (or a type that lives beside the thing it
  describes). The TypeScript the viewer imports is generated from it
  (`bun run types:regen` in `ui/`), and CI fails if the generated files are stale.
- **The route table is pinned.** The router is built from
  `crates/darkmux-serve/src/routes.rs`, and `crates/darkmux-serve/route-table.golden`
  lists every route with its response type. Adding, removing or renaming a route
  fails a test until the golden is regenerated (`DARKMUX_REGENERATE_FIXTURES=1`).
- **No aliases.** A retired route (`/next`, `/mission/:id/graph`,
  `/flow-session/:id`, `/fleet/sessions/live`, `/flow-status`,
  `/worktree-summary/:session_id`) answers 404.

`/flow/:date` aggregates fleet-wide records from Redis (`XRANGE`) with a
local-file fallback when Redis is unreachable; `/flow/:date/stream` is an SSE
tail (Redis `XREAD`). The full route list is in
`crates/darkmux-serve/route-table.golden`.

### Lab telemetry transport (today)

Cross-layer telemetry is always-on (#557): the internal runtime and dispatch
emit it as `category=telemetry` flow records on the flow stream (sources: `lms`,
`process`, `detector`, `runtime`, `context`, `compaction`). There is no sidecar
file and no flag: the standalone `instruments.jsonl` sidecar and the `--instrument`
flag on `darkmux lab run` were retired as part of the
[observability-unification](#8-planned-not-yet-shipped) work (#557).

---

## 8. Planned (not yet shipped)

Everything below is **issue-tracked and not in the current binary**, except the
darkmux.com demo, which is a website playback fixture, not a binary
feature (the daemon serves no `/demo` route). Do not document these as current
behavior. The observability items are the
[#556](https://github.com/kstrat2001/darkmux/issues/556) epic.

| Planned | Status | Tracking |
|---|---|---|
| **Stream unification**: fold lab telemetry into the flow stream as an event family; make instrumentation always-on; retire `instruments.jsonl` + `--instrument`. | in progress | [#557](https://github.com/kstrat2001/darkmux/issues/557) |
| **Unified drill-down viewer**: one app (fleet → machine → subsystem), replacing the `topology`/`flow`/`lab` pages. | website demo only | [#558](https://github.com/kstrat2001/darkmux/issues/558) |
| **Daemon hosts the viewer** at its own origin (`GET /`), making CORS/mixed-content impossible by construction. | not started | [#554](https://github.com/kstrat2001/darkmux/issues/554) |
| **darkmux.com demo** as an explicit badged playback fixture (live at `darkmux.com/demo`). | live on the website | [#559](https://github.com/kstrat2001/darkmux/issues/559) |
| **`select_model` capability scoring**: per-role-optimal model routing. Today a Phase-1 stub returns the Primary model (`crates/darkmux-crew/src/select.rs:60-74`). | stub | — |
| **Dynamic per-mission crew composition**: assemble a crew for a dispatch. Today the operator names one role explicitly. | not started | — |
| **Mission-level scope / phase burn-down / per-phase estimate tracking**: stored attributes for the above (intentionally absent today). | not started | — |
| **Context-usage as % of window** as a captured telemetry signal (today: derived from absolute counts). | not started | — |
| **Detector-driven behavior change**: bail/escalate on cycle, etc. (today: observability-only). | not started | — |
| **Tier-1 access-pattern eviction + operator-tunable per-slot compaction caps.** | schema only | [#352](https://github.com/kstrat2001/darkmux/issues/352) |

---

## 9. Cross-cutting principles

Two principles thread through every concept above; both are spelled out in full in
[`CLAUDE.md`](../../CLAUDE.md):

- **Operator sovereignty.** Defaults are overridable, automatic actions are
  auditable, suggestions are explainable. The operator never has to wonder where a
  decision came from. (`mission launch`'s sign-off gate, the flow stream's
  provenance fields, and "read + propose, never write user state silently" are all
  instances.) Tracked as [#44](https://github.com/kstrat2001/darkmux/issues/44).
- **Namespacing in shared state.** darkmux-owned entries in systems others also
  use are namespaced (`darkmux:<model-id>` in LMStudio) so darkmux's
  state-mutating operations touch only the namespaced subset; user state is
  off-limits by construction.

---

### See also

- [`README.md`](../../README.md): the user-facing pitch.
- [`DESIGN.md`](../../DESIGN.md): implementation reasoning and version history.
- [`CLAUDE.md`](../../CLAUDE.md): agent doctrine, environment variables, the
  authoritative "Where things live" module map, and the schema-versioning rules.
