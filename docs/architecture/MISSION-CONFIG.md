# Mission config reference

**Status:** living reference · **Covers:** mission-config schema 4.1

The details behind a mission config: the document shape, what `darkmux mission launch` does to it, and what each
launcher looks for by name. The [missions guide](https://darkmux.com/guide/missions.html) teaches writing and
launching one; read that first. The built-ins in `templates/builtin/mission-configs/` are the worked examples.

When this file and the code disagree, the code is right. The schema is `crates/darkmux-crew/src/mission_config/mod.rs`.

## 1. Document shape

A config holds `phases`, a phase holds `tasks`, a task holds `steps`.

- **Config:** `id`, `name`, `description`, `schema_version`, `inputs`, `phases`. `inputs` declares the values that belong
  to one launch rather than to a reusable document (a worktree path, a branch name). The built-ins declare
  `"schema_version": "4.1"`. A document that omits it still loads and validates: it is unlabeled, not out
  of date.
- **Phase:** `id`, `description`, `tasks`. A phase's position in the list is its order; there is no phase-level
  `depends_on`. The launched mission's `phase_ids` follow the same order. A phase with no `tasks` is freeform: its work is
  done by hand.
- **Task:** `id`, `description`, `steps`, and optionally:
  - `display_name`: a short label. Without one, `id` is shown.
  - `depends_on`: other task ids. It is document-wide, not phase-scoped, so a task can depend on one from an earlier phase.
  - `role_id`: the default crew role the task dispatches, such as `"coder"`. A launcher's declared `inputs` may override it
    per launch.
  - `grow`: makes the task a template (section 5).
- **Step:** `id`, `kind` (a registered `StepKind` id), `config` (an object whose keys belong to that kind), and an optional
  `"gate": "operator"`. Steps in one task run in document order, each depending on the one before it. There is no per-step
  `depends_on`.

One phase of the `coder-phase` built-in, cut down to one task:

```json
{
  "id": "build",
  "tasks": [
    {
      "id": "build-coder",
      "description": "dispatch `coder` into the worktree",
      "depends_on": ["build-worktree"],
      "role_id": "coder",
      "steps": [
        { "id": "build-coder-step", "kind": "mission.coder", "config": null }
      ]
    }
  ]
}
```

Any phase, task or step may carry `"enabled": false`. It is left out when the launch creates the mission, so the run's
graph shows only what will execute. The run's `config-snapshot.json` and `graph-report.json` record what was left out and why, and
`mission status` prints the count.

## 2. What a launch does

`darkmux mission launch <config-id>` resolves the config (your `~/.darkmux/mission-configs/` first, then an on-disk
template, then the built-in embedded in the binary), validates it, collects its inputs, and creates a mission.

**The id is always fresh:** `<config-id>-<unix-secs>-<6-hex-token>`. A launch never reuses or reopens an earlier mission,
even with the same inputs: the work is not deterministic, so the two are different runs. Runs that
share a config and inputs can still be grouped: the mission records a `spec` fingerprint, a hash of the collected
inputs. It is a grouping key for comparing runs, never the identity.

**Files it writes**, under `~/.darkmux/missions/<mission-id>/`: `mission.json`, one `phases/<phase-id>.json` per declared
phase, `config-snapshot.json` (a frozen copy of the resolved config, so a later edit to the source does not change the
record of what ran), and `graph-report.json`. darkmux manages these files; read them, don't edit them.

`mission.json`:

```json
{
  "id": "deploy-rewrite",
  "description": "Rewrite the deploy pipeline to use the new artifact store",
  "status": "active",
  "phase_ids": ["deploy-rewrite-s1-baseline", "deploy-rewrite-s2-cutover"],
  "created_ts": 1778685866
}
```

`status` is `active`, `finalized` or `aborted`.

`phases/deploy-rewrite-s1-baseline.json`. The file name is the phase id. `mission_id` repeats the parent directory, so the
file still makes sense when it is copied out on its own:

```json
{
  "id": "deploy-rewrite-s1-baseline",
  "mission_id": "deploy-rewrite",
  "description": "Capture a baseline of current deploy timing + artifact sizes",
  "status": "planned",
  "created_ts": 1778685866
}
```

`status` is `planned`, `running`, `complete` or `abandoned`. Dependencies live on tasks, not in this file.

## 3. The phase-id prefix rule

At launch, darkmux composes the real phase id, `<mission-id>-<phase-id>`. A task or step id written with its own phase's id
as a literal prefix gets the real one in its place (`mission_config::interpret`).

- **With the prefix.** In `coder-phase` the phase is `build`, its tasks are `build-worktree`, `build-coder` and
  `build-verify`, and their steps are `build-worktree-step`, `build-coder-step` and `build-verify-step`. What is saved is
  `<mission-id>-build-worktree`, never the document's own `build-worktree`. The match needs the `-`, so a phase called
  `build` never matches an unrelated id such as `buildup-task`.
- **Without it.** The id is saved as written. In `review`, the task `unit-test-gap` belongs to the phase `review`, so it
  has no prefix to replace.

Both conventions are valid, and the rule applies to each id on its own: `review`'s `plan-test-gap` does get the real id,
because its phase is `plan`. Say in the config's `description` which convention it uses.

## 4. Step kinds: tiers and where they live

A step's `kind` must resolve to a registered `StepKind`. `mission launch` looks every kind up in one shared
registry, and refuses a config that names a kind outside it before anything is created.

| Tier | Lives in | Kinds |
|---|---|---|
| 1, generic | `crates/darkmux-crew/src/step_kinds/builtins.rs` | `dispatch.internal`, `dispatch.single_shot`, `dispatch.map`, `procedural.shell`, `procedural.noop`. Driven by config, with no mission-specific code behind them. Look here before assuming a new kind is needed. |
| 1, registered by a launch | `mods_gate.rs`, `records_gather.rs`, `deliver_github_review.rs` in the same directory | `mods.gate`, `records.gather`, `deliver.github_review` |
| 2, reusable patterns | `crates/darkmux-crew/src/step_kinds/patterns/` | None you can name in `kind`. A pattern is a building block in Rust that a kind wraps. Today there is one, `plan_sites`: filter a source for hits, put a window around each, and pack the windows into sized units. The crawl planner and the diff-scoped `plan.sites` step share it. |
| 3, bespoke | Beside the mission module that owns them | `crates/darkmux-lab/src/crawl/`: `crawl.plan`, `plan.sites`, `dispatch.unit`, `dispatch.summary`. `src/coder_phase.rs`: `mission.worktree`, `mission.coder`, `mission.verify`. |

Where a new kind's implementation belongs is decided by one question: is the control flow itself new? The full rule is in
[`step_kinds/CLAUDE.md`](../../crates/darkmux-crew/src/step_kinds/CLAUDE.md).

## 5. How `config` is checked

Each kind has one typed config (`crates/darkmux-crew/src/step_config/`). `mission launch` and `darkmux doctor` check every
step against it before anything runs, and name the file, the key path and the closest valid key.

- **Numbers and flags accept their text form** (`"draws": "3"`, `"no_fetch": "true"`), because a `--param` value reaches a
  step as text. A `{{param}}` reference passes the check before it is substituted.
- **Open fields** hold free-form data: `dispatch.map`'s `collection` items, and the `findings`, `mods` and `scope` a
  `deliver.github_review` step embeds. Every other key in those configs is closed.
- **`mission.verify` takes no `role_id`** on its task: the step always dispatches `code-reviewer`, and a config that names
  a role there is refused.

**`grow`** makes a task a template, expanded when an earlier phase has finished. The launcher reads the `from` task's last step output as
the path of a JSON file, takes the array at `items`, and makes one copy per item, substituting `{{item.field}}` into the id
and every step's config. Zero items grows nothing, and the phase still completes. `grow.config` is checked like any other
config: at least one step of the task must read each of its keys, and a key none reads is reported at `grow.config.<key>`.

## 6. How a shell step's inputs reach it

A `procedural.shell` step gets every dependency's output, whatever its size, as a file in `$DARKMUX_STEP_INPUTS_DIR`. The
directory is readable only by its owner and is removed when the command finishes.

An output that fits the environment is also `$DARKMUX_STEP_INPUT_<DEP-ID>`. The limit is what the platform lets a process
receive: about 120 KiB for one variable on Linux, and three quarters of `ARG_MAX` for all of a step's inputs together
(768 KiB on macOS). Past it the variable is left unset rather than cut. darkmux says so on stderr, and a step whose command
names an unset variable is recorded as degraded, naming the file to read instead.

A shell step's own output keeps the first 768 KiB and the last 256 KiB of each stream, with a note in the middle saying how
many bytes were cut. The step is recorded as degraded, and a `grow` that cannot parse the cut JSON says it was cut.

## 7. Names a launcher looks for

Routing to a launcher depends on which step kinds a graph declares, not on the config's `id`. That is why a renamed copy of
a built-in launches the same way. What a copy must keep differs between the two pipelines.

### `coder-phase`

- **Two steps are found by id,** built from the real phase id: `<phase-id>-worktree-step` (kind `mission.worktree`) and
  `<phase-id>-coder-step` (kind `mission.coder`).
- **The sign-off gate is found by kind.** The launcher asks each registered kind whether it is the gate
  (`StepKind::is_gate()`; `mission.verify` is the one that says yes today), and falls back to the id
  `<phase-id>-verify-step` only if none does.
- **`--param role=`, `image=` and `workdir=` attach by kind,** to whichever task declares `mission.coder` or
  `mission.verify`, not to a task id.
- **The coder's task is `source_input`, then `--param task=`.** The coder's brief is the phase's `description`, then the
  config's own `source_input`, then the `task` input. In a config with no `mission.coder` step, `task` is an ordinary
  input. A launch is refused when both are blank and the phase `description` is missing or still the built-in's. A copy
  saved before `task` existed must set `source_input` or declare the input.

So keep the step ids of the worktree and coder steps, give the coder and verify steps the right kinds, and a renamed copy
works end to end.

### `review`

`review` has no launcher of its own: it is built from the step kinds the crawl uses, and the generic launcher runs it. Its
`plan-<rule>` tasks are `plan.sites` steps with `"source": "diff"`, each `unit-<rule>` task grows one dispatch per planned
site, and the `deliver` phase gathers the run's own findings and mods and renders a GitHub review payload.

Nothing is found by a fixed step id, so renaming a task or a step in a copy is safe. Two things do matter:

- A plan step needs either a `workspace` spec, or both `github` and `head_sha`, from which it derives a one-source spec at
  that commit.
- The run's exit code reads the task named by `outcome_from`.

## 8. Reading configs and missions

All of these are read-only and take `--json`.

- `darkmux mission config list` covers the same three places a launch searches. Each row has the config's name, which place
  won, its phase and task counts, and the `cmd` it declares. A config that fails to load prints as a row naming the error,
  so one broken file never hides the others. The editor panel's `/mission list` prints the same set, minus any id
  `mission launch` would refuse.
- `darkmux mission config show <id>` prints the graph, whether this binary can construct each step's kind, and, for each
  task with a `role_id`, the profile and model the role resolves to now, where that came from (the `role_profiles` map or
  the `default_profile` fallback), and whether the model is loaded. This is the same resolution a launch does. A
  missing profile registry or an unreachable LM Studio does not fail it: the affected fields read "unavailable". It accepts
  `--param <role>=<profile>` but ignores it, with a warning; `mission launch` refuses one, like any input the config does
  not declare. `--param role=<id>` on a `coder-phase` launch is a different thing: a declared input that changes which role
  the coder task dispatches.
- `darkmux mission show <mission-id> --json` emits the config, the daemon's `graph.json` snapshot under `graph`, the
  `run list` rows under `runs`, and `tokens` and `link`.
