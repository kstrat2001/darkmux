/**
 * Mobile vertical-timeline grouping (#1868) — a straight port of
 * `mission-graph.html`'s `timelineActive`/`isNarrowViewport`/`initMinimap`/
 * `taskAggMetrics`/the phase→task grouping half of `renderMissionTimeline`.
 * `MissionTimelineView.tsx` renders the grouped shape this module produces;
 * this module owns none of the DOM.
 */
import type { GraphEdge, GraphNode, GraphStep, MetricsMap, StepMeter, StepMetrics } from "./graph";
import type { GraphNodeStatus } from "../../types/generated/GraphNodeStatus";
import { NO_STEP_PHASES, isAiKind, stepDisplayMetrics, stepEndMs, stepMeterFor, stepStartMs, type StepPhases } from "./graph";

/** (#1404) The renderer breakpoint — kept `<= 700` to match the CSS
 * `@media (max-width:700px)` (inclusive at exactly 700px). */
export function isNarrowViewport(width: number): boolean {
  return width <= 700;
}

/** (#1404/#1432) THE renderer decision, in one place. */
export function timelineActive(viewMode: "auto" | "canvas" | "timeline", isMobile: boolean): boolean {
  return viewMode === "timeline" || (viewMode === "auto" && isMobile);
}

const MINIMAP_STORAGE_KEY = "dmux.mmap";

/** `initMinimap` — mission-graph.html. The persisted operator choice wins;
 * absent, defaults OFF at every width (see that file's own #1594 comment —
 * an unlooked-at overview costs attention it doesn't repay, and the widget
 * is genuinely broken in the 701-1000px band). */
export function initMinimap(storage: Pick<Storage, "getItem"> = window.localStorage): boolean {
  try {
    const v = storage.getItem(MINIMAP_STORAGE_KEY);
    if (v === "1") return true;
    if (v === "0") return false;
  } catch {
    // ignore — storage unavailable
  }
  return false;
}

export function persistMinimap(on: boolean, storage: Pick<Storage, "setItem"> = window.localStorage): void {
  try {
    storage.setItem(MINIMAP_STORAGE_KEY, on ? "1" : "0");
  } catch {
    // ignore — storage unavailable
  }
}

/** Deliberately WITHOUT a `tools` field — mission-graph.html's own
 * `taskAggMetrics` never tracks tool-calls at the task-aggregate level,
 * only per-step (see this function's own doc). `StepMeterEl` (shared with
 * the per-step meter) takes `tools` as optional for exactly this reason —
 * a task-level aggregate meter never shows a tool count, matching legacy's
 * untyped `stepMeterEl(agg)` call against a plain object with no `.tools`
 * key. */
export interface TaskAggMetrics {
  show: boolean;
  tokens: number;
  turns: number;
  generating: boolean;
  /** (#2269) While any step runs: the task SPAN (earliest step start → now),
   * so the row's pulsing timer is the task's, not the running step's. `0`
   * when nothing runs — the meter's pulse is a liveness signal. */
  elapsedMs: number;
  /** (#2269) Earliest step start → latest step end (or now while any step
   * runs). Meaningful in either state; `0` when no step ever started. */
  spanMs: number;
  /** (#2269) Sum of each step's own wall time (running steps count to now).
   * Equals `spanMs` for a strictly sequential task; less when steps idle
   * between each other; more when they overlap. */
  sumMs: number;
  /** (#2269) What the shared meter renders once nothing runs: the task
   * span. Same field the per-step meter uses, so one renderer serves both. */
  wallMs: number;
  /** (#3195) Nothing generating and a step waiting for its call slot. */
  waiting: boolean;
}

/** (#3195) A task with nothing generating and a step waiting for its slot
 *  says so on its own row, as the step's row does. */
function taskWaiting(task: GraphNode, generating: boolean): boolean {
  if (generating) return false;
  return (task.steps || []).some((s) => s.status === "waiting");
}

/** `taskAggMetrics` — mission-graph.html. Aggregate a task's step metrics
 * for the collapsed task-card summary. */
export function taskAggMetrics(task: GraphNode, metrics: MetricsMap, now: number, phases: StepPhases = NO_STEP_PHASES): TaskAggMetrics {
  let tokens = 0,
    turns = 0,
    generating = false,
    firstStartMs = 0,
    lastEndMs = 0,
    sumMs = 0;
  for (const s of task.steps || []) {
    const m = metrics[s.id];
    const d = stepDisplayMetrics(m);
    tokens += d.tokens;
    turns += d.turns;
    const running = s.status === "running";
    // (#2343, post-review) The task card's pulse must mean what the step
    // row's means. `stepMeterFor` (graph.ts) refines the RAW `status ===
    // "running"` with the step's own `startedTs` plus the liveness window;
    // this aggregate read the raw status instead, so a task whose step was
    // ADMITTED to a wave but never dispatched rendered `.tltask.s-waiting`
    // — the honest word this fix introduces — around a beating accent dot
    // and a running clock. One fact, two looks, which is exactly what the
    // shared-indicator doctrine exists to prevent. Reuse the ONE
    // derivation; do not re-derive a second, weaker one here.
    if (stepMeterFor(s, metrics, now, phases).generating) generating = true;
    // (#2269) EVERY started step contributes to the task's duration — the
    // old code read the start only off RUNNING steps, so a sequential
    // task's timer restarted with each step and disappeared at the end.
    const st = stepStartMs(s, m);
    if (!st) continue;
    firstStartMs = firstStartMs ? Math.min(firstStartMs, st) : st;
    const en = stepEndMs(s, m) || (running && now ? now : 0);
    if (en) {
      lastEndMs = Math.max(lastEndMs, en);
      sumMs += Math.max(0, en - st);
    }
  }
  const ai = (task.steps || []).some((s) => isAiKind(s.kind));
  const spanMs = firstStartMs && lastEndMs ? Math.max(0, lastEndMs - firstStartMs) : 0;
  const elapsedMs = generating ? spanMs : 0;
  return { show: ai || tokens > 0 || turns > 0 || generating, tokens, turns, generating, elapsedMs, spanMs, sumMs, wallMs: spanMs, waiting: taskWaiting(task, generating) };
}

interface TimelineStep {
  step: NonNullable<GraphNode["steps"]>[number];
  meter: StepMeter;
}

interface TimelineTask {
  task: GraphNode;
  waitsOn: string[];
  agg: TaskAggMetrics;
  steps: TimelineStep[];
}

export interface TimelinePhase {
  /** (#2406) `statusNote` widened in — `phaseList` below is really a
   *  `GraphNode[]` (or the synthetic single-phase fallback, which carries
   *  none), so the field is already present at runtime; this just types it. */
  phase: { id: string; label: string; status: GraphNodeStatus; description?: string; statusNote?: string; abandonedReason?: GraphNode["abandonedReason"] };
  tasks: TimelineTask[];
  /** (#3195) How long the phase has run: see {@link phaseElapsed}. */
  elapsed: PhaseElapsed | null;
}

/** A phase's running total, and whether it is still counting. */
export interface PhaseElapsed {
  ms: number;
  running: boolean;
}

/** When a step began counting for its phase: its admission when it waited
 *  for its slot (the mission's clock counts the wait the same way,
 *  `missionSpan`), else its start. */
function phaseStartOf(s: GraphStep, m: StepMetrics | undefined): number {
  return m?.waitFromTs || stepStartMs(s, m);
}

/** (#3195, operator 2026-10-10) A phase's running total: its first step's
 *  start (its admission, for a step that waited for its slot) until now
 *  while any of its steps is running or waiting, else until its last step
 *  ended. `null` before any step started. A
 *  step's own row shows its work time; this is the phase's whole. */
export function phaseElapsed(tasks: readonly GraphNode[], metrics: MetricsMap, now: number): PhaseElapsed | null {
  let first = 0;
  let last = 0;
  let open = false;
  for (const s of tasks.flatMap((t) => t.steps || [])) {
    open ||= s.status === "running" || s.status === "waiting";
    const st = phaseStartOf(s, metrics[s.id]);
    if (st) first = first ? Math.min(first, st) : st;
    last = Math.max(last, stepEndMs(s, metrics[s.id]));
  }
  const end = open ? now : last;
  return first && end ? { ms: Math.max(0, end - first), running: open } : null;
}

/** The statuses a dependency has when nothing waits on it any more. */
const SATISFIED: ReadonlySet<string | undefined> = new Set(["complete", "degraded"]);

/** The phase→task grouping half of `renderMissionTimeline` — mission-graph.html.
 * Returns the plain data shape `MissionTimelineView.tsx` maps to DOM;
 * per-step metric shaping (`stepMeterFor`) is folded in here so the view
 * component stays a pure renderer. A freeform mission with tasks but no
 * phase nodes gets one implicit "tasks" section, matching legacy. */
export function groupTimeline(nodes: GraphNode[], edges: GraphEdge[], metrics: MetricsMap, now: number, stepPhases: StepPhases = NO_STEP_PHASES): TimelinePhase[] {
  const nodeLabel: Record<string, string> = {};
  const nodeStatus: Record<string, string> = {};
  for (const n of nodes) {
    nodeLabel[n.id] = n.label;
    nodeStatus[n.id] = n.status;
  }

  // (#2315/#2343) A `depends_on` edge whose source has already read
  // "complete" is a satisfied dependency, not a reason the target is
  // waiting — showing it unconditionally is the exact bug both issues
  // report: a card reads "waits on: <plan task>" long after that plan
  // task finished. Once satisfied it drops out of the list entirely
  // (never renders as "satisfied" text — `MissionTimelineView` already
  // hides the whole `.tlt-waits` line when `waitsOn` is empty, which is
  // the right rendering: nothing further to explain from the dependency
  // graph). This does NOT distinguish "still has an unmet dependency"
  // from "every dependency is met but the scheduler hasn't started this
  // task's next step yet" — that further distinction is #2343 item 2 (a
  // `waiting` status derived from step progress), deliberately out of
  // scope here.
  const waitsOn: Record<string, string[]> = {};
  for (const e of edges) {
    if (e.kind !== "depends_on") continue;
    if (SATISFIED.has(nodeStatus[e.source])) continue;
    (waitsOn[e.target] = waitsOn[e.target] || []).push(nodeLabel[e.source] || e.source);
  }

  const phases = nodes.filter((n) => n.kind === "phase").sort((a, b) => a.depth - b.depth);
  const tasksByPhase: Record<string, GraphNode[]> = {};
  for (const n of nodes) {
    if (n.kind !== "task") continue;
    (tasksByPhase[n.parentId || "__none__"] = tasksByPhase[n.parentId || "__none__"] || []).push(n);
  }
  for (const k of Object.keys(tasksByPhase)) tasksByPhase[k].sort((a, b) => a.depth - b.depth);

  let phaseList: Array<{ id: string; label: string; status: GraphNodeStatus; description?: string }> = phases;
  if (!phaseList.length && (tasksByPhase["__none__"] || []).length) {
    phaseList = [{ id: "__none__", label: "tasks", status: "planned", description: "" }];
  }

  return phaseList.map((phase) => {
    const tasks = tasksByPhase[phase.id] || [];
    return {
      phase,
      elapsed: phaseElapsed(tasks, metrics, now),
      tasks: tasks.map((task) => ({
        task,
        waitsOn: waitsOn[task.id] || [],
        agg: taskAggMetrics(task, metrics, now, stepPhases),
        steps: (task.steps || []).map((step) => ({ step, meter: stepMeterFor(step, metrics, now, stepPhases) })),
      })),
    };
  });
}
