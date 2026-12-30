import { describe, expect, it } from "vitest";
import { groupTimeline, initMinimap, isNarrowViewport, persistMinimap, taskAggMetrics, timelineActive } from "./timeline";
import { withFailedSteps, type GraphEdge, type GraphNode, type MetricsMap, type MissionGraph } from "./graph";

const PHASE: GraphNode = { id: "p1", label: "Investigate", kind: "phase", status: "complete", depth: 0 };
const TASK_A: GraphNode = {
  id: "a",
  label: "bundle",
  kind: "task",
  status: "complete",
  parentId: "p1",
  depth: 0,
  steps: [{ id: "a-step", label: "Shell", kind: "procedural.shell", status: "complete" }],
};
const TASK_B: GraphNode = {
  id: "b",
  label: "probe",
  kind: "task",
  status: "planned",
  parentId: "p1",
  depth: 1,
  steps: [{ id: "b-step", label: "Dispatch", kind: "dispatch.internal", status: "running" }],
};
const EDGES: GraphEdge[] = [{ id: "e", source: "a", target: "b", kind: "depends_on" }];

describe("isNarrowViewport / timelineActive", () => {
  it("is inclusive at exactly 700px, matching the CSS breakpoint", () => {
    expect(isNarrowViewport(700)).toBe(true);
    expect(isNarrowViewport(701)).toBe(false);
  });

  it("auto mode picks the timeline only when narrow", () => {
    expect(timelineActive("auto", true)).toBe(true);
    expect(timelineActive("auto", false)).toBe(false);
  });

  it("an explicit viewMode overrides the viewport", () => {
    expect(timelineActive("timeline", false)).toBe(true);
    expect(timelineActive("canvas", true)).toBe(false);
  });
});

function fakeStorage(initial: Record<string, string> = {}) {
  const store = { ...initial };
  return {
    getItem: (k: string) => (k in store ? store[k] : null),
    setItem: (k: string, v: string) => {
      store[k] = v;
    },
    store,
  };
}

describe("minimap persistence", () => {
  it("defaults OFF with nothing persisted", () => {
    expect(initMinimap(fakeStorage())).toBe(false);
  });

  it("honors a persisted '1'/'0' choice", () => {
    expect(initMinimap(fakeStorage({ "dmux.mmap": "1" }))).toBe(true);
    expect(initMinimap(fakeStorage({ "dmux.mmap": "0" }))).toBe(false);
  });

  it("persistMinimap writes the same key initMinimap reads", () => {
    const storage = fakeStorage();
    persistMinimap(true, storage);
    expect(storage.store["dmux.mmap"]).toBe("1");
    persistMinimap(false, storage);
    expect(storage.store["dmux.mmap"]).toBe("0");
  });

  it("a storage that throws degrades to the default rather than crashing", () => {
    const throwing = {
      getItem: () => {
        throw new Error("blocked");
      },
    };
    expect(initMinimap(throwing)).toBe(false);
  });
});

describe("taskAggMetrics", () => {
  it("aggregates a task's own step metrics and generating state", () => {
    const now = 10_000;
    const metrics: MetricsMap = {
      "b-step": { tokRun: 40, tokFinal: 0, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 2, turnFinal: 0, turnsEnded: 0, toolRun: 0, toolFinal: 0, startTs: now - 5000, endTs: 0, lastTs: now - 1000 },
    };
    const agg = taskAggMetrics(TASK_B, metrics, now, new Map([["b-step", "open"]]));
    expect(agg.tokens).toBe(40);
    expect(agg.turns).toBe(2);
    expect(agg.generating).toBe(true);
    expect(agg.elapsedMs).toBe(5000);
  });

  it("shows even with zero metrics when the task holds an AI-dispatching step", () => {
    const agg = taskAggMetrics(TASK_B, {}, 0);
    expect(agg.show).toBe(true);
  });
});

describe("groupTimeline", () => {
  it("groups tasks under their phase, sorted by depth", () => {
    const groups = groupTimeline([PHASE, TASK_A, TASK_B], EDGES, {}, 0);
    expect(groups).toHaveLength(1);
    expect(groups[0].phase.id).toBe("p1");
    expect(groups[0].tasks.map((t) => t.task.id)).toEqual(["a", "b"]);
    expect(groups[0].tasks[0].waitsOn).toEqual([]);
  });

  // (#2315/#2343) `waitsOn` used to list a `depends_on` source's label
  // unconditionally — a task kept reading "waits on: <X>" long after X
  // finished. The dependency line exists to explain why a task hasn't
  // started; once the named task is Complete it is no longer a reason, so
  // it must drop out of the list entirely (the card then renders no
  // `.tlt-waits` line at all, matching how `MissionTimelineView` guards on
  // `waitsOn.length`).
  it("drops a dependency from waitsOn once its source task reads complete", () => {
    // TASK_A ("bundle") is `status: "complete"` and TASK_B depends on it —
    // the dependency is satisfied, so it must not appear.
    const groups = groupTimeline([PHASE, TASK_A, TASK_B], EDGES, {}, 0);
    expect(groups[0].tasks[1].task.id).toBe("b");
    expect(groups[0].tasks[1].waitsOn).toEqual([]);
  });

  it("drops one the scheduler finished though its work failed; keeps one that failed", () => {
    const waitsOn = (nodes: GraphNode[]) => groupTimeline(nodes, EDGES, {}, 0)[0].tasks[1].waitsOn;
    const graph = { nodes: [PHASE, TASK_A, TASK_B], edges: EDGES } as unknown as MissionGraph;
    for (const status of ["degraded", "error"] as const) expect(waitsOn(withFailedSteps(graph, new Map([[TASK_A.steps![0].id, status]])).nodes)).toEqual([]);
    expect(waitsOn([PHASE, { ...TASK_A, status: "error" }, TASK_B])).toEqual([TASK_A.label]);
  });

  // The inverted case: a genuinely-incomplete dependency must still show,
  // so the fix is a real filter and not "always empty".
  it("keeps a dependency in waitsOn while its source task is still running or planned", () => {
    const runningSource: GraphNode = { ...TASK_A, id: "a-running", label: "still-going", status: "running" };
    const plannedSource: GraphNode = { ...TASK_A, id: "a-planned", label: "not-started", status: "planned" };
    const dependent: GraphNode = { ...TASK_B, id: "dep" };
    const edges: GraphEdge[] = [
      { id: "e1", source: "a-running", target: "dep", kind: "depends_on" },
      { id: "e2", source: "a-planned", target: "dep", kind: "depends_on" },
    ];
    const groups = groupTimeline([PHASE, runningSource, plannedSource, dependent], edges, {}, 0);
    const depTask = groups[0].tasks.find((t) => t.task.id === "dep")!;
    expect(depTask.waitsOn.sort()).toEqual(["not-started", "still-going"]);
  });

  it("filters per-edge: a task with one complete and one incomplete dependency shows only the incomplete one", () => {
    const doneSource: GraphNode = { ...TASK_A, id: "a-done", label: "finished", status: "complete" };
    const pendingSource: GraphNode = { ...TASK_A, id: "a-pending", label: "pending", status: "running" };
    const dependent: GraphNode = { ...TASK_B, id: "dep2" };
    const edges: GraphEdge[] = [
      { id: "e1", source: "a-done", target: "dep2", kind: "depends_on" },
      { id: "e2", source: "a-pending", target: "dep2", kind: "depends_on" },
    ];
    const groups = groupTimeline([PHASE, doneSource, pendingSource, dependent], edges, {}, 0);
    const depTask = groups[0].tasks.find((t) => t.task.id === "dep2")!;
    expect(depTask.waitsOn).toEqual(["pending"]);
  });

  it("attaches a per-step meter to every step row", () => {
    const groups = groupTimeline([PHASE, TASK_A], [], {}, 0);
    expect(groups[0].tasks[0].steps).toHaveLength(1);
    expect(groups[0].tasks[0].steps[0].step.id).toBe("a-step");
    expect(groups[0].tasks[0].steps[0].meter).toBeDefined();
  });

  it("a freeform mission (tasks, no phase nodes) gets one implicit 'tasks' section", () => {
    const freeformTask: GraphNode = { ...TASK_A, parentId: undefined };
    const groups = groupTimeline([freeformTask], [], {}, 0);
    expect(groups).toHaveLength(1);
    expect(groups[0].phase.id).toBe("__none__");
    expect(groups[0].phase.label).toBe("tasks");
  });

  it("a mission with no tasks at all produces zero sections", () => {
    expect(groupTimeline([], [], {}, 0)).toHaveLength(0);
  });
});

// (#2269) The task row's timer read the RUNNING step's elapsed — it restarted
// on every step of a sequential task and vanished once the last step
// finished — while tokens and turns on the same row were summed.
describe("taskAggMetrics task-level duration (#2269)", () => {
  const T0 = 1_756_900_000_000; // epoch ms: `tsToMs` reads small numbers as SECONDS
  const seq = (s1: Partial<GraphNode["steps"] extends (infer S)[] | undefined ? S : never>, s2: typeof s1, status: GraphNode["status"] = "running"): GraphNode => ({
    id: "t",
    label: "crawl",
    kind: "task",
    status,
    depth: 1,
    steps: [
      { id: "s1", label: "u-0001", kind: "dispatch.internal", status: "complete", ...s1 },
      { id: "s2", label: "u-0002", kind: "dispatch.internal", status: "running", ...s2 },
    ],
  });

  it("spans from the earliest step start to now while any step runs, not from the running step's start", () => {
    const now = T0 + 100_000;
    const task = seq({ startedTs: T0, completedTs: T0 + 60_000 }, { startedTs: T0 + 61_000 });
    const agg = taskAggMetrics(task, {}, now, new Map([["s2", "open"]]));
    expect(agg.generating).toBe(true);
    expect(agg.spanMs).toBe(100_000);
    expect(agg.elapsedMs).toBe(100_000);
    expect(agg.sumMs).toBe(60_000 + 39_000);
  });

  it("keeps a duration once every step is done: earliest start to latest end", () => {
    const now = T0 + 500_000;
    const task = seq({ startedTs: T0, completedTs: T0 + 60_000 }, { startedTs: T0 + 61_000, completedTs: T0 + 90_000, status: "complete" }, "complete");
    const agg = taskAggMetrics(task, {}, now);
    expect(agg.generating).toBe(false);
    expect(agg.spanMs).toBe(90_000);
    expect(agg.sumMs).toBe(60_000 + 29_000);
  });

  it("takes each step's true start, the later of the metrics stream's and the node's, like the per-step meter does", () => {
    // (#3195) s1's records start at its admission (T0); the node says its
    // dispatch began 5 s later, which is when its work started.
    const now = T0 + 100_000;
    const task = seq({ startedTs: T0 + 5_000 }, { startedTs: T0 + 70_000 });
    const metrics: MetricsMap = {
      s1: { tokRun: 0, tokFinal: 0, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 0, turnFinal: 0, turnsEnded: 0, toolRun: 0, toolFinal: 0, startTs: T0, endTs: T0 + 50_000, lastTs: T0 + 50_000 },
    };
    const agg = taskAggMetrics(task, metrics, now);
    expect(agg.spanMs).toBe(95_000);
    expect(agg.sumMs).toBe(45_000 + 30_000);
  });

  it("a task whose steps never started has no duration", () => {
    const task: GraphNode = { id: "t", label: "x", kind: "task", status: "planned", depth: 1, steps: [{ id: "s", label: "s", kind: "dispatch.internal", status: "planned" }] };
    const agg = taskAggMetrics(task, {}, T0);
    expect(agg.spanMs).toBe(0);
    expect(agg.sumMs).toBe(0);
    expect(agg.elapsedMs).toBe(0);
  });

  it("(#2343) an ADMITTED-but-never-dispatched step does not make the task card generate", () => {
    // `run_step_graph` flips every ready step in a wave to `running` at
    // ADMISSION; `startedTs` is stamped only once a step actually starts.
    // The server now derives such a task as `waiting`
    // (`mission_graph.rs::derive_task_status`), so the card renders
    // `.tltask.s-waiting` — and this aggregate must agree, or the card says
    // WAITING while beating an accent dot and ticking a clock. `stepMeterFor`
    // returns `generating:false` for this same step; the two must not
    // disagree about one fact.
    const task: GraphNode = {
      id: "t",
      label: "unit-0",
      kind: "task",
      status: "waiting",
      depth: 1,
      steps: [{ id: "s", label: "unit-0-collect", kind: "dispatch.internal", status: "running" }],
    };
    const agg = taskAggMetrics(task, {}, T0 + 3_600_000);
    expect(agg.generating).toBe(false);
    expect(agg.elapsedMs).toBe(0);
  });

  it("(#2343) a step whose run went stale does not keep the task card generating", () => {
    // Same refinement, the freshness half: `stepMeterFor` drops
    // `generating` once the step's run reads stale by its lifecycle. The
    // aggregate followed the raw status instead, so a dead step kept the
    // card pulsing indefinitely.
    const task = seq({ startedTs: T0, completedTs: T0 + 60_000 }, { startedTs: T0 + 61_000 });
    expect(taskAggMetrics(task, {}, T0 + 100_000, new Map([["s2", "open"]])).generating).toBe(true);
    expect(taskAggMetrics(task, {}, T0 + 100_000, new Map([["s2", "stale"]])).generating).toBe(false);
  });
});

// (#3195, operator 2026-10-10) Steps show their own work time; each phase
// heading shows how long the phase has run: its first step's start until
// now while any of its steps is running or waiting, else until its last
// step ended. A step still waiting for its slot has no start of its own.
describe("a phase's running total (#3195)", () => {
  const T0 = 1_756_900_000_000;
  const m = (startTs: number, endTs = 0) => ({ tokRun: 0, tokFinal: 0, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 0, turnFinal: 0, turnsEnded: 0, toolRun: 0, toolFinal: 0, startTs, endTs, lastTs: endTs || startTs });
  const unit = (id: string, status: "complete" | "running" | "waiting"): GraphNode => ({
    id,
    label: id,
    kind: "task",
    status,
    parentId: "p1",
    depth: 0,
    steps: [{ id: `${id}-step`, label: "Dispatch", kind: "dispatch.internal", status }],
  });
  const phaseOf = (tasks: GraphNode[], metrics: MetricsMap, now: number) => groupTimeline([{ ...PHASE, status: "running" }, ...tasks], [], metrics, now)[0];

  it("runs from its first step's start until now while a step waits", () => {
    const metrics: MetricsMap = { "u1-step": m(T0, T0 + 30_000), "u2-step": m(T0 + 30_000) };
    const ph = phaseOf([unit("u1", "complete"), unit("u2", "running"), unit("u3", "waiting")], metrics, T0 + 90_000);
    expect(ph.elapsed).toEqual({ ms: 90_000, running: true });
    // The waiting unit's own row shows no time; the running one counts its own work.
    expect(ph.tasks[2].steps[0].meter.elapsedMs).toBe(0);
    expect(ph.tasks[1].steps[0].meter.wallMs).toBe(60_000);
  });

  it("keeps counting while its only open step waits for its slot", () => {
    const metrics: MetricsMap = { "u1-step": m(T0, T0 + 30_000) };
    expect(phaseOf([unit("u1", "complete"), unit("u2", "waiting")], metrics, T0 + 90_000).elapsed).toEqual({ ms: 90_000, running: true });
  });

  it("a task whose step waits for its slot says so on its own row", () => {
    const ph = phaseOf([unit("u1", "complete"), unit("u2", "waiting")], { "u1-step": m(T0, T0 + 30_000) }, T0 + 90_000);
    expect(ph.tasks[1].agg.waiting).toBe(true);
    expect(ph.tasks[0].agg.waiting).toBe(false);
  });

  it("counts a step's wait for its slot as the phase's time, as the mission's clock does", () => {
    const metrics: MetricsMap = { "u1-step": { ...m(T0 + 35_000), waitFromTs: T0 } };
    expect(phaseOf([unit("u1", "running")], metrics, T0 + 90_000).elapsed).toEqual({ ms: 90_000, running: true });
  });

  it("ends at its last step's end once nothing runs or waits", () => {
    const metrics: MetricsMap = { "u1-step": m(T0, T0 + 30_000), "u2-step": m(T0 + 30_000, T0 + 75_000) };
    expect(phaseOf([unit("u1", "complete"), unit("u2", "complete")], metrics, T0 + 900_000).elapsed).toEqual({ ms: 75_000, running: false });
  });

  it("has no total before any of its steps started", () => {
    expect(phaseOf([unit("u1", "waiting")], {}, T0).elapsed).toBeNull();
  });
});
