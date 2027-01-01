---
name: darkmux-analyze-run
description: Inspect a previously-recorded lab run. Reads the trajectory + manifest under .darkmux/lab/<id>/ and reports turns, compaction events, wall clock, fast/slow mode classification, and verify outcome. Use this to understand what a dispatch did, especially when investigating variance or compaction behavior. Also serves as the canonical reference for what data lives where + how to parse it (data-location map + per-event-type field reference + jq cookbook + diagnostic patterns).
user_invocable: true
allowed-tools: "Bash(darkmux:*), Bash(ls:*), Bash(cat:*), Bash(jq:*), Bash(grep:*), Bash(wc:*), Read"
---

# Analyze run

ARGUMENTS expected: `<run-id-or-path>`

## Step 1 — If no run-id given, list recent runs

```bash
darkmux run list --kind lab --limit 5
```

This prints the 5 most-recent run IDs with workload + wall clock + ok/error status. Surface the table and ask the user which to analyze.

## Step 2 — Inspect

```bash
darkmux run inspect "$ARGUMENTS"
```

Output shape:

```
run:         <session-id>
workload:    <workload-id>
wall:        <seconds>s
rest:        <ms>ms          (only when the run rested)
turns:       N
compactions: M
verify:      ok | FAILED: <details> | not checked
mode:        fast | slow     (only when the workload classifies one)
notes:
  - ...
```

## Step 3 — Report findings

Frame the run in human terms:

- **If single-turn, no compaction:** "the model kept the entire workflow in its working context — no gateway round-trips."
- **If multiple turns + 1+ compaction:** "the dispatch grew the context past the trigger threshold; compaction(s) fired and the run continued cleanly."
- **If mode=fast or slow:** explain in terms of the workload's expected distribution (cite the empirical_basis if the workload defines one).
- **If verify failed:** call out the specific reason (missing keywords, exit code, etc.).

---

# Data reference — where each piece of data lives

`darkmux run inspect` gives a fixed summary. When you need finer-grained signal (per-turn token timeline, compression ratio per compaction, partial-event cadence, etc.) you query the raw files directly. **This section names the canonical locations + field shapes** so jq queries work first try, not after three wrong guesses.

## Run-artifact map

There are four distinct files with overlapping but **non-identical** schemas. Mixing them up is the canonical "I got null everywhere" failure mode.

| File | Path template | Authoritative for | NOT authoritative for |
|---|---|---|---|
| **Run manifest** | `~/.darkmux/lab/<run-id>/manifest.json` | host's view of the run: `run_id`, `workload`, `profile`, `provider`, `sandbox`, `ok`, `duration_ms`, `session_id`, `schema_version`. **schema_version 3+** adds `final_hash` (post-dispatch sandbox content hash, `blake3:<hex>`); **schema_version 4+** adds a `fixture` block (`source_path`, `baseline_hash`) for fixture-backed coding-task runs; **schema_version 5+** adds a `verify` object (`passed`, `details`) — the WORKLOAD's own result, which is NOT `ok` (that is the dispatch path's result; a run can dispatch cleanly and still fail its tests). A manifest with no `verify` key means "not checked", never "passed" — and note that a v4 manifest may predate `verify` entirely, so the version alone does not tell you a missing `verify` was a deliberate no-op | per-turn metrics; final assistant text; tool calls |
| **QA reply** | `~/.darkmux/lab/<run-id>/qa-reply.json` | the dispatch envelope: `final_assistant` (string), `result` ("stop"/"max_turns"/"escalation_*"/"error"), `trajectory_path`, and a `metrics` block the host folds from THIS invocation's trajectory: `{model, wall_ms, turns, compactions, prompt_tokens, completion_tokens, total_tokens, reasoning_tokens, cached_tokens, rest_ms, rests}`. Every figure is this invocation's own, including on a resumed dispatch. | per-turn breakdown; tool calls; reasoning |
| **Pre-send bound** (#2792) | a `dispatch.pre_send_bound` line in the trajectory | the assembled prompt exceeded the profile's DECLARED context window before it was sent, and what darkmux did: `tokens_before` / `tokens_after` (both INCLUDING the tools schema, which `measure_request_context` alone omits), `declared_window`, `results_trimmed`, and `fits`. **`fits: false` means darkmux sent a request it had already computed was too big** — it is the record to look for when a dispatch dies on a provider 400. `results_trimmed: 0` with `fits: false` means no tool result was large enough to trim, NOT that the weight is elsewhere | whether the endpoint actually refused it |
| **Trajectory** | `~/.darkmux/lab/<run-id>/trajectory.jsonl` | event-by-event ground truth. JSONL — one event per line. Source for all derived analyses. | aggregates (derive them yourself) |

The trajectory sits beside `manifest.json` for every provider; a run that ended before the runtime wrote one has none. `sandbox` in the manifest is the workspace the run edited, not where its records are, and it is `null` for `provider: "prompt"` runs.

## Trajectory event-type reference

The first line is a `trajectory.header` event carrying the file's `schema_version` (no `ts`; it is not an execution event, so skip it when you read the first line as `dispatch.start`). Every line in `trajectory.jsonl` has a `type` field. Use `grep '"type":"<EVENT>"'` then `jq` for filtering. The event types an analysis usually needs are below. The full list, with every field, is `crates/darkmux-trajectory/src/event.rs`; it also has the checkpoint and repetition-gate records (`dispatch.checkpoint`, `dispatch.gate.observation`, `dispatch.gate.abort`), `dispatch.context`, `runtime.rest`, `compaction.start`, `compaction.skipped` and `compaction.unproductive`.

### `dispatch.start` (1 per dispatch, first execution event)

```
{ "type": "dispatch.start", "ts": <unix_ms>, "model": <str>, "system_chars": <int>, "prompt_chars": <int> }
```

### `model.streaming.start` (1 per streaming turn, before partials)

```
{ "type": "model.streaming.start", "seq": <turn_number>, "ts": <unix_ms>, "system_chars": <int>, "prompt_chars": <int> }
```

`system_chars` is the system-role messages' total char count for THIS request (changes only across compactions); `prompt_chars` is the accumulated conversation context size in chars. Independent signal from `usage.prompt_tokens` (which uses LMStudio's tokenizer).

### `model.prompt.progress` (0..N per streaming turn, before the first partial)

```
{ "type": "model.prompt.progress", "seq": <turn>, "processed": <int>, "total": <int>, "ts": <unix_ms> }
```

The engine's own prefill progress, in tokens of this request's uncached prompt (with a prompt cache hit, `total` is only the part not already cached), when it reports any (today `mlx_lm.server`, one per prefill step). Absent for an engine that reports nothing. Consecutive reports whose count advanced give the prefill rate; a repeated count is not progress.

### `model.partial` (N per streaming turn, one per SSE chunk)

```
{ "type": "model.partial", "seq": <turn>, "partial_index": <int>, "delta_chars": <int>, "cumulative_chars": <int>, "tool_calls_present": <bool>, "ts": <unix_ms> }
```

**Stats only, never chunk content** — a 10K-token streamed response would blow up trajectory.jsonl size if every chunk's text were stored. Use `cumulative_chars` for "how big is this turn's response so far."

### `model.streaming.end` (1 per streaming turn, after partials)

```
{ "type": "model.streaming.end", "seq": <turn>, "partial_count": <int>, "total_content_chars": <int>, "tool_calls_count": <int>, "ts": <unix_ms> }
```

### `model.completed` (1 per turn, after streaming or non-streaming response)

```
{
  "type": "model.completed",
  "seq": <turn_number>,
  "ts": <unix_ms>,
  "finish_reason": "stop" | "tool_calls" | "length",
  "usage": { "prompt_tokens": <int>, "completion_tokens": <int>, "total_tokens": <int> } | null,
  "tool_calls": [{ "id": <str>, "name": <str>, "arguments_chars": <int> }] | null,
  "reported_model": <str>   // the model the server says answered; ABSENT when it named none (#2902)
}
```

`usage: null` is a signal: either non-streaming response with no usage in the envelope, OR an older runtime where `stream_options.include_usage` wasn't set (fixed in #360, commit 54d3512).

### `model.reasoning` (0 or 1 per turn, only when reasoning emitted)

```
{ "type": "model.reasoning", "seq": <turn>, "ts": <unix_ms>, "reasoning_text": <full text>, "reasoning_chars": <count>, "reasoning_format": "inline-think-tags" | "separate-field" }
```

Carries FULL reasoning text — can be 5-10× the response size on hard problems. Format names where the text came from: parsed from inline `<think>...</think>` blocks vs extracted from a separate `reasoning_content` field.

### `tool.completed` (1 per tool invocation)

```
{ "type": "tool.completed", "seq": <turn>, "tool_seq": <int>, "tool_name": <str>, "args": <str>, "args_chars": <int>, "result": <str>, "result_chars": <int>, "ok": <bool>, "outcome": <str>, "exit_code": <int|null>, "failure_reason": <str|null>, "ts": <unix_ms> }
```

`result` (added #2007) is the tool's actual output, in full — the trajectory
is written inside the container and never crosses a trust boundary, so it is
uncapped here. `result_chars` is the true length. Before #2007 only the
length was recorded, which made a failed dispatch undiagnosable after the
fact; if you are reading an older trajectory, that is why the evidence is
missing.

`outcome` (added #2008) is the three-way classification and is the field to
read:

- `"ok"` — ran, reported success.
- `"reported"` — ran correctly and reported a non-zero result. A failing test
  in TDD's red phase, a lint finding, `grep` with no matches. `exit_code`
  accompanies it. **This is the tool working**, so it counts as proof-of-work
  and never contributes to a tool-failure cascade.
- `"failed"` — did not run or could not complete: exit 127/126, a spawn or
  parse failure, a toolchain that would not load, a timeout. `failure_reason`
  accompanies it. This is the only class that means the instrument is broken.

`ok` (added #469) answers "did the tool call succeed" — `true` for both `ok`
and `reported`. Only a successful tool call counts as proof-of-work for the
inactivity deadline, so a stream of genuine failures cannot keep a stuck
dispatch alive.

**Reading older trajectories.** Before #2008, `ok` was derived from the exit
code, so a red test recorded `ok: false` and `outcome` is absent. Do not sum
`ok: false` counts across that boundary — the two sides mean different
things. Trajectories predating #469 omit `ok` entirely; treat missing as
`true`.

### `compaction` (1 per compaction trigger that fires)

```
{ "type": "compaction", "generation": <int>, "ts": <unix_ms>, "before_messages": <int>, "after_messages": <int>, "summary_chars": <int> }
```

### `compaction.call` (1 per compactor model call that got a reply, #2902)

```
{ "type": "compaction.call", "generation": <int>, "ts": <unix_ms>, "requested_model": <str>, "reported_model": <str, absent when unknown>, "usage": { ...same shape as model.completed... } | null }
```

One per compactor CALL, installed or refused (a retried or refused compaction still spent its calls), so it can outnumber `compaction` events. It is not a turn: never count it with `model.completed`. The host turns each into a `telemetry.tokens` flow record with `call_kind: "compaction"`, attributed to the compactor.

### Runtime signal events (0+ per dispatch — heuristics + recovery)

These are emitted by the runtime's struggle-detectors and recovery paths (landed 2026-05; see `runtime/src/loop_runner.rs`). Most are **edge-triggered** (fire once per threshold crossing, not once per turn) and most are **observability-only** — they don't change dispatch behavior, they record that a pattern was seen. They pair with `dispatch.feedback.injected` (the same signal delivered to the model as a nudge). When investigating a stuck or pathological run, grep these first.

```
{ "type": "dispatch.cycle.suspected", "seq": <turn>, "ts": <ms>, "tool_name": <str>, "canonical_args": <str>, "count": <int>, "window_size": <int> }
  # same tool + canonicalized args seen `count` times in the last `window_size` (10) tool calls (#418)

{ "type": "dispatch.reasoning_loop.suspected", "seq": <turn>, "ts": <ms>, "count": <int>, "window_size": <int> }
  # same normalized reasoning text repeated `count` times in `window_size` (10) turns — sibling of cycle detector (#461)

{ "type": "dispatch.tool.repeated_failure", "seq": <turn>, "ts": <ms>, "tool_name": <str>, "failure_count": <int> }
  # one (tool, args) signature failed `failure_count` times since it last succeeded (#419)

{ "type": "dispatch.per_turn_cap.salvaged", "seq": <turn>, "ts": <ms>, "completion_tokens": <int>, "cap": <int>, "salvaged_tool_calls": <int> }
  # turn hit MAX_TOKENS_PER_CALL (10000) on finish_reason=length but well-formed tool calls survived; truncated content discarded, calls dispatched anyway (#479)

{ "type": "dispatch.intra_turn_stall.recovered", "seq": <turn>, "ts": <ms>, "completion_tokens": <int>|null, "recoveries_used": <int>, "recoveries_budget": <int>, "bound": {"kind": <str>, "value": <int>, "source": <str>} }
  # finish_reason=length with no content AND no tool calls (GENUINE runaway reasoning — a turn cut at a bound while still writing); useless turn dropped, nudge injected, retried. completion_tokens≈cap ⇒ per-call-cap stall; well below ⇒ context-overflow stall (#414). `bound` names which cap governed the request (#2165).

{ "type": "dispatch.empty_tool_calls.recovered", "seq": <turn>, "ts": <ms>, "completion_tokens": <int>|null, "recoveries_used": <int>, "recoveries_budget": <int>, "bound": {"kind": <str>, "value": <int>, "source": <str>} }
  # finish_reason=tool_calls with an EMPTY tool_calls array — NOT runaway reasoning, a protocol-shaped model/parser miss (same Devstral+LMStudio parser family as #2169/#2182); useless turn dropped, nudge injected, retried, same bounded budget as its sibling above but its OWN kind + escalation reason (#2190)

{ "type": "dispatch.endpoint.tool_call_refused", "seq": <turn>, "ts": <ms>, "message": <str>, "consecutive_malformed_turns": <int>, "limit": <int>, "reason"?: "not_a_tool"|"real_tool_not_granted" }
  # the endpoint ended the stream with an error event refusing the model's tool call instead of returning it (Genie: "The model called '<name>' which is not among the offered tools", "The model produced a malformed tool call: ..."); `message` is the server's own (capped at 500 chars). The turn ended, nothing ran, and the next call was retried with a [darkmux-runtime] note quoting it. `reason` (only for an unoffered name) is the bucket the same call takes on LM Studio; absent for a call the server could not parse. The turn counts as a turn, and against the same bound as a turn of only invalid tool-call names; at `limit` the run escalates with escalation_malformed_tool_calls (#3839, trajectory 1.2)

{ "type": "dispatch.escalation.triggered", "seq": <turn>, "ts": <ms>, "reason": <str>, "model": <str>, "prompt_tokens": <int> }
  # fires once, at the exact moment ANY EscalationTriggered terminal fires. `reason` is the same string `dispatch.complete`'s `result` carries; `model`/`prompt_tokens` answer "which model, at what context, stopped producing calls" without joining telemetry.lms + telemetry.context by hand (#2190)

{ "type": "tool_call.promoted", "seq": <turn>, "ts": <ms>, "source": "content"|"reasoning", "format": "bracket"|"harmony"|"xml", "promoted_call_count": <int> }
  # LMStudio didn't extract tool_calls; runtime recovered them from plain-text markup and rerouted to the tool path. Each one is a model wire-format failure the runtime caught (#406)

{ "type": "dispatch.feedback.injected", "seq": <turn>, "ts": <ms>, "message_count": <int>, "signal_kinds": [<str>, …] }
  # `message_count` synthetic [darkmux-runtime] system messages delivered to the next-turn prompt; `signal_kinds` names which signals (cycle_suspected, tool_failure_cascade, reasoning_loop, post_compaction, test_cadence_drift, inactivity_approach, per_turn_cap_approach). Disable globally with DARKMUX_FEEDBACK_INJECTION=0 (#454)
```

**Diagnostic use:** a high `tool_call.promoted` rate means the loaded model emits malformed tool-call wire format (consider a different model); repeated `dispatch.cycle.suspected` / `reasoning_loop.suspected` mean the model is stuck and burning budget; `intra_turn_stall.recovered` with `completion_tokens` ≈ 10000 confirms a per-call-cap runaway rather than genuine context overflow.

### `dispatch.complete` (1 per dispatch, last event — unless watchdog-killed)

```
{ "type": "dispatch.complete", "ts": <unix_ms>, "result": <str>, "wall_ms": <u128> }
```

`result` discriminates terminal reason: `"stop"` (clean), `"max_turns"` (hit operator `--max-turns`), `"escalation_cumulative_tokens_exceeded"` (hit `--max-tokens`), `"escalation_intra_turn_stall_exhausted"` (**two producers, and they want opposite responses** — read the LAST `dispatch.checkpoint` record to tell them apart. `verdict: "conclude"` means the degeneracy gate stopped the turn because its output was repeating verbatim; since #2633 that is the modal producer at the shipped defaults and it is usually a NON-reasoning, generation-bound loop, so `runtime.max_stall_recoveries` is the wrong knob — a repeating turn wants a different model or a smaller task, not a bigger budget. No such record, or a final `verdict: "continue"`, means the older producer: the stall-recovery budget exhausted on a turn repeatedly cut at a bound while still writing, which IS what `runtime.max_stall_recoveries` tunes), `"escalation_endpoint_broke_off"` (#3999: the same budget exhausted, or the same invalid or repeated calls, but at least one of those replies was broken off by the model server, which went silent or closed the connection: check the server before the model), `"escalation_empty_tool_calls"` (#2190 — the same stall-recovery budget exhausted, but for `finish_reason=tool_calls` with an empty array; a protocol-shaped miss, not a reasoning loop — operator-tunable via `runtime.max_stall_recoveries`, default 2), `"escalation_generation_checkpoint_budget_exhausted"` (#2171 — a turn kept hitting the generation check-in without converging AND was not repeating; since #2633 a repeating one reports as `escalation_intra_turn_stall_exhausted` instead), `"escalation_turn_continuations_exhausted"` (#3074 — one turn kept continuing past its checkpoints until it had generated as many tokens as the context window holds; its banked work is attached, and with no context window configured no such bound applies), `"escalation_compaction_limit_reached"` (hit `bail_after_compactions`), `"escalation_compaction_reread_loop"` (five compactions in a row, each followed by a turn re-reading exactly what the turn before it read), `"escalation_compaction_unproductive"` (five compactions in a row that each left the thread at or above the compaction trigger; one where only the latest, still unanswered turn is over it counts only when every call in that turn was already made during the run of compactions), `"escalation_malformed_tool_calls"` (#2169 — 3 consecutive turns with no successfully dispatched tool call, every name either not a real tool or a real tool the role wasn't granted), `"escalation_cycle_unbroken"` (#3707: the same call returned the same result on ten turns in a row with nothing else in between, after the cycle warning was raised), `"error"`.

## Naming-convention traps — gotchas worth memorizing

These are the specific names where the schema has evolved or where similar concepts use different keys depending on the file. Getting them wrong silently returns `null`, which is the same shape as "field exists but is unset" — easy to misread as a bug.

| Wrong | Right | Where the right one lives |
|---|---|---|
| `before_count` / `after_count` (in compaction events) | `before_messages` / `after_messages` | trajectory.jsonl `compaction` event |
| `total_prompt_tokens` (anywhere) | `metrics.prompt_tokens` (nested) | qa-reply.json envelope |
| `tokens` (anywhere) | `prompt_tokens` + `completion_tokens` + `total_tokens` | always the three-way split; never a single "tokens" field |
| `wall_ms` (in manifest.json) | `duration_ms` (in manifest.json) | manifest uses snake_case; qa-reply uses snake_case |
| `model.completed.usage.tokens` | `model.completed.usage.{prompt,completion,total}_tokens` | usage is always the three-field object |
| `metrics.this_run.*`, or `metrics.json` anywhere | `metrics.*` in qa-reply.json, or a fold of `trajectory.jsonl` | 5.0 retired `metrics.json` and `this_run`: the envelope's `metrics` block is already this invocation's own. There is no whole-task turn count across resumes: a resumed run's `turns` counts only its own, and a hand-back resume continues the prior run's last turn, so do not sum `turns` across a resume (compaction counts do sum). A task's whole-task tokens are the sum of its `telemetry.tokens` usage records |

If a query returns `null` for a field you expect populated:

1. **First check that the field name exists in the schema** for the event type (use the per-event-type reference above).
2. **Then check that you're querying the right file** (per-turn data only in trajectory; aggregates in qa-reply's `metrics` block).
3. **Then check that the dispatch ran with the relevant feature on** — e.g. `usage` requires `stream_options.include_usage` which was added in #362; old runs predating that won't have usage data even though the field is present in the schema.

## Diagnostic — "is the field really null, or am I querying wrong?"

Two-line check:

```bash
# Line 1: what your query says (might be null)
grep '"type":"compaction"' <trajectory> | head -1 | jq '.before_count'

# Line 2: what fields ACTUALLY exist at the path you're querying
grep '"type":"compaction"' <trajectory> | head -1 | jq 'keys'
```

If `keys` shows the field you expected isn't there (e.g. `["after_messages", "before_messages", "generation", "summary_chars", "ts", "type"]` — no `before_count`), the field name is wrong, not the data.

Always run line 2 before filing a "field is null" bug.

## Canonical jq cookbook — copy-paste-ready

The queries below were validated against Beat 44 + Beat 41 trajectories. Field names are correct; adjust paths to point at your run.

### Per-turn token timeline

```bash
TRAJ=~/.darkmux/lab/<run-id>/trajectory.jsonl
grep '"type":"model.completed"' "$TRAJ" \
  | jq -c '{turn: .seq, prompt: .usage.prompt_tokens, completion: .usage.completion_tokens}'
```

Output is one line per turn. Watch the `prompt` value climb until it crosses the trigger threshold; the next turn after a compaction will show a notable drop.

### Compression ratio per compaction

```bash
grep '"type":"compaction"' "$TRAJ" \
  | jq -c '{gen: .generation, msgs_before: .before_messages, msgs_after: .after_messages, summary_chars}'
```

Also useful: pair compaction events with the model.completed turn immediately before + after to see the prompt-token reduction. Beat 44 turn 3 → 4 reduction: 39265 → 14714 = 63% reduction.

### Aggregate analysis (total tokens, max-turn, threshold crossings)

```bash
THRESHOLD=35350  # adjust to your formula trigger (context_window × threshold_ratio)
grep '"type":"model.completed"' "$TRAJ" | jq -s '
  {
    turns: length,
    total_prompt_tokens: map(.usage.prompt_tokens // 0) | add,
    total_completion_tokens: map(.usage.completion_tokens // 0) | add,
    max_prompt_in_turn: map(.usage.prompt_tokens // 0) | max,
    turns_above_threshold: (map(.usage.prompt_tokens // 0) | map(select(. >= '"$THRESHOLD"')) | length)
  }'
```

### Tool-call breakdown by name

```bash
grep '"type":"tool.completed"' "$TRAJ" \
  | jq -s 'group_by(.tool_name) | map({tool: .[0].tool_name, count: length, total_args: map(.args_chars) | add, total_result: map(.result_chars) | add})'
```

### Reasoning text by turn (for thinking-mode model analysis)

```bash
grep '"type":"model.reasoning"' "$TRAJ" \
  | jq -c '{seq, format: .reasoning_format, chars: .reasoning_chars, preview: (.reasoning_text | .[0:200])}'
```

### Wall-clock per turn (turn-to-turn `ts` deltas from model.streaming.start)

```bash
grep '"type":"model.streaming.start"' "$TRAJ" \
  | jq -c -s 'sort_by(.ts) | [range(0; length - 1) as $i | {seq: .[$i].seq, dt_ms: (.[$i + 1].ts - .[$i].ts)}]'
```

`dt_ms` runs from one turn's start to the next, so the last turn has none. Useful for spotting variance — a turn that took 60s in wall-clock indicates either a long primary generation or a stuck compactor call.

### Reproducibility hashes (fixture-backed coding-task runs)

For runs whose workload declared `requires_fixture`, the manifest carries content hashes. Compare them across two runs of the same fixture to check reproducibility:

```bash
for r in <run-a> <run-b>; do
  jq -c '{run: .run_id, baseline: .fixture.baseline_hash, final: .final_hash}' \
    ~/.darkmux/lab/$r/manifest.json
done
```

Equal `baseline_hash` ⇒ both runs started from the same source state. Equal `final_hash` ⇒ both runs left the sandbox bitwise-identical (the strongest reproducibility signal). A `final_hash` of `null` means hashing was skipped (non-coding-task provider, or a best-effort failure logged at run time).

## Notes

- A run dir without `manifest.json` will error with "no run manifest" — that means the dispatch wasn't done via `darkmux lab run` (or was interrupted before writing).
- A `metrics.json` in an older run or sandbox is a pre-5.0 artifact and is never read: it was written on clean exit only, so a killed dispatch left a previous run's copy in place. Trust `trajectory.jsonl`.
- For a side-by-side diff of two runs, use `darkmux-compare-runs` instead.
- When in doubt, run the diagnostic two-line check (`.field` then `keys`) before assuming a feature is broken.
