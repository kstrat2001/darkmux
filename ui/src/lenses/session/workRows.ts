/** The run page's list of executions (`lib/executions.ts`), one row each, and
 *  the words that sum the list up. */
import { endMs, isRunning, lifecycleAt, recordedActiveMs, recordedWallMs, toRunState, type Lifecycle, type LifecyclePolicy, type Presence } from "../../lib/lifecycle";
import type { Execution, Work } from "../../lib/executions";
import type { RunState } from "../../lib/flow";
import { endPayloadOf, recordsAsOf } from "../../lib/ingest";
import { runStatusWord } from "../../lib/runStatusWord";
import { executionTokens, turnCount } from "./executionFigures";

export interface ExecutionRow {
  key: string;
  label: string;
  state: RunState;
  word: string;
  turns: number | null;
  tokens: number | null;
  activeMs: number;
  wallMs: number;
  /** Why it failed, when its terminal says. */
  error: string | null;
  /** A later row ran the same item again; this one's outcome no longer counts. */
  superseded: boolean;
  item: boolean;
  stepId: string | null;
}

/** An execution's own time: its terminal's measure, else start to end. */
function timesOf(l: Lifecycle, nowMs: number): { wallMs: number; activeMs: number } {
  const end = endMs(l, nowMs);
  const span = l.startMs === null || end === null ? 0 : Math.max(0, end - l.startMs);
  const wallMs = recordedWallMs(l.close) ?? span;
  return { wallMs, activeMs: recordedActiveMs(l.close) ?? wallMs };
}

function rowOf(e: Execution, label: string, nowMs: number, policy: LifecyclePolicy, presence: Presence): ExecutionRow {
  const l = lifecycleAt(e.run, nowMs, policy, presence);
  // A superseded execution left open will not end: it is not running.
  const state = toRunState(e.superseded && isRunning(l) ? { ...l, phase: "stale" } : l);
  const records = recordsAsOf(e.attempt.records, nowMs);
  return {
    key: `${e.run.ref.sessionId}:${e.attempt.index}`,
    label,
    state,
    word: runStatusWord(state.status, state.abandonReason),
    turns: turnCount(records),
    tokens: executionTokens(records)?.total ?? null,
    ...timesOf(l, nowMs),
    error: endPayloadOf(l.close?.record)?.error ?? null,
    superseded: e.superseded,
    item: e.item !== null,
    stepId: e.stepId,
  };
}

/** Rows in the order the executions opened. An item carries the number its
 *  records do; one with none is numbered in order, within its step. */
export function workRows(work: Work, nowMs: number, policy: LifecyclePolicy, presence: Presence): ExecutionRow[] {
  const severalSteps = new Set(work.executions.map((e) => e.stepId)).size > 1;
  const ordinals = new Map<string | null, number>();
  return work.executions.map((e) => {
    const nth = (ordinals.get(e.stepId) ?? 0) + 1;
    ordinals.set(e.stepId, nth);
    const alone = work.executions.filter((o) => o.stepId === e.stepId).length === 1;
    const own = e.item !== null ? `item ${e.item}` : `execution ${nth}`;
    const label = severalSteps && e.stepId ? (alone ? e.stepId : `${e.stepId} · ${own}`) : own;
    return rowOf(e, label, nowMs, policy, presence);
  });
}

function nounOf(counted: readonly ExecutionRow[]): string {
  if (counted.length > 0 && counted.every((r) => r.item)) return "item";
  const steps = new Set(counted.map((r) => r.stepId)).size;
  return steps > 1 && steps === counted.length ? "step" : "execution";
}

/** `heading` titles the list ("5 items · 1 failed"); `failed` says how many
 *  failed, for the run-time tile; `role` names several steps in the header. */
export function workSummary(rows: readonly ExecutionRow[]): { heading: string; failed: string | undefined; role: string | undefined } {
  const counted = rows.filter((r) => !r.superseded);
  const noun = nounOf(counted);
  const failed = counted.filter((r) => r.state.status === "error").length;
  const again = rows.length - counted.length;
  const heading = [`${counted.length} ${noun}${counted.length === 1 ? "" : "s"}`, failed > 0 && `${failed} failed`, again > 0 && `${again} run again`];
  const steps = [...new Set(counted.flatMap((r) => r.stepId ?? []))];
  return {
    heading: heading.filter(Boolean).join(" · "),
    failed: failed > 0 && counted.length > 1 ? `${failed} of ${counted.length} ${noun}s failed` : undefined,
    role: steps.length > 1 ? (steps.length > 3 ? `${steps.length} steps` : steps.join(" + ")).toUpperCase() : undefined,
  };
}
